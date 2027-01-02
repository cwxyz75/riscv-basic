//! The launcher service (S4b, S4-SPEC section 6): builds and starts processes for its client. It
//! holds no filesystem authority of its own (the caller supplies the program as a VMO extent, and it only re-roots the directory
//! connections it is forwarded, each in an account of its own on its server). One client
//! channel (role `SERVICE_LAUNCH`, and a second, `ServiceLaunchSecond`, when it is given one); one request at a time a connection.
//!
//! **A start is a state machine on the service loop** (AVR4, OD416, S4-SPEC amendment of 2026-12-16 items 1 and 2): `Start`, kept in a map by id, goes
//! decoding, accounting (the namespace's directory connections), the program's job, **copying the strings** (`rt::aread::Reader` into a VMO of the program's job, when
//! the startup's strings are over the inline limit and came in a VMO), **loading the image** (`rt::spawn::Load`), the answer. Everything that is not a read of the
//! client's memory runs on the loop as it always did; the reads are read requests bound on the loop's port under `TASK | id`, one outstanding at a time, so a
//! pager the client controls (or a page of its own that went to swap) stalls its own start and nothing else: the loop serves its other connections, and the
//! launcher has **no thread but its loop's**. Every request is **charged to the program's new job** (made before the first read): what a stalled start holds, one
//! buffer and one record, and the job, the process and the copied strings it had made, is the asker's and its ancestors' (OD409). The connection is parked while
//! its start waits and the client's PEER_CLOSED is bound under `GONE | id`. **Cancel is dropping the `Start`**: its `Drop` closes the pending request, the process, the
//! job and the copied VMO, in that order; there is no flag, no interrupt and no thread to wait for. The answer carries the process and the program's job
//! (MANAGE and TRANSFER only), for the asker to name as the payer of what it reads on the program's behalf.
//!
//! **Dynamic programs** (DL1): a program whose `PT_INTERP` names `libos.so` is started as the boot image's `libos.so` (role `BootImage`) and given a
//! loader-service channel: the one its asker named, else a new one of the launcher's (role `LoaderService`). That one call (`Clone`) is the only thing the
//! loop waits for a server for in a load: it is to `memfsd`, which answers at once, and never to the client.
//!
//! **PIDs** (SGN6): a request with a bind token (`OP_SPAWN_BOUND`) is for a program `pidd` knows. The launcher binds it (role `ServicePid`, a connection
//! that can only bind) **before it starts**, with the strings `/proc` shows, tags the program's `/proc` connection with its PID, and names the PID in the
//! answer. A program it cannot bind is not started; a token given to a launcher with no `ServicePid` is refused.
#![no_std]
#![no_main]

