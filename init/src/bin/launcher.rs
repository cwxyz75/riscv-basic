//! The launcher service (S4b, S4-SPEC section 6): builds and starts processes for its client. It
//! holds no filesystem authority of its own (the caller supplies the program as a VMO extent, and it only re-roots the directory
//! connections it is forwarded, each in an account of its own on its server). One client
//! channel (role `SERVICE_LAUNCH`); one request at a time.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use proto::file::status;
use proto::launch::{self, LaunchError};
use proto::startup::{Head, Role, Startup};
use rt::abi;
use rt::abi::signals;
use rt::fs::Fs;
use rt::offload::{Task, DONE};
use rt::service::{self, Core, Service};
use rt::spawn::{self, SpawnError};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;

/// What a program started by the launcher may use: whatever its parent's limits and the machine allow (OD406, OD409). The job made for it sets no
/// limit of its own on threads, pages, objects, IPC bytes, kernel bytes or regions (the kernel's ceiling): the `apps` job above it carries the
/// session's profile quota, `memd` refuses a commit the machine cannot hold, and a program that starts too much of anything gets the kernel's refusal
/// (`QUOTA` or `NO_MEMORY`) only when the memory is really gone. What the job does set:
/// - the processes, only when the request names them (OD247: a profile entry's `processes`, or the asker's own allowance, `launch::allowance`);
/// - the creation prohibition on jobs (`abi::deny::JOB`): a program makes processes and threads but no jobs of its own (a job is how a supervisor
///   confines its children; a program has no business making one);
/// - the priority policy: the highest base priority a program may give its own threads (`PROGRAM_MAX_PRIO`, the normal band's upper part).
const PROGRAM_MAX_PRIO: u8 = 20;

/// Request limits (S4-SPEC section 6, LLIM3): handles = image VMO + at most the startup message's (a channel message's 253 in all);
/// bytes = the 28-byte header plus the inline startup message, one channel message in all. (The startup's strings, when long, are in a VMO the
/// launcher forwards with the other handles and never reads.)
const MAX_REQ_BYTES: usize = abi::limits::MAX_MSG_BYTES;
const MAX_REQ_HANDLES: usize = launch::MAX_HANDLES;

/// What each program's account on a file server may use: none of its own in any field (QDEF2, OD409), a grouping under the account the
/// connection is already in. A forwarded connection in a tighter account nests under it and its limits bind (T297 made that `BAD_REQUEST`).
const PROGRAM_ACCOUNT: svc::Limits = svc::DEFAULT_LIMITS;

/// Replace each namespace entry's connection with the root of a new account on the same node (`Account`, op 8). A server
/// that does not serve accounts leaves the connection as it was (today's behaviour for that server).
/// `Err` is a status for the spawn reply: a server that did not answer in time (its late reply would be taken for the
/// program's own), has no room for the account (`QUOTA`, no memory), or found the limits wrong (`BAD_REQUEST`: a request looser than the
/// connection's own account, or a file-bytes limit it cannot hold), which ends the spawn as it ends the shell's start
/// (`shell_core::mint_outcome`): the program is never run outside the account that was meant for it (a hung server makes spawns fail after its
/// reply timeout); the caller closes every handle in `fwd`.
fn account_namespace(startup: &Head, fwd: &mut [u64]) -> Result<(), i32> {
    for &(_, idx) in &startup.namespace {
        let slot = &mut fwd[idx as usize];
        let mut dir = Fs::new(*slot);
        match shell_core::mint_outcome(dir.account_same_rights(&PROGRAM_ACCOUNT)) {
            shell_core::Mint::Made(accounted) => {
                dir.close();
                *slot = accounted.ch;
            }
            shell_core::Mint::Ends(e) => return Err(e),
            shell_core::Mint::Kept => {}
        }
    }
    Ok(())
}

fn close_all(hs: &[u64]) {
    for &h in hs {
        sys::handle_close(h);
    }
}

/// The service's total pool: the one client channel (a few spare slots), nothing held for long.
const POOL: svc::Limits = svc::Limits::NONE;
/// A reply the client has no room for is kept this long (ticks) before the connection is dropped.
const HOLD_TIMEOUT: u64 = 30_000;

struct Launcher {
    core: Core<()>,
    /// The requests being built, by the number their keys carry (T377).
    pending: BTreeMap<u64, Pending>,
    next: u64,
    /// The job each program's job is made under.
    jobs: u64,
}

