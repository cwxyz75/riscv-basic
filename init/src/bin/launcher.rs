//! The launcher service (S4b, S4-SPEC section 6): builds and starts processes for its client. It
//! holds no filesystem authority of its own (the caller supplies the program as a VMO extent, and it only re-roots the directory
//! connections it is forwarded, each in an account of its own on its server). One client
//! channel (role `SERVICE_LAUNCH`); one request at a time.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use proto::file::status;
use proto::launch::{self, LaunchError};
use proto::startup::{Head, Role, Startup};
use rt::abi;
use rt::fs::Fs;
use rt::service::{self, Core, Service};
use rt::spawn::{self, SpawnError};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;

/// What a program started by the launcher may use (the job made for it, S4-SPEC section 6): its processes (`launch::MAX_PROCESSES`, 256, unless the
/// request names fewer: OD247; a program may `fork`, and a fork child is in its parent's job), up to 128 threads (a looper per connection,
/// SCHED-SMP-SPEC Q5), and its memory (image, stack, heap) is capped.
const PROGRAM_THREADS: u64 = 128;
// 136 MiB: the job is what stops a program's heap (it has no ceiling of its own, LLIM1) and so is a failed allocation, not a fault (kernel stacks
// and page tables are kernel bytes, T254; quota-defaults removes this limit)
const PROGRAM_PAGES: u64 = 34816;
/// Kernel objects the program may hold alive (handles are bounded separately), and bytes it may
/// leave queued in the channels and sockets it creates.
const PROGRAM_OBJECTS: u64 = 256;
/// Regions one program's address space may hold (PL8: the quota that replaced the constant).
const PROGRAM_REGIONS: u64 = 1024;
/// The highest base priority a program may give its own threads (the normal band's upper part).
const PROGRAM_MAX_PRIO: u8 = 20;
const PROGRAM_IPC_BYTES: u64 = 192 * 1024;

/// Request limits (S4-SPEC section 6, LLIM3): handles = image VMO + at most the startup message's (a channel message's 253 in all);
/// bytes = the 28-byte header plus the inline startup message, one channel message in all. (The startup's strings, when long, are in a VMO the
/// launcher forwards with the other handles and never reads.)
const MAX_REQ_BYTES: usize = abi::limits::MAX_MSG_BYTES;
const MAX_REQ_HANDLES: usize = launch::MAX_HANDLES;

/// What each program's account on a file server may use: R-SPEC's default (16 connections, 64 KiB held, 16 requests in
/// flight). A connection that is itself in a tighter account has this refused as "looser" (`BAD_REQUEST`), which ends the spawn (T297).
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
const POOL: svc::Limits = svc::Limits {
    conns: 4,
    held_bytes: 64 * 1024,
    inflight: 4,
    stream_bytes: 0,
    file_bytes: u32::MAX,
};
/// A reply the client has no room for is kept this long (ticks) before the connection is dropped.
const HOLD_TIMEOUT: u64 = 30_000;

struct Launcher {
    core: Core<()>,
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
}

impl Launcher {
    fn reply(&mut self, key: u64, txid: u32, status: i32, handle: Option<u64>) {
        let _ = self
            .core
            .send(key, launch::encode_reply(txid, status), handle);
    }