use core::task::Poll;
use falloc::{FMap, FVec, Reserved};
use proto::file::status;
use proto::launch;
use proto::startup::RoleRefused;
use proto::startup::{Head, Role, Startup, StartupError};
use rt::abi;
use rt::abi::signals;
use rt::aread::{Reader, Sink};
use rt::fs::Fs;
use rt::service::{self, Core, Req, Service};
use rt::spawn::{self, Load, LoadStep, SpawnError};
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
/// `Err` is a status for the spawn reply: a server that did not answer in time, has no room for the account (`QUOTA`, no memory), or found the limits wrong (`BAD_REQUEST`: a request looser than the
/// connection's own account, or a file-bytes limit it cannot hold), which ends the spawn as it ends the shell's start
/// (`shell_core::mint_outcome`): the program is never run outside the account that was meant for it (a hung server makes spawns fail after its
/// reply timeout); the caller closes every handle in `fwd`.
fn account_namespace(startup: &Head, fwd: &mut [u64]) -> Result<(), i32> {
    for &(_, idx) in &startup.namespace {
        let slot = &mut fwd[idx as usize];
        let mut dir = Fs::new(*slot);
        match shell_core::mint_outcome(dir.account_same_rights(&PROGRAM_ACCOUNT).map_err(i32::from))
        {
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
    /// The starts being served, by the number their keys carry.
    pending: FMap<u64, Start>,
    next: u64,
    /// The job each program's job is made under.
    jobs: u64,
    /// The connection to `pidd` programs are bound on (0: none, and a request with a token is refused).
    pidd: u64,
    clock: ClockViews,
}

impl Service for Launcher {
    type Conn = ();

    fn core(&mut self) -> &mut Core<()> {
        &mut self.core
    }

    fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        self.spawn_for(rq, msg, hs);
    }

    fn closed(&mut self, _conn: ()) {}

    /// A start's read request completed (`TASK | n`), or its client's channel closed while it waited (`GONE | n`).
    fn other_event(&mut self, key: u64, _observed: u32) {
        if key & GONE == GONE {
            self.cancel(key & !GONE);
        } else if key & TASK != 0 {
            self.step(key & !TASK);
        }
    }
}

/// The loop's keys for what a start waits on (the top bit set, as every key that is not a connection's): `TASK | n` is the read request's completion,
/// `GONE | n` the client's channel closing meanwhile.
const TASK: u64 = 1 << 63;
const GONE: u64 = (1 << 63) | (1 << 62);

/// The statuses a start's steps answer with.
fn status_of(e: SpawnError) -> i32 {
    match e {
        SpawnError::BadElf => status::BAD_ELF,
        SpawnError::AbiMismatch => status::ABI_MISMATCH,
        SpawnError::TooBig => abi::status::Status::TooBig.code(),
        SpawnError::Sys(s) => s,
        // (a limit on processes: the program's `EAGAIN`; the kernel's QUOTA of memory passes as it is and is `ENOMEM`, OD188)
        SpawnError::ProcessLimit => status::QUOTA,
    }
}

/// Where a start is. (The load is big and the variants are never moved once a start is in the map: a box would be an allocation the heap may refuse.)
#[allow(clippy::large_enum_variant)]
enum Stage {
    /// Nothing is being read (the start is not begun, or is over).
    Idle,
    /// The startup's strings are being copied from the client's VMO to a VMO of the program's job.
    Strings(Reader),
    /// The image is being read and the process built.
    Image(Load),
}

/// The strings of a request that did not fit inline: the handle the client sent (index into `Start::fwd`), and the copy being made (a VMO of the program's job,
/// with every right until the copy is done; 0 once it is given away).
struct Strings {
    at: usize,
    copy: u64,
}

/// The status a failed read of the client's VMO answers: the kernel's own for a refusal of memory (`QUOTA` of the program's job, `NO_MEMORY`), BAD_REQUEST for
/// anything the client's VMO did (not a VMO, no READ right, shorter than the strings, its pager failed).
fn read_status(c: i32) -> i32 {
    if c == abi::status::Status::Quota.code() || c == abi::status::Status::NoMemory.code() {
        c
    } else {
        status::BAD_REQUEST
    }
}

/// What a step of a start says.
enum Next {
    /// A read is outstanding: bind it (`rebind`: a new request's handle), or arm the binding again.
    Waiting { rebind: bool },
    /// The start is over: the process, or the status to answer.
    Answer(Result<u64, i32>),
}

/// How many read requests one turn of the loop takes for a start whose requests are complete as soon as they are made (see `Start::drive`).
const INLINE_TURNS: usize = 32;

/// One request being served (AVR4). Everything it holds is closed by its `Drop`, in the order that matters: the pending read request first (the cancel), then
/// the process the image's load made, then the program's job, then the copied strings.
struct Start {
    /// The request: its connection, and the reply id its answer is made with.
    rq: Req,
    txid: u32,
    stage: Stage,
    /// The program's job, with MANAGE (ours): 0 until it is made.
    job: u64,
    /// The image's VMO (element 0 of the request's handles; ours), and the extent in it.
    image_vmo: u64,
    image: spawn::ImageRef,
    /// The startup message, for the load (it is delivered to the program).
    startup: FVec<u8>,
    /// The handles the program is given, the request's after the image's; consumed by the load.
    fwd: FVec<u64>,
    strings: Option<Strings>,
    /// SGN6, a request with a bind token: what its load binds the program with.
    bound: Option<Bound>,
    /// The PID the program was bound with (0: none).
    pid: u32,
    /// `job` is the asker's (SGN9): no job was made, and it goes back in the reply.
    in_job: bool,
    /// SGN5: the launcher's views of the clock page and the clock object, of which each program is given duplicates.
    clock: ClockViews,
}

/// SGN5: the read-only view of the clock page and the clock object (no SET) the launcher was given (0: none).
#[derive(Clone, Copy, Default)]
struct ClockViews {
    page: u64,
    step: u64,
}

/// The bind token of a request (0 once the load has it) and what `/proc` is to show of the program.
struct Bound {
    pidd: u64,
    token: u64,
    argc: u32,
    envc: u32,
    /// A VMO of the strings' block (0 once the load has it, or if the program has no strings).
    strings: u64,
    len: u64,
    /// The program's `/proc` connection (0: none): a value of `Start::fwd`, not owned here.
    proc_ns: u64,
}

impl Drop for Start {
    fn drop(&mut self) {
        // (the request, then the process the load made: the `Load`'s own drop does both, in that order)
        drop(core::mem::replace(&mut self.stage, Stage::Idle));
        if self.job != 0 {
            sys::handle_close(self.job);
        }
        if let Some(s) = self.strings.take() {
            if s.copy != 0 {
                sys::handle_close(s.copy);
            }
        }
        close_all(&self.fwd);
        if let Some(b) = &self.bound {
            for h in [b.token, b.strings] {
                if h != 0 {
                    sys::handle_close(h);
                }
            }
        }
        if self.image_vmo != 0 {
            sys::handle_close(self.image_vmo);
        }
    }
}

impl Start {
    /// Decode the request, account the namespace, make the program's job and make the first read request; or the status to answer, with every handle of the
    /// request closed. A malformed request is BAD_REQUEST (the runtime already ended a connection whose message did not even fit the buffers). Nothing here waits for
    /// the client's memory.
    fn begin(
        jobs: u64,
        pidd: u64,
        clock: ClockViews,
        rq: Req,
        txid: u32,
        msg: &[u8],
        hs: &[u64],
    ) -> Result<(Start, Next), (i32, u64)> {
        let no_memory = abi::status::Status::NoMemory.code();
        // (the copies the start owns are asked of the heap before anything is made: a refusal is NO_MEMORY and the connection lives)
        // (element 1 of a bound request is its token: it is the start's, not the program's)
        let bound = launch::decode_spawn(msg).is_ok_and(|r| r.bound);
        let in_job = launch::decode_spawn(msg).is_ok_and(|r| r.in_job);
        let token_at = usize::from((bound || in_job) && hs.len() > 1);
        let token = if bound && token_at == 1 { hs[1] } else { 0 };
        let job = if in_job && token_at == 1 { hs[1] } else { 0 };
        let Ok(fwd) = FVec::try_from_slice(hs.get(1 + token_at..).unwrap_or(&[])) else {
            close_all_but_job(hs, job);
            return Err((no_memory, job));
        };
        let mut st = Start {
            rq,
            txid,
            stage: Stage::Idle,
            job,
            in_job,
            image_vmo: hs.first().copied().unwrap_or(0),
            image: spawn::ImageRef {
                vmo: 0,
                offset: 0,
                len: 0,
            },
            startup: FVec::new(),
            fwd,
            strings: None,
            bound: (token != 0).then_some(Bound {
                pidd,
                token,
                argc: 0,
                envc: 0,
                strings: 0,
                len: 0,
                proc_ns: 0,
            }),
            pid: 0,
            clock,
        };
        // (from here every handle is the start's: a refusal drops it, but for the asker's job, which goes back)
        match st.prepare(jobs, pidd, token, msg, hs) {
            Ok(next) => Ok((st, next)),
            Err(e) => Err((e, st.take_borrowed_job())),
        }
    }

    /// The asker's job, taken from the start to be sent back (0: the job is the start's own, and goes with it).
    fn take_borrowed_job(&mut self) -> u64 {
        if self.in_job {
            core::mem::take(&mut self.job)
        } else {
            0
        }
    }

    fn prepare(
        &mut self,
        jobs: u64,
        pidd: u64,
        token: u64,
        msg: &[u8],
        hs: &[u64],
    ) -> Result<Next, i32> {
        let no_memory = abi::status::Status::NoMemory.code();
        let st = self;
        let req = launch::decode_spawn(msg).map_err(|_| status::BAD_REQUEST)?;
        // Element 0 is the image VMO; the rest are forwarded and must all be named by the
        // startup message (an unnamed handle would be authority handed over by mistake).
        // (a refusal of memory is not a bad message)
        let startup_status = |e| match e {
            StartupError::NoMemory => no_memory,
            _ => status::BAD_REQUEST,
        };
        if hs.is_empty() || (req.bound && token == 0) || (req.in_job && st.job == 0) {
            return Err(status::BAD_REQUEST);
        }
        // (a program that cannot be bound is not started)
        if req.bound && pidd == 0 {
            return Err(abi::status::Status::AccessDenied.code());
        }
        let startup = Startup::decode_head(req.startup, st.fwd.len()).map_err(startup_status)?;
        // (an inline message's strings are checked here too; a split one's are in a VMO the program checks the copy of)
        if startup.strings_handle.is_none() {
            startup
                .with_strings(&req.startup[startup.head_len..])
                .map_err(startup_status)?;
        }
        // (KLIM4: the image is streamed from its VMO as the program is made, never copied whole into this heap: a request that names bytes past the VMO's
        // end is BAD_REQUEST, and what the program's job cannot hold is refused where its memory is made. The handle stays open until the start is over)
        if spawn::VmoSource::new(st.image_vmo, req.image_offset, req.image_len).is_none() {
            return Err(status::BAD_REQUEST);
        }
        st.image = spawn::ImageRef {
            vmo: st.image_vmo,
            offset: req.image_offset,
            len: req.image_len,
        };
        st.startup = service::try_copy(req.startup).ok_or(no_memory)?;
        // Every directory connection the program is given becomes the root of an account of its own on its file server (OD186,
        // R-SPEC section 3): what the program opens or clones is charged to that account and stops at its limit.
        account_namespace(&startup, &mut st.fwd)?;
        if let Some(b) = st.bound.as_mut() {
            b.argc = startup.argc as u32;
            b.envc = startup.envc as u32;
            b.proc_ns = startup
                .namespace
                .iter()
                .find(|(path, _)| path[..] == *b"/proc")
                .and_then(|&(_, i)| st.fwd.get(i as usize).copied())
                .unwrap_or(0);
        }
        // (an `exec`'s new image starts in its caller's job, as it is)
        if !st.in_job {
            // Every program gets a job of its own under the launcher's (S4.5): it can make no more processes than its allowance (OD247) and no jobs, and
            // everything else is bounded by the job above and the machine (OD406: no per-program count or quota of the launcher's own).
            let (words, deny) = launch::program_limits(req.processes);
            let j = sys::job_create_with(jobs, &sys::JobLimits::new(words).with_deny(deny));
            if j.status != 0 {
                return Err(j.status);
            }
            st.job = j.a1 as u64;
            // Policy (SCHED-SMP-SPEC 4.9): a program runs in the normal band and may raise itself only to 20, with no
            // real-time budget. (Without this every job inherits the root's 63.)
            // (the ceiling of the pager's priority, 21, rests on this cap (OD395): a program whose job could not be capped is not started)
            let sched = sys::job_set_sched(st.job, PROGRAM_MAX_PRIO, 0, 1024);
            if sched.status != 0 {
                return Err(sched.status);
            }
        }
        // (LLIM3: the strings of a request over the inline limit are in a VMO the sender made, in its own job: they are copied into one of the new program's job, so
        // the program pays for what it was given, and the sender's is closed at once. The copy is a read request a piece at a time, charged to the program's job,
        // whatever backs the sender's VMO (a pager the sender controls, or its own page that went to swap): the launcher waits for none of it)
        if let Some(n) = startup.strings_handle.map(|n| n as usize) {
            let len = startup.strings_len;
            if len > proto::startup::BLOCK_MAX {
                return Err(status::BAD_REQUEST);
            }
            let v = sys::vmo_create_bytes(len as u64, st.job, 0);
            if v.status != 0 {
                return Err(v.status);
            }
            let copy = v.a1 as u64;
            st.strings = Some(Strings { at: n, copy });
            if let Some(b) = st.bound.as_mut() {
                b.len = len as u64;
            }
            let src = *st.fwd.get(n).ok_or(status::BAD_REQUEST)?;
            let rd = Reader::start(src, 0, len as u64, st.job, Sink::ToVmo { vmo: copy, at: 0 })
                .map_err(read_status)?;
            st.stage = Stage::Strings(rd);
        } else {
            st.inline_strings(startup.head_len)?;
            st.begin_load()?;
        }
        Ok(st.first())
    }

    /// A bound program's inline strings are put in a VMO of its job for `pidd` to keep.
    fn inline_strings(&mut self, head_len: usize) -> Result<(), i32> {
        let Some(b) = self.bound.as_mut() else {
            return Ok(());
        };
        let block = self.startup.get(head_len..).unwrap_or(&[]);
        if block.is_empty() {
            return Ok(());
        }
        let v = sys::vmo_create_bytes(block.len() as u64, self.job, 0);
        if v.status != 0 {
            return Err(v.status);
        }
        b.strings = v.a1 as u64;
        b.len = block.len() as u64;
        let w = sys::vmo_write(b.strings, 0, block.as_ptr(), block.len()).status;
        if w != 0 {
            return Err(w);
        }
        Ok(())
    }

    /// Start the image's load (`Load::start` consumes the forwarded handles, whatever it answers).
    fn begin_load(&mut self) -> Result<(), i32> {
        let fwd = core::mem::take(&mut self.fwd);
        // (the gate takes the token and the strings: its drop, the load's, closes what it did not use)
        let gate = self.bound.as_mut().map(|b| {
            let vmo = core::mem::take(&mut b.strings);
            let strings = (vmo != 0).then_some(rt::pid::Strings {
                vmo,
                argc: b.argc,
                envc: b.envc,
                len: b.len,
            });
            rt::pid::Gate::new(b.pidd, core::mem::take(&mut b.token), strings, b.proc_ns)
        });
        // (every program holds the clock page and the clock object, from here: SGN5. One that cannot be given them is not started)
        let (fwd, startup) = self.with_clock(fwd)?;
        match Load::start(self.image, &startup, &fwd, self.job, gate) {
            Ok(l) => {
                self.stage = Stage::Image(l);
                Ok(())
            }
            Err(e) => Err(status_of(e)),
        }
    }

    /// The startup message and handles with the clock's two roles added (a client that named one of them itself keeps its own).
    fn with_clock(&mut self, fwd: FVec<u64>) -> Result<(FVec<u64>, FVec<u8>), i32> {
        let mut fwd = fwd;
        let mut startup = core::mem::take(&mut self.startup);
        for (role, own) in [
            (Role::Clock, self.clock.page),
            (Role::ClockStep, self.clock.step),
        ] {
            if own == 0 {
                continue;
            }
            let made = proto::startup::with_required_role(&startup, &fwd, role, || {
                let d = sys::handle_duplicate(own, rt::abi::rights::Rights::SAME.0);
                (d.status == 0).then_some(d.a1 as u64)
            });
            match made {
                Ok((bytes, hs)) => (startup, fwd) = (bytes, hs),
                Err(e) => {
                    close_all(&fwd);
                    return Err(match e {
                        RoleRefused::NoRoom => status::ARG_TOO_BIG,
                        RoleRefused::NoMemory | RoleRefused::NoHandle => {
                            abi::status::Status::NoMemory.code()
                        }
                    });
                }
            }
        }
        Ok((fwd, startup))
    }

    /// What the first step says: see [`Start::drive`].
    fn first(&mut self) -> Next {
        self.drive(false)
    }

    /// Go on as far as the start can without waiting: a read request the kernel has already completed (a resident VMO: the boot image, a client's VMO in memory)
    /// is taken at once, not bound and waited for on the port, and the next one is made; the start waits for the port only for a request that is not complete.
    /// `bound`: the request outstanding has its binding. At most [`INLINE_TURNS`] requests are taken in one turn, so that one start does not hold the loop for
    /// the length of an image (another connection's request is served between the turns). The `rebind` of the `Waiting` it returns is for the request
    /// that is outstanding now.
    fn drive(&mut self, mut bound: bool) -> Next {
        for _ in 0..INLINE_TURNS {
            match self.advance() {
                // (a new request, not bound yet: it may be complete already)
                Next::Waiting { rebind: true } => bound = false,
                Next::Waiting { rebind: false } => return Next::Waiting { rebind: !bound },
                done @ Next::Answer(_) => return done,
            }
        }
        Next::Waiting { rebind: !bound }
    }

    /// The bound request completed (or the caller says so): take its result and go on.
    fn advance(&mut self) -> Next {
        match &mut self.stage {
            Stage::Idle => Next::Answer(Err(status::BAD_REQUEST)),
            Stage::Strings(rd) => {
                let a = rd.advance();
                match a.poll {
                    Poll::Pending => Next::Waiting { rebind: a.rebind },
                    // (the sender's VMO failing is a bad request; ours refusing the write is the kernel's)
                    Poll::Ready(Err(c)) => {
                        Next::Answer(Err(if rd.sink_failed() { c } else { read_status(c) }))
                    }
                    Poll::Ready(Ok(())) => self.strings_done(),
                }
            }
            Stage::Image(l) => match l.advance() {
                LoadStep::Waiting { rebind } => Next::Waiting { rebind },
                LoadStep::Done(Ok(p)) => {
                    self.pid = l.pid();
                    Next::Answer(Ok(p))
                }
                LoadStep::Done(Err(e)) => Next::Answer(Err(status_of(e))),
            },
        }
    }

    /// The strings are copied: the program is given the copy (READ, TRANSFER and INSPECT) in place of the client's VMO, which is closed; the load begins.
    fn strings_done(&mut self) -> Next {
        // (the reader and its request are over: the load's first request is bound under the same key)
        self.stage = Stage::Idle;
        let Some(s) = self.strings.as_mut() else {
            return Next::Answer(Err(status::BAD_REQUEST));
        };
        let d = sys::handle_duplicate(
            s.copy,
            abi::rights::Rights::READ.0
                | abi::rights::Rights::TRANSFER.0
                | abi::rights::Rights::INSPECT.0,
        );
        if d.status != 0 {
            return Next::Answer(Err(d.status));
        }
        // (`pidd` keeps the same copy: the program's strings as they were given to it)
        if let Some(b) = self.bound.as_mut() {
            let k = sys::handle_duplicate(s.copy, abi::rights::Rights::SAME.0);
            if k.status != 0 {
                sys::handle_close(d.a1 as u64);
                return Next::Answer(Err(k.status));
            }
            b.strings = k.a1 as u64;
        }
        sys::handle_close(s.copy);
        s.copy = 0;
        sys::handle_close(self.fwd[s.at]);
        self.fwd[s.at] = d.a1 as u64;
        match self.begin_load() {
            Ok(()) => self.first(),
            Err(st) => Next::Answer(Err(st)),
        }
    }
}

/// [`close_all`], sparing the asker's job (0: none), which is sent back to it.
fn close_all_but_job(hs: &[u64], job: u64) {
    for &h in hs {
        if h != job {
            sys::handle_close(h);
        }
    }
}

impl Launcher {
    fn reply(&mut self, rq: Req, txid: u32, status: i32) {
        let _ = self
            .core
            .reply_copy(rq, &launch::reply_bytes(txid, status), None);
    }

    /// A refusal, with the asker's job sent back if the request brought one (`job` 0: none).
    fn refuse(&mut self, rq: Req, txid: u32, status: i32, job: u64) {
        if job == 0 {
            return self.reply(rq, txid, status);
        }
        let bytes = service::try_copy(&launch::reply_bytes(txid, status));
        match (bytes, FVec::try_with_capacity(1)) {
            (Some(bytes), Ok(mut hv)) => {
                hv.try_push(job).reserved();
                let _ = self.core.reply_handles(rq, bytes, hv);
            }
            // (no memory for the reply with it: the job handle is lost to its owner, who reads it as none)
            _ => {
                sys::handle_close(job);
                self.reply(rq, txid, status);
            }
        }
    }

    /// Begin one request: everything up to the first read runs here, and then the connection is parked (read no more, as a request waits for its answer), the
    /// request's completion and the client's channel closing are bound, and the loop goes on (AVR4). A refusal is answered with its status, never made to wait.
    fn spawn_for(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        let txid = proto::file::peek_txid(msg).unwrap_or(0);
        // (the map's room is made before anything else is: the insert below cannot fail)
        if self.pending.reserve(1).is_err() {
            let in_job = launch::decode_spawn(msg).is_ok_and(|r| r.in_job);
            let job = hs.get(1).copied().filter(|_| in_job).unwrap_or(0);
            close_all_but_job(hs, job);
            return self.refuse(rq, txid, abi::status::Status::NoMemory.code(), job);
        }
        let (start, next) = match Start::begin(self.jobs, self.pidd, self.clock, rq, txid, msg, hs)
        {
            Ok(x) => x,
            Err((st, job)) => return self.refuse(rq, txid, st, job),
        };
        let id = self.next;
        self.next += 1;
        match next {
            Next::Answer(res) => self.answer(start, res),
            Next::Waiting { .. } => {
                self.pending.insert_reserved(id, start).map(drop).reserved();
                let port = self.core.port();
                // (the client's end, for its closing: the parked connection is not watched by the loop)
                let gone = self.core.channel_of(key).is_some_and(|ch| {
                    sys::port_bind(port, ch, signals::PEER_CLOSED, GONE | id).status == 0
                });
                if gone && self.bind(id, true) {
                    self.core.park(key);
                } else {
                    self.finish(id, Err(abi::status::Status::NoMemory.code()));
                }
            }
        }
    }

    /// Bind (or arm again) the request start `id` waits for, under `TASK | id`.
    fn bind(&mut self, id: u64, rebind: bool) -> bool {
        let Some(st) = self.pending.get(&id) else {
            return false;
        };
        let key = TASK | id;
        if !rebind {
            return self.core.rearm_read(key);
        }
        match &st.stage {
            Stage::Strings(r) => self.core.bind_read(r, key),
            Stage::Image(l) => self.core.bind_load(l, key),
            Stage::Idle => false,
        }
    }

    /// A start's read request completed.
    fn step(&mut self, id: u64) {
        let Some(st) = self.pending.get_mut(&id) else {
            return;
        };
        match st.drive(true) {
            Next::Waiting { rebind } => {
                if !self.bind(id, rebind) {
                    self.finish(id, Err(abi::status::Status::NoMemory.code()));
                }
            }
            Next::Answer(res) => self.finish(id, res),
        }
    }

    /// The client's channel closed while its start waited: the `Start` is dropped (the request, the process, the job and the copied strings are closed, in that
    /// order), and the connection is read again, which finds its end.
    fn cancel(&mut self, id: u64) {
        let Some(st) = self.pending.remove(&id) else {
            return;
        };
        let conn = st.rq.key;
        drop(st);
        sys::port_unbind(self.core.port(), GONE | id);
        sys::port_unbind(self.core.port(), TASK | id);
        self.core.resume(conn);
    }

    /// A parked start is over with `res`.
    fn finish(&mut self, id: u64, res: Result<u64, i32>) {
        let Some(st) = self.pending.remove(&id) else {
            return;
        };
        sys::port_unbind(self.core.port(), GONE | id);
        sys::port_unbind(self.core.port(), TASK | id);
        let conn = st.rq.key;
        self.answer(st, res);
        self.core.resume(conn);
    }

    /// Answer the start's client: the status, or on success the process and the program's job (MANAGE and TRANSFER only, S4-SPEC amendment item 2). The `Start` is
    /// dropped first, so that what a refused start made is gone before the client sees the answer.
    fn answer(&mut self, st: Start, res: Result<u64, i32>) {
        let (rq, txid) = (st.rq, st.txid);
        let no_memory = abi::status::Status::NoMemory.code();
        let mut st = st;
        let proc = match res {
            Ok(p) => p,
            Err(s) => {
                let job = st.take_borrowed_job();
                drop(st);
                return self.refuse(rq, txid, s, job);
            }
        };
        // (the asker's job is moved back as it came; one made here is duplicated, and ours is closed with the start)
        let borrowed = st.take_borrowed_job();
        let job = if borrowed != 0 {
            rt::Ret {
                status: 0,
                a1: borrowed as usize,
                a2: 0,
                a3: 0,
            }
        } else {
            sys::handle_duplicate(
                st.job,
                abi::rights::Rights::MANAGE.0 | abi::rights::Rights::TRANSFER.0,
            )
        };
        // (the program holds its job now; ours, and the image's handle, are closed with the start)
        let pid = st.pid;
        drop(st);
        let bytes = service::try_copy(&launch::reply_pid_bytes(txid, pid));
        let hv = FVec::try_with_capacity(launch::REPLY_HANDLES);
        // (ours to end it with, if the reply cannot be given: the handles sent are gone with the attempt)
        let kill = sys::handle_duplicate(proc, abi::rights::Rights::SAME.0);
        let (0, 0, Some(bytes), Ok(mut hv)) = (job.status, kill.status, bytes, hv) else {
            // (nobody will have its handle: it is ended, not only closed, as the process server holds one too; its job goes with it)
            sys::process_kill(proc, -1);
            sys::handle_close(proc);
            if job.status == 0 && borrowed == 0 {
                sys::handle_close(job.a1 as u64);
            }
            if kill.status == 0 {
                sys::handle_close(kill.a1 as u64);
            }
            let s = if job.status != 0 {
                job.status
            } else if kill.status != 0 {
                kill.status
            } else {
                no_memory
            };
            return self.refuse(rq, txid, s, borrowed);
        };
        hv.try_push(proc).reserved();
        hv.try_push(job.a1 as u64).reserved();
        // (a refusal tells the client that nothing started: the process server's handle would keep the program alive, so it is ended here.
        // A caller that is gone counts as answered: its program is an orphan with its PID)
        if self.core.reply_handles(rq, bytes, hv) != service::Sent::Sent {
            sys::process_kill(kill.a1 as u64, -1);
        }
        sys::handle_close(kill.a1 as u64);
    }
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
            rt::service::Frame::Launch,
        ),
        pending: FMap::new(),
        next: 1,
        jobs,
        pidd: env.handle(Role::ServicePid).unwrap_or(0),
        clock: ClockViews {
            page: env.handle(Role::Clock).unwrap_or(0),
            step: env.handle(Role::ClockStep).unwrap_or(0),
        },
    };
    if launcher.core.add_conn(ch, svc::ROOT, ()).is_none() {
        return 9;
    }
    // (DL1: the boot image's `libos.so` is what a dynamic program is started as; a launcher given no image starts static programs alone)
    if let Some(image) = env.handle(Role::BootImage) {
        if !spawn::set_interpreter(image) {
            sys::debug_write(b"launcher: no lib/libos.so: dynamic programs are refused\n");
        }
    }
    // (DL1: the session's loader service, `memfsd`'s `/lib`; each dynamic program is given a channel of its own of it)
    if let Some(ch) = env.handle(Role::LoaderService) {
        if !spawn::set_loader_service(ch) {
            return 9;
        }
    }
    // (a second client, when the starter gave one: each connection has one start at a time, and a start waiting on one's pager stalls that connection alone)
    if let Some(second) = env.handle(Role::ServiceLaunchSecond) {
        if launcher.core.add_conn(second, svc::ROOT, ()).is_none() {
            return 9;
        }
    }
    // (a violation by the client ends its connection, and the service ends with its last)
    service::run(&mut launcher)
}