impl Service for Launcher {
    type Conn = ();

    fn core(&mut self) -> &mut Core<()> {
        &mut self.core
    }

    /// The id a retry of a request is looked up by (OD189, `docs/reference/REQUEST-IDS.md`).
    fn request_key(&mut self, _key: u64, msg: &[u8]) -> Option<proto::retry::Key> {
        proto::launch::request_key(msg)
    }

    fn request(&mut self, key: u64, msg: &[u8], hs: &[u64]) {
        self.spawn_for(key, msg, hs);
    }

    fn closed(&mut self, _conn: ()) {}

    /// A request's thread ended (`TASK | n`), or its client's channel closed while it ran (`GONE | n`).
    fn other_event(&mut self, key: u64, _observed: u32) {
        if key & GONE == GONE {
            self.settle(key & !GONE, true);
        } else if key & TASK != 0 {
            self.settle(key & !TASK, false);
        }
    }

    /// A connection that ended with its request still being built: the thread is cancelled (the client's closing is also seen by its watch; this is for
    /// a connection the loop ended for another reason).
    fn tick(&mut self) {
        let gone: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, p)| !self.core.has_conn(p.conn))
            .map(|(&id, _)| id)
            .collect();
        for id in gone {
            self.settle(id, true);
        }
    }
}

/// What a spawn's thread hands the loop: the answer, and the process handle it carries (closed here if the answer is never sent).
struct Done {
    txid: u32,
    status: i32,
    proc: Option<u64>,
}

impl Drop for Done {
    fn drop(&mut self) {
        if let Some(h) = self.proc.take() {
            sys::handle_close(h);
        }
    }
}

/// A request being served: its connection, and the thread that builds the program.
struct Pending {
    conn: u64,
    task: Task<Done>,
}

/// The loop's keys for what a request waits on (the top bit set, as every key that is not a connection's): `TASK | n` is the thread's end,
/// `GONE | n` the client's channel closing meanwhile.
const TASK: u64 = 1 << 63;
const GONE: u64 = (1 << 63) | (1 << 62);

impl Launcher {
    fn reply(&mut self, key: u64, txid: u32, status: i32, handle: Option<u64>) {
        let _ = self
            .core
            .send_copy(key, &launch::reply_bytes(txid, status), handle);
    }

    /// Start one request in a thread of its own (T377). What it reads of the client's VMOs (the image, the strings) may wait on a pager the client controls, for as
    /// long as that client likes, so the loop does not do it: the connection is parked (read no more, as a request waits for its answer), the client's
    /// channel is watched for its closing, and the loop goes on. The client leaving cancels the thread (a wait for a pager's page ends when it is interrupted);
    /// the thread's end answers. A request the machine has no thread for is answered with the kernel's status (NO_MEMORY or QUOTA), never made to wait.
    fn spawn_for(&mut self, key: u64, msg: &[u8], hs: &[u64]) {
        let txid = proto::file::peek_txid(msg).unwrap_or(0);
        // (the copies the thread owns, and the node of `pending` it will be put in, are asked of the heap before any thread is made: a refusal is NO_MEMORY
        // and the connection lives)
        let mut h: Vec<u64> = Vec::new();
        let m = service::try_copy(msg).filter(|_| {
            h.try_reserve_exact(hs.len()).is_ok()
                && svc::tree_ask(
                    &mut service::HeapRoom,
                    8 + core::mem::size_of::<Pending>(),
                    self.pending.len(),
                )
        });
        let Some(m) = m else {
            close_all(hs);
            return self.reply(key, txid, abi::status::Status::NoMemory.code(), None);
        };
        h.extend_from_slice(hs);
        let jobs = self.jobs;
        let task = Task::start(move |tok| {
            let (status, proc) = spawn_job(jobs, &m, &h, tok);
            Done { txid, status, proc }
        });
        let Ok(task) = task else {
            let st = task.err().unwrap_or(abi::status::Status::NoMemory.code());
            close_all(hs);
            return self.reply(key, txid, st, None);
        };
        let id = self.next;
        self.next += 1;
        let port = self.core.port();
        let watched = sys::port_bind(port, task.event(), DONE, TASK | id).status == 0;
        // (the client's end, for its closing: the parked connection is not watched by the loop)
        let gone = self.core.channel_of(key).is_some_and(|ch| {
            sys::port_bind(port, ch, signals::PEER_CLOSED, GONE | id).status == 0
        });
        if !watched || !gone {
            sys::port_unbind(port, TASK | id);
            sys::port_unbind(port, GONE | id);
            task.cancel();
            return self.reply(key, txid, abi::status::Status::NoMemory.code(), None);
        }
        self.core.park(key);
        self.pending.insert(id, Pending { conn: key, task });
    }