    /// Handle one request. The handles are ours to close or forward; a malformed request is answered with
    /// BAD_REQUEST (the runtime already ended a connection whose message did not even fit the buffers).
    fn spawn_for(&mut self, key: u64, msg: &[u8], hs: &[u64]) {
        let txid = proto::file::peek_txid(msg).unwrap_or(0);
        let req = match launch::decode_spawn(msg) {
            Ok(q) => q,
            Err(e) => {
                close_all(hs);
                let st = match e {
                    LaunchError::BadImage | LaunchError::BadStartup => status::BAD_REQUEST,
                    _ => status::BAD_REQUEST,
                };
                return self.reply(key, txid, st, None);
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
                return self.reply(key, txid, status::BAD_REQUEST, None);
            }
        };
        let image_vmo = hs[0];
        let mut fwd: Vec<u64> = hs[1..].to_vec();
        // (KLIM4: the image is streamed from its VMO as the program is made, never copied whole into this heap: a request that names bytes past the VMO's
        // end is BAD_REQUEST, and what the program's job cannot hold is refused where its memory is made. The handle stays open until the spawn is done)
        if spawn::VmoSource::new(image_vmo, req.image_offset, req.image_len).is_none() {
            close_all(hs);
            return self.reply(key, txid, status::BAD_REQUEST, None);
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
            return self.reply(key, txid, st, None);
        }
        // Every program gets a job of its own under the launcher's (S4.5): it can make no more
        // processes than its allowance (OD247), only a few threads, and a bounded amount of memory, whatever it does.
        // (PL8: the regions of its address space are a quota too, no constant: a field of the limits record, AC3)
        let j = sys::job_create_with(
            self.jobs,
            &sys::JobLimits::new([
                u64::from(launch::clamp_processes(req.processes)),
                PROGRAM_THREADS,
                PROGRAM_PAGES,
                0,
                PROGRAM_OBJECTS,
                PROGRAM_IPC_BYTES,
                0,
                u64::MAX,
            ])
            .with_regions(PROGRAM_REGIONS),
        );
        if j.status != 0 {
            close_all(&fwd);
            sys::handle_close(image_vmo);
            return self.reply(key, txid, j.status, None);
        }
        let job = j.a1 as u64;
        // Policy (SCHED-SMP-SPEC 4.9): a program runs in the normal band and may raise itself only to 20, with no
        // real-time budget. (Without this every job inherits the root's 63.)
        let _ = sys::job_set_sched(job, PROGRAM_MAX_PRIO, 0, 1024);
        // (LLIM3: the strings of a request over the inline limit are in a VMO the sender made, in its own job: here they are copied into one of the new
        // program's job, so the program pays for what it was given, and the sender's is closed at once; the copy is in pieces of one message's size, and the
        // sender's VMO is first held to be plain committed memory, so no read waits for a pager)
        if let Some(n) = startup.strings_handle.map(|n| n as usize) {
            match rehome_strings(fwd[n], startup.strings_len, job) {
                Ok(h) => {
                    sys::handle_close(fwd[n]);
                    fwd[n] = h;
                }
                Err(st) => {
                    close_all(&fwd);
                    sys::handle_close(job);
                    sys::handle_close(image_vmo);
                    return self.reply(key, txid, st, None);
                }
            }
        }
        let result = image.spawn_exact(req.startup, &fwd, job);
        // (the process holds the job now; ours is not needed, and must not be kept: a
        // handle to its own job's MANAGE would let the launcher outlive nothing useful)
        sys::handle_close(job);
        sys::handle_close(image_vmo);
        match result {
            // (the runtime owns the process handle from here: it closes it if the reply cannot go)
            Ok(proc) => self.reply(key, txid, 0, Some(proc)),
            Err(e) => {
                // (`spawn` consumed the forwarded handles)
                let st = match e {
                    SpawnError::BadElf => status::BAD_ELF,
                    SpawnError::AbiMismatch => status::ABI_MISMATCH,
                    SpawnError::TooBig => abi::status::Status::TooBig.code(),
                    SpawnError::Sys(s) => s,
                };
                self.reply(key, txid, st, None)
            }
        }
    }
}

/// A copy of the `len` bytes of VMO `src` in a VMO charged to `job` (READ, TRANSFER and INSPECT), or the status to answer: BAD_REQUEST for a VMO that is
/// not plain committed memory (a read of it could wait on its pager) or is over `BLOCK_MAX`, the kernel's for a job that cannot hold it.
fn rehome_strings(src: u64, len: usize, job: u64) -> Result<u64, i32> {
    if len > proto::startup::BLOCK_MAX || !startup::plain_committed_vmo(src, len) {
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
        let st = match sys::vmo_read_all(src, at as u64, &mut buf[..n]) {
            0 => sys::vmo_write_all(dst, at as u64, &buf[..n]),
            e => e,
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
        jobs,
    };
    if launcher.core.add_conn(ch, svc::ROOT, ()).is_none() {
        return 9;
    }
    // (a violation by the client ends its connection, and with it the service: it has no other client)
    service::run(&mut launcher)
}