    /// A request's thread ended, or its client's channel closed.
    fn settle(&mut self, id: u64, client_gone: bool) {
        let port = self.core.port();
        let Some(mut p) = self.pending.remove(&id) else {
            return;
        };
        sys::port_unbind(port, TASK | id);
        sys::port_unbind(port, GONE | id);
        if client_gone {
            // (its pager's page, or any wait, ends with the interrupt; whatever the thread made is dropped with its result)
            p.task.cancel();
        } else if let Some(mut d) = p.task.take() {
            let (txid, status, proc) = (d.txid, d.status, d.proc.take());
            self.reply(p.conn, txid, status, proc);
        }
        self.core.resume(p.conn);
    }
}

/// Build one program (T377: in a thread of its own, so what waits for a client's pager waits there): the status to answer and the process handle. The handles are
/// ours to close or forward; a malformed request is BAD_REQUEST (the runtime already ended a connection whose message did not even fit the buffers).
fn spawn_job(jobs: u64, msg: &[u8], hs: &[u64], tok: &rt::offload::Token) -> (i32, Option<u64>) {
    let req = match launch::decode_spawn(msg) {
        Ok(q) => q,
        Err(e) => {
            close_all(hs);
            let st = match e {
                LaunchError::BadImage | LaunchError::BadStartup => status::BAD_REQUEST,
                _ => status::BAD_REQUEST,
            };
            return (st, None);
        }
    };
    // Element 0 is the image VMO; the rest are forwarded and must all be named by the
    // startup message (an unnamed handle would be authority handed over by mistake).
    let startup = match (!hs.is_empty())
        .then(|| Startup::decode_head(req.startup, hs.len() - 1))
        .and_then(Result::ok)
        // (an inline message's strings are checked here too; a split one's are in a VMO the launcher never reads: the program checks its copy)
        .filter(|h| {
            h.strings_handle.is_some() || h.with_strings(&req.startup[h.head_len..]).is_ok()
        }) {
        Some(s) => s,
        None => {
            close_all(hs);
            return (status::BAD_REQUEST, None);
        }
    };
    let image_vmo = hs[0];
    let mut fwd: Vec<u64> = hs[1..].to_vec();
    // (KLIM4: the image is streamed from its VMO as the program is made, never copied whole into this heap: a request that names bytes past the VMO's
    // end is BAD_REQUEST, and what the program's job cannot hold is refused where its memory is made. The handle stays open until the spawn is done)
    if spawn::VmoSource::new(image_vmo, req.image_offset, req.image_len).is_none() {
        close_all(hs);
        return (status::BAD_REQUEST, None);
    }
    let image = spawn::ImageRef {
        vmo: image_vmo,
        offset: req.image_offset,
        len: req.image_len,
    };
    // Every directory connection the program is given becomes the root of an account of its own on its file server (OD186,
    // R-SPEC section 3): what the program opens or clones is charged to that account and stops at its limit.
    if let Err(st) = account_namespace(&startup, &mut fwd) {
        close_all(&fwd);
        sys::handle_close(image_vmo);
        return (st, None);
    }
    // Every program gets a job of its own under the launcher's (S4.5): it can make no more processes than its allowance (OD247) and no jobs, and
    // everything else is bounded by the job above and the machine (OD406: no per-program count or quota of the launcher's own).
    let (words, deny) = launch::program_limits(req.processes);
    let j = sys::job_create_with(jobs, &sys::JobLimits::new(words).with_deny(deny));
    if j.status != 0 {
        close_all(&fwd);
        sys::handle_close(image_vmo);
        return (j.status, None);
    }
    let job = j.a1 as u64;
    // Policy (SCHED-SMP-SPEC 4.9): a program runs in the normal band and may raise itself only to 20, with no
    // real-time budget. (Without this every job inherits the root's 63.)
    let _ = sys::job_set_sched(job, PROGRAM_MAX_PRIO, 0, 1024);
    // (LLIM3: the strings of a request over the inline limit are in a VMO the sender made, in its own job: here they are copied into one of the new
    // program's job, so the program pays for what it was given, and the sender's is closed at once; the copy is in pieces of one message's size, and any
    // wait for a page of the sender's VMO (a pager the sender controls, or its own page that went to swap) is this request's thread's, T377)
    if let Some(n) = startup.strings_handle.map(|n| n as usize) {
        match rehome_strings(fwd[n], startup.strings_len, job, tok) {
            Ok(h) => {
                sys::handle_close(fwd[n]);
                fwd[n] = h;
            }
            Err(st) => {
                close_all(&fwd);
                sys::handle_close(job);
                sys::handle_close(image_vmo);
                return (st, None);
            }
        }
    }
    let result = image.spawn_exact_cancel(req.startup, &fwd, job, tok);
    // (the process holds the job now; ours is not needed, and must not be kept: a
    // handle to its own job's MANAGE would let the launcher outlive nothing useful)
    sys::handle_close(job);
    sys::handle_close(image_vmo);
    match result {
        // (the runtime owns the process handle from here: it closes it if the reply cannot go)
        Ok(proc) => (0, Some(proc)),
        Err(e) => {
            // (`spawn` consumed the forwarded handles)
            let st = match e {
                SpawnError::BadElf => status::BAD_ELF,
                SpawnError::AbiMismatch => status::ABI_MISMATCH,
                SpawnError::TooBig => abi::status::Status::TooBig.code(),
                SpawnError::Sys(s) => s,
                // (a limit on processes: the program's `EAGAIN`; the kernel's QUOTA of memory passes as it is and is `ENOMEM`, OD188)
                SpawnError::ProcessLimit => status::QUOTA,
            };
            (st, None)
        }
    }
}

/// A copy of the `len` bytes of VMO `src` in a VMO charged to `job` (READ, TRANSFER and INSPECT), or the status to answer: BAD_REQUEST for a length over `BLOCK_MAX`, the kernel's for a job that cannot hold it.
fn rehome_strings(src: u64, len: usize, job: u64, tok: &rt::offload::Token) -> Result<u64, i32> {
    if len > proto::startup::BLOCK_MAX {
        return Err(status::BAD_REQUEST);
    }
    let mut buf: Vec<u8> = Vec::new();
    if buf.try_reserve_exact(abi::limits::MAX_MSG_BYTES).is_err() {
        return Err(abi::status::Status::NoMemory.code());
    }
    buf.resize(abi::limits::MAX_MSG_BYTES, 0);
    let v = sys::vmo_create_bytes(len as u64, job, 0);
    if v.status != 0 {
        return Err(v.status);
    }
    let dst = v.a1 as u64;
    let mut at = 0usize;
    while at < len {
        let n = (len - at).min(buf.len());
        // (a VMO that cannot be read (not a VMO, no READ right, shorter than the strings, its pager failed) is a bad request; the thread's own write is the kernel's)
        let st = match tok.read_all(src, at as u64, &mut buf[..n]) {
            0 => sys::vmo_write_all(dst, at as u64, &buf[..n]),
            _ => status::BAD_REQUEST,
        };
        if st != 0 {
            sys::handle_close(dst);
            return Err(st);
        }
        at += n;
    }
    let d = sys::handle_duplicate(
        dst,
        abi::rights::Rights::READ.0
            | abi::rights::Rights::TRANSFER.0
            | abi::rights::Rights::INSPECT.0,
    );
    sys::handle_close(dst);
    if d.status != 0 {
        return Err(d.status);
    }
    Ok(d.a1 as u64)
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let Some(ch) = env.handle(Role::ServiceLaunch) else {
        return 3;
    };
    // (T294: every program runs in a job of its own, made under this one; a launcher without it would run programs in its own job, charged to
    // whatever the launcher is charged to and bounded by nothing of theirs)
    let Some(jobs) = env.handle(Role::Job) else {
        return 4;
    };
    let p = sys::port_create();
    if p.status != 0 {
        return 7;
    }
    let mut launcher = Launcher {
        core: Core::new(
            p.a1 as u64,
            POOL,
            MAX_REQ_BYTES,
            MAX_REQ_HANDLES,
            HOLD_TIMEOUT,
        ),
        pending: BTreeMap::new(),
        next: 1,
        jobs,
    };
    if launcher.core.add_conn(ch, svc::ROOT, ()).is_none() {
        return 9;
    }
    // (a violation by the client ends its connection, and with it the service: it has no other client)
    service::run(&mut launcher)
}
