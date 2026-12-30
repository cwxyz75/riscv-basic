//! Starting programs from C (UV8, OD118). A program the shell started with a spawn grant holds a channel to the shell
//! (`Role::ServiceSpawn`, `proto::spawn`); with it `posix_spawn`, `execve` and `vfork` work, and `waitpid` and `kill` act on the
//! children it started. Without the grant they fail with `ENOSYS`, as before.
//!
//! There is no `fork` and no address-space replacement here. `execve` is "start the program, wait for it, exit with its status",
//! except in the child of a `vfork`: the child runs in the caller until its first `execve` (or `_exit`), and that call returns
//! to the caller of `vfork` with the new program's pid (a `longjmp` to where `vfork` was called), which is what the caller of a
//! real `vfork` sees. The child must not return from the function that called `vfork`, change locals other than the pid, or
//! call anything but `exec*` and `_exit` (the same rules as POSIX). One `vfork` at a time per process, and the child must be the only thread to call `exec*` or `_exit` meanwhile.

use crate::errno;
use crate::fd::{Entry, Passing, Spawned};
use crate::setjmp::{JmpBuf, JMP_BUF_WORDS};
use crate::sync::Mutex;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void, CStr};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use proto::file::status as ps;
use rt::abi::rights::Rights;
use rt::abi::signals;
use rt::sync::Semaphore;
use rt::sys;
use waitcore::stops::{Report, Stops};

static SPAWN_CH: AtomicU64 = AtomicU64::new(0);
/// Transaction numbers for requests.
static NEXT_TX: AtomicU32 = AtomicU32::new(1);
/// Where there is no process server (the kernel tests' programs): numbers for the children that ended before they began, above every
/// PID a server gives.
static NEXT_PSEUDO: AtomicU32 = AtomicU32::new(proto::pid::PID_LIMIT);

/// Install the spawn channel (start-up); 0 means the program holds no grant.
pub fn init(ch: u64) {
    SPAWN_CH.store(ch, Ordering::Relaxed);
}

struct Child {
    pid: c_int,
    /// The process handle, or 0 once the child is known to be over (or for one that ended before it began: a `vfork` child
    /// whose `exec` failed).
    h: u64,
    /// The koid of the process (0 for one that ended before it began): what a `pidfd` names it by (DSC5).
    koid: u64,
    done: Option<i32>,
    /// The bind token of a made-up number's reservation (SGN6; 0: none): held while the child is known, so that the process server
    /// gives the number to no other process meanwhile.
    held: u64,
    /// Its stops, as the ports told and `waitpid` was told.
    stops: Stops,
}

/// The children, by a number of their own (the order they were started in, and their key on the signal port: a pid of the
/// shell's and one of a `fork` child are numbers of two sources), with what `waitpid` looks for kept aside, so that no call
/// visits every child.
struct Children {
    all: BTreeMap<u64, Child>,
    by_pid: BTreeSet<(c_int, u64)>,
    /// The children by the koid of their process (DSC5): `waitid(P_PIDFD)` and `pidfd_send_signal` find the child a pidfd names without a walk.
    by_koid: BTreeMap<u64, u64>,
    /// Those that are over and not yet waited for.
    done: BTreeSet<u64>,
    /// Those that are stopped, or whose stop was reported and whose going on was not yet.
    held: BTreeSet<u64>,
}

impl Children {
    const fn new() -> Self {
        Children {
            all: BTreeMap::new(),
            by_pid: BTreeSet::new(),
            by_koid: BTreeMap::new(),
            done: BTreeSet::new(),
            held: BTreeSet::new(),
        }
    }

    fn insert(&mut self, pid: c_int, h: u64, koid: u64, done: Option<i32>) -> u64 {
        // (under the table's lock, so that who reads it and then takes the lock finds every child below it)
        let serial = NEXT_SERIAL.fetch_add(1, Ordering::SeqCst);
        self.all.insert(
            serial,
            Child {
                pid,
                h,
                koid,
                done,
                held: 0,
                stops: Stops::default(),
            },
        );
        self.by_pid.insert((pid, serial));
        if koid != 0 {
            self.by_koid.insert(koid, serial);
        }
        serial
    }

    /// [`Children::insert`] of a child whose number is held by the reservation `held` (0: none).
    fn insert_holding(
        &mut self,
        pid: c_int,
        h: u64,
        koid: u64,
        done: Option<i32>,
        held: u64,
    ) -> u64 {
        let serial = self.insert(pid, h, koid, done);
        if let Some(c) = self.all.get_mut(&serial) {
            c.held = held;
        }
        serial
    }

    /// The children with `pid` (a pid of the shell's and one of a `fork` child may be the same number).
    fn with(&self, pid: c_int) -> impl Iterator<Item = u64> + '_ {
        self.by_pid
            .range((pid, 0)..=(pid, u64::MAX))
            .map(|&(_, s)| s)
    }

    /// The child a signal to `pid` is for: one that still runs, if there is one.
    fn of(&self, pid: c_int) -> Option<u64> {
        self.with(pid)
            .find(|s| self.all.get(s).is_some_and(|c| c.h != 0))
            .or_else(|| self.with(pid).next())
    }

    fn hold(&mut self, serial: u64) {
        self.held.insert(serial);
        HELD.store(self.held.len(), Ordering::Release);
    }

    fn release(&mut self, serial: u64) {
        self.held.remove(&serial);
        HELD.store(self.held.len(), Ordering::Release);
    }

    fn remove(&mut self, serial: u64) -> Option<Child> {
        let c = self.all.remove(&serial)?;
        self.by_pid.remove(&(c.pid, serial));
        if c.koid != 0 {
            self.by_koid.remove(&c.koid);
        }
        self.done.remove(&serial);
        self.release(serial);
        if c.held != 0 {
            sys::handle_close(c.held);
        }
        Some(c)
    }

    /// Child `serial` is over: kept for `waitpid`, unless `SIGCHLD` is ignored.
    fn over(&mut self, serial: u64) {
        let from = self.all.get(&serial).map_or_else(Default::default, |c| {
            let status = wait_status(c.done.unwrap_or(0));
            let (code, status) = if status & 0x7f == 0 {
                (CLD_EXITED, status >> 8)
            } else {
                (CLD_KILLED, status & 0x7f)
            };
            child_sender(c, code, status as u8)
        });
        if crate::sig::child_ended(from) {
            self.done.insert(serial);
        } else if let Some(c) = self.remove(serial) {
            forget_pid(c.pid);
        }
    }
}

/// Guards the table of children. One per process; taken where a child is started, heard of, signalled or waited for. A signal check
/// does not take it. Order: after `reactor`'s `STATE`, before `sig`'s `VFORK_SAVED` and `TABLE`.
static CHILDREN: Mutex<Children> = Mutex::new(Children::new());
/// The next child's number: never given twice, read with no lock.
static NEXT_SERIAL: AtomicU64 = AtomicU64::new(1);
/// How many are in `Children::held`: written under the lock, read without it.
static HELD: AtomicUsize = AtomicUsize::new(0);
/// The number the next child will have.
pub fn next_child() -> u64 {
    NEXT_SERIAL.load(Ordering::SeqCst)
}

/// Call `f` with the number and process handle of every child from number `from` on that has not ended. Under the table's lock,
/// so that no handle goes while it is bound.
pub fn running_children(from: u64, mut f: impl FnMut(u64, u64)) {
    for (&serial, c) in CHILDREN.lock().all.range(from..) {
        if c.h != 0 {
            f(serial, c.h);
        }
    }
}

pub fn has_children() -> bool {
    !CHILDREN.lock().all.is_empty()
}

/// A packet of a port about child `serial` (`waitcore::KIND_CHILD_*`; a stop a set's own port heard of has
/// `waitcore::STOP_HEARD` in the number): true if anything was recorded.
pub fn child_event(kind: u64, serial: u64) -> bool {
    let by_set = serial & waitcore::STOP_HEARD != 0;
    let serial = serial & !waitcore::STOP_HEARD;
    let mut g = CHILDREN.lock();
    let Some(c) = g.all.get_mut(&serial) else {
        return false;
    };
    if c.h == 0 {
        return false;
    }
    if kind == waitcore::KIND_CHILD_END {
        // (its handle goes now, and the bindings made through it with it: all that is kept of it is its status)
        c.done = Some(sys::process_exit_code(c.h).a1 as i64 as i32);
        sys::handle_close(c.h);
        c.h = 0;
        c.stops = Stops::default();
        g.release(serial);
        g.over(serial);
        return true;
    }
    let word = sys::object_signals(c.h).a1 as u32;
    let up = word & signals::STOPPED != 0;
    // a stopped child whose RESUMED signal is up and STOPPED is not has gone on (NR13), which is what this packet is, so nobody asks the stopped children
    // whether they went on. (A child that was killed while stopped shows TERMINATED only: that is no going on.)
    if !up && word & signals::RESUMED != 0 && c.stops.heard_resume() {
        let from = child_sender(c, CLD_CONTINUED, SIGCONT);
        g.hold(serial);
        crate::sig::child_stopped_or_continued(from);
        return true;
    }
    let recorded = if by_set {
        c.stops.heard_by_set(up)
    } else {
        c.stops.heard_by_process(up)
    };
    if recorded {
        let from = if c.stops.stopped() {
            child_sender(c, CLD_STOPPED, crate::sig::SIGSTOP as u8)
        } else {
            child_sender(c, CLD_CONTINUED, SIGCONT)
        };
        g.hold(serial);
        crate::sig::child_stopped_or_continued(from);
    }
    recorded
}

const CLD_EXITED: i8 = 1;
const CLD_KILLED: i8 = 2;
const CLD_STOPPED: i8 = 5;
const CLD_CONTINUED: i8 = 6;
const SIGCONT: u8 = 18;

/// What `SIGCHLD` says of child `c`.
fn child_sender(c: &Child, code: i8, status: u8) -> crate::sig::Sender {
    crate::sig::Sender {
        pid: c.pid as u32,
        code,
        status,
    }
}

/// Take a child this process has just started, by its process handle `h` and pid `pid` (0: one is made up), and bind it to the
/// signal port: its pid and number. Where there is no room for that the child is ended, its handle closed, and the start fails.
fn adopt(pid: c_int, h: u64) -> Result<(c_int, u64), c_int> {
    adopt_child(pid, h).inspect_err(|_| {
        sys::process_kill(h, -1);
        sys::handle_close(h);
        if pid != 0 {
            forget_pid(pid);
        }
    })
}

/// A `fork` parent holds its child like a program it started: `waitpid`, `kill` and SIGCHLD see it by its process handle `h` and
/// pid `pid`. On an error the handle is still the caller's.
pub fn adopt_child(pid: c_int, h: u64) -> Result<(c_int, u64), c_int> {
    let (pid, held) = if pid != 0 { (pid, 0) } else { pseudo_pid() };
    // (in the table before it is bound: what the port then says of it finds it)
    // (the koid is asked before the lock is taken: a system call is not made under it for this)
    let koid = sys::koids(h).a1 as u64;
    let serial = CHILDREN.lock().insert_holding(pid, h, koid, None, held);
    if !crate::reactor::watch_child(h, serial) {
        CHILDREN.lock().remove(serial);
        return Err(11); // EAGAIN
    }
    // (a thread asleep in a `poll` or an `epoll_wait` binds the new child too)
    crate::reactor::ring();
    Ok((pid, serial))
}

/// A `fork` that failed after its child was taken.
pub fn forget_child(serial: u64) {
    CHILDREN.lock().remove(serial);
}

/// A child has been waited for (or will not be): the process server lets go of its entry.
fn forget_pid(pid: c_int) {
    let pidd = crate::pids::conn();
    if pidd != 0 {
        rt::pid::reap(pidd, pid as u32);
    }
}

/// Whether signal `sig` ends child `pid`, which the shell cannot reach: the process server says what the child catches and ignores. It
/// keeps a signal that is caught or blocked (delivered to the process when there is a way to, SGN7). Without the server: it does.
fn ends_child(pid: c_int, sig: c_int) -> bool {
    let pidd = crate::pids::conn();
    let default = !matches!(sig, 17..=23 | 28);
    match (pidd != 0).then(|| rt::pid::signal(pidd, pid as u32, sig as u32)) {
        Some(Ok(d)) => d == proto::pid::disposition::DEFAULT && default,
        _ => default,
    }
}

/// The number of a child that never ran, and what holds it (0: nothing): a reservation of the process server's, so that no other
/// process has it while the child is known.
fn pseudo_pid() -> (c_int, u64) {
    let pidd = crate::pids::conn();
    if pidd != 0 {
        // (a server that cannot give one now: a number made up here, as without a server)
        if let Ok(mut r) = rt::pid::reserve(pidd, 0) {
            return (r.pid as c_int, r.take_token());
        }
    }
    (NEXT_PSEUDO.fetch_add(1, Ordering::Relaxed) as c_int, 0)
}

/// A child that was over before it began (a `vfork` child that ended without starting a program): its pid.
fn ended_child(code: i32) -> c_int {
    let (pid, held) = pseudo_pid();
    {
        let mut g = CHILDREN.lock();
        let serial = g.insert_holding(pid, 0, 0, Some(code), held);
        g.over(serial);
    }
    crate::reactor::changed();
    pid
}

/// In a `fork` child: it has no children (the handles it copied of its parent's are closed here, in its own table), no `vfork` is running, and its
/// requests to the shell go on the channel it shares with its parent, each call getting its own reply.
pub fn fork_child() {
    HELD.store(0, Ordering::Release);
    let old = core::mem::replace(&mut *CHILDREN.lock(), Children::new());
    for c in old.all.values() {
        for h in [c.h, c.held] {
            if h != 0 {
                sys::handle_close(h);
            }
        }
    }
    VFORK_ACTIVE.store(0, Ordering::Relaxed);
    // (a `fork` from inside a `vfork` child: the new process is no one's `vfork` child)
    if VFORK_TURN.available() == 0 {
        VFORK_TURN.post();
    }
    FORWARD_TO.store(0, Ordering::Relaxed);
}

/// Stop the calling process (the default action of SIGSTOP and its kin): the shell that holds its handle suspends it, and the reply to
/// this request comes only after something resumes it. Without a spawn grant or a process server nothing can stop it, and nothing happens.
pub fn stop_self() {
    let me = crate::sig::own_pid();
    if me != 0 {
        let _ = signal_via_shell(me as c_int, 19);
    }
}

/// Is the calling thread a `vfork` child?
pub fn in_vfork_child() -> bool {
    VFORK_ACTIVE.load(Ordering::Relaxed) == crate::thread::owner_id()
}

/// The wait status of a child: exited with `code`, or killed. Killed is the shell's Ctrl-C (-130: SIGINT), a kill (-1:
/// SIGKILL), a default signal action (`-2000 - signal`, `sig.rs`) or a fault the kernel ended the program for (`-1000 -
/// kind`: SIGILL, SIGBUS or SIGSEGV).
fn wait_status(code: i32) -> c_int {
    match code {
        -130 => 2,
        -1 => 9,
        c if c < crate::sig::SIGNALED_BASE && c > crate::sig::SIGNALED_BASE - 65 => {
            crate::sig::SIGNALED_BASE - c
        }
        c if (-1100..=-1000).contains(&c) => cfmt::sigtab::fault_signal((-1000 - c) as u64),
        c => (c & 0xff) << 8,
    }
}

/// A stand-in for a standard stream the child is not given as a socket (an input at its end, an output nobody reads): one end of a new pair, the other closed.
fn stand_in(input: bool) -> Option<u64> {
    let s = sys::socket_create();
    if s.status != 0 {
        return None;
    }
    let (a, b) = (s.a1 as u64, s.a2 as u64);
    // the end the child holds; ours is closed, so the child sees the end of input or a closed output
    let (keep, drop_) = if input { (a, b) } else { (b, a) };
    sys::handle_close(drop_);
    Some(keep)
}

/// The handle a child's standard stream `slot` is given in the startup message, for a program that reads the roles and not the bundle (a Rust program): a
/// duplicate of the socket if descriptor `slot` is one (a terminal, a pipe's end, a `socketpair`'s), with the marker `tty` for the environment if it is
/// the terminal; else a stand-in. (A C program reads descriptor `slot` from the bundle, which wins; the handle is then closed.)
fn role_handle(passing: &Passing, slot: usize) -> Option<(u64, Option<&'static str>)> {
    let found = passing
        .entries
        .binary_search_by_key(&slot, |(n, _)| *n)
        .ok()
        .map(|i| &passing.entries[i].1);
    if let Some(Entry::Stream(s)) = found {
        let d = sys::handle_duplicate(s.h, crate::fd::rights_for_child(s.h, s.kind));
        if d.status != 0 {
            return None;
        }
        return Some((d.a1 as u64, s.tty.then_some("tty")));
    }
    stand_in(slot == 0).map(|h| (h, None))
}

fn status_errno(st: i32) -> c_int {
    match st {
        s if s == ps::NOT_FOUND => 2,
        s if s == ps::QUOTA => 11,
        s if s == ps::BAD_REQUEST => 22,
        s if s == ps::ARG_TOO_BIG => 7,  // E2BIG
        s if s == ps::ABI_MISMATCH => 8, // ENOEXEC: built for another ABI than this kernel's, or no ABI note (AC1b)
        -5 | -15 => 12,                  // ENOMEM: NO_MEMORY and QUOTA from the kernel (OD188)
        _ => 5,
    }
}

/// How a call to the shell failed.
pub struct ShellError {
    /// The `errno`.
    pub errno: c_int,
    /// Whether the request had left (its handles are then gone). NOT_DELIVERED (a call interrupted before the shell read it, CALL3) is **not sent**: the
    /// request was taken back with its handles, and a caller may send it again.
    pub sent: bool,
    /// The call the shell had begun to read when the wait was interrupted (INTERRUPTED, CALL3), or whose reply could not be copied: [`shell_resume`] waits
    /// for its reply again, and sends nothing. The C library's `block_on` resumes a call that a signal interrupted itself (SGN2).
    #[allow(dead_code)] // (SIG4's restart reads it)
    pub kept: Option<u64>,
}

/// A call's result as this module's callers want it.
fn shell_result(
    r: Result<(usize, usize), rt::rpc::CallError>,
    buf: &[u8; 16],
    got: &[u64; 1],
) -> Result<(Vec<u8>, Option<u64>), ShellError> {
    use rt::abi::status::Status;
    match r {
        Ok((n, nh)) => Ok((buf[..n.min(16)].to_vec(), (nh == 1).then_some(got[0]))),
        Err(e) => {
            let status = e.status();
            let kept = match e {
                rt::rpc::CallError::Interrupted(id) | rt::rpc::CallError::Kept(_, id) => Some(id),
                rt::rpc::CallError::Status(_) | rt::rpc::CallError::TimedOut { .. } => None,
            };
            // (no memory for the request is ENOMEM, as `posix_spawn` says on Linux; only what has no errno of its own is EIO)
            let errno = if status == Status::TimedOut.code() {
                110
            } else if status == Status::Interrupted.code() || status == Status::NotDelivered.code()
            {
                4 // EINTR
            } else {
                status_errno(status)
            };
            Err(ShellError {
                errno,
                sent: !e.not_sent(),
                kept,
            })
        }
    }
}

/// One request to the shell and the reply to it: a `channel_call`, made **once** (OD421): the kernel gives the reply to this call by the reply id it
/// issued, so after a `fork` the parent and the child, which both hold this channel, each get their own, and nothing is sent again. **There is no deadline**
/// (NR13): the shell is a local service, and the call ends with its reply or with the channel's PEER_CLOSED (a shell that ended): a program that waits a long
/// time for a command that runs long is waiting, not failing. The reply's bytes (at most 16) and its handle; on an error, see [`ShellError`].
pub fn shell_call(ch: u64, req: &[u8], hs: &[u64]) -> Result<(Vec<u8>, Option<u64>), ShellError> {
    let mut buf = [0u8; 16];
    let mut got = [0u64; 1];
    let r = rt::rpc::call(ch, req, hs, &mut buf, &mut got, u64::MAX);
    shell_result(r, &buf, &got)
}

/// Wait again for the reply of the call `id` that a [`ShellError`] kept (`channel_call_resume`): it sends nothing.
#[allow(dead_code)] // (the C library's `block_on` resumes a kept call itself, SGN2)
pub fn shell_resume(ch: u64, id: u64) -> Result<(Vec<u8>, Option<u64>), ShellError> {
    let mut buf = [0u8; 16];
    let mut got = [0u64; 1];
    let r = rt::rpc::resume(ch, id, &mut buf, &mut got, u64::MAX);
    shell_result(r, &buf, &got)
}

/// A VMO that holds `strings` (read and transfer only), charged to this program's own job: the strings of a request too long to send inline. An `errno`
/// (`ENOMEM`: the job's quota refused it).
fn strings_vmo(strings: &[u8]) -> Result<u64, c_int> {
    let v = sys::vmo_create_bytes(strings.len() as u64, 0, 0);
    if v.status != 0 {
        return Err(12);
    }
    let vmo = v.a1 as u64;
    let w = sys::vmo_write_all(vmo, 0, strings);
    let d = (w == 0).then(|| {
        sys::handle_duplicate(vmo, Rights::READ.0 | Rights::TRANSFER.0 | Rights::INSPECT.0)
    });
    sys::handle_close(vmo);
    match d {
        Some(d) if d.status == 0 => Ok(d.a1 as u64),
        _ => Err(12),
    }
}

/// Ask the shell to start `argv` with `env` and the three standard streams from `fds`; the process handle, or an `errno`.
/// Is `v` the environment string that carries the descriptor limits (the library's own, not the program's)?
pub fn is_limits(v: &[u8]) -> bool {
    v.strip_prefix(crate::fd::LIMITS_ENV.as_bytes())
        .is_some_and(|rest| rest.first() == Some(&b'='))
}

/// Start `prog` with what `passing` gives it: the three standard streams in the startup message (for a program that reads those) and every descriptor
/// that crosses in a bundle (for the C library, which reads it before `main`). The process handle and the pid, or an `errno`. `passing` is spent.
fn start(
    prog: &[u8],
    argv: &[Vec<u8>],
    env: &[Vec<u8>],
    mut passing: Passing,
) -> Result<(u64, c_int), c_int> {
    let ch = SPAWN_CH.load(Ordering::Relaxed);
    if ch == 0 {
        return Err(38);
    }
    let a: Vec<&[u8]> = argv.iter().map(|v| v.as_slice()).collect();
    // Linux's rule (LLIM3, OD408), before any handle is duplicated: E2BIG for a string of MAX_ARG_STRLEN (131,072, with its NUL) bytes or more, and for
    // arguments over ARG_MAX (2 MiB): the program's path, every argument and environment string with its NUL, and 8 bytes of pointer for each of those
    // but the path. The library's own entry (the descriptor limits) counts; the shell adds its few after this check and holds the sum to the same limit.
    let limits = crate::fd::limits_env();
    let counted = argv
        .iter()
        .chain(env.iter().filter(|v| !is_limits(v)))
        .chain(limits.iter())
        .map(|v| v.as_slice());
    // (PATH_MAX is 4096 with the NUL: a longer path is ENAMETOOLONG, as `execve` answers on Linux, before E2BIG)
    if prog.len() >= 4096 {
        return Err(36);
    }
    if prog.len() >= proto::startup::ARG_STRLEN_MAX
        || counted
            .clone()
            .any(|s| s.len() >= proto::startup::ARG_STRLEN_MAX)
        || proto::startup::arg_size(prog.len(), counted) > proto::startup::ARG_MAX
    {
        return Err(7);
    }
    let txid = NEXT_TX.fetch_add(1, Ordering::Relaxed);
    // the standard streams: the environment says which are the terminal (the shell passes it on), whatever the caller's own environment said about its own
    let mut env2: Vec<Vec<u8>> = env
        .iter()
        .filter(|v| {
            !(v.starts_with(b"STDIN=")
                || v.starts_with(b"STDOUT=")
                || v.starts_with(b"STDERR=")
                || is_limits(v))
        })
        .cloned()
        .collect();
    env2.extend(crate::fd::limits_env());
    let mut hs: Vec<u64> = Vec::new();
    let close_made = |hs: &[u64]| {
        for &h in hs {
            sys::handle_close(h);
        }
    };
    for i in 0..3 {
        match role_handle(&passing, i) {
            Some((h, marker)) => {
                if let Some(m) = marker {
                    env2.push(
                        [b"STDIN=" as &[u8], b"STDOUT=", b"STDERR="][i]
                            .iter()
                            .chain(m.as_bytes())
                            .copied()
                            .collect(),
                    );
                }
                hs.push(h);
            }
            None => {
                close_made(&hs);
                return Err(24);
            }
        }
    }
    // every descriptor that crosses, in one channel the shell and the launcher pass on unread (DSC2)
    let bundle = match crate::bundle::send(&mut passing) {
        Ok(b) => b,
        Err(e) => {
            close_made(&hs);
            return Err(e);
        }
    };
    hs.push(bundle);
    // (SGN6: the program's PID and its connection to the process server, which the shell's launcher binds before the program starts. It
    // inherits the signal sets the server has of this process)
    let pidd = crate::pids::conn();
    let mut reserved = 0;
    if pidd != 0 {
        crate::pids::publish();
        match rt::pid::reserve(pidd, 0) {
            Ok(mut r) => {
                reserved = r.pid;
                hs.push(r.take_conn());
                hs.push(r.take_token());
            }
            Err(e) => {
                close_made(&hs);
                return Err(mapcore::fork::mem_errno(rt::pid::kernel_status(e)));
            }
        }
    }
    // (a program that does not start leaves no entry: one never bound goes when its token closes, one bound and ended is reaped here)
    let gone = move || {
        if reserved != 0 {
            rt::pid::reap(pidd, reserved);
        }
    };
    let e: Vec<&[u8]> = env2.iter().map(|v| v.as_slice()).collect();
    let req = match proto::spawn::encode_registered(txid, prog, &a, &e, true, pidd != 0) {
        Ok(r) => r,
        Err(_) => {
            // E2BIG: the duplicated handles were not sent
            close_made(&hs);
            return Err(7);
        }
    };
    // Strings over the inline limit go in a VMO charged to this program's own job, the request's last handle: the shell reads it and closes its handle, and the
    // memory is freed with the last one.
    let req = match req {
        proto::spawn::Encoded::Inline(b) => b,
        proto::spawn::Encoded::Split { head, strings } => match strings_vmo(&strings) {
            Ok(v) => {
                hs.push(v);
                head
            }
            Err(e) => {
                close_made(&hs);
                return Err(e);
            }
        },
    };
    match shell_call(ch, &req, &hs) {
        Ok((reply, h)) => match proto::spawn::decode_reply(&reply) {
            Some((_, 0, pid)) if h.is_some() => {
                // (the start went: a file with no stream of its own is written at its end by both sides from now on)
                for f in &passing.appends {
                    f.set_append();
                }
                Ok((
                    h.unwrap_or(0),
                    if reserved != 0 { reserved } else { pid } as c_int,
                ))
            }
            Some((_, st, _)) => {
                if let Some(x) = h {
                    sys::handle_close(x);
                }
                gone();
                Err(status_errno(st))
            }
            _ => {
                if let Some(x) = h {
                    sys::handle_close(x);
                }
                gone();
                Err(5)
            }
        },
        Err(e) => {
            if !e.sent {
                // E2BIG-like refusals before anything left: the duplicated handles were not sent
                close_made(&hs);
            }
            gone();
            Err(e.errno)
        }
    }
}

/// Ask the shell to deliver `sig` to the program with pid `pid` in this chain (itself, what it started, what started it); an
/// `errno` (`ESRCH` for no such program).
fn signal_via_shell(pid: c_int, sig: c_int) -> Result<(), c_int> {
    let ch = SPAWN_CH.load(Ordering::Relaxed);
    if ch == 0 {
        return Err(3);
    }
    let txid = NEXT_TX.fetch_add(1, Ordering::Relaxed);
    let Ok(req) = proto::spawn::encode_signal(txid, pid as u32, sig as u32) else {
        return Err(12);
    };
    match shell_call(ch, &req, &[]) {
        Ok((reply, h)) => {
            if let Some(x) = h {
                sys::handle_close(x);
            }
            match proto::spawn::decode_reply(&reply) {
                Some((_, 0, _)) => Ok(()),
                Some((_, st, _)) => Err(if st == ps::NOT_FOUND { 3 } else { 22 }),
                _ => Err(5),
            }
        }
        Err(e) => Err(if e.sent { e.errno } else { 3 }),
    }
}

/// While this process is an `exec`'d program's wait (`exec_with`): the pid its signals are passed on to.
pub static FORWARD_TO: AtomicU32 = AtomicU32::new(0);

/// `kill`: a signal to this process runs through `raise`; one to a program in the chain goes through the shell, and SIGKILL
/// to a child this process holds ends it at once.
pub fn kill_pid(pid: c_int, sig: c_int) -> c_int {
    kill_sel(pid, sig, 0)
}

/// [`kill_pid`], and with a `koid` the child that process names, found by it under one take of the lock (a pidfd: another child with the same number, or a pid
/// that is gone, is not it; a child that has been reaped is `ESRCH`).
fn kill_sel(pid: c_int, sig: c_int, koid: u64) -> c_int {
    if !(0..=64).contains(&sig) {
        errno::set(22);
        return -1;
    }
    if pid <= 0 {
        errno::set(3); // process groups are not emulated
        return -1;
    }
    // (`getpid`, not the server's PID alone: a process with no process server reads as 1, and `kill(getpid(), sig)` is still itself)
    if koid == 0 && pid == crate::sig::getpid() {
        return crate::sig::kill_self(sig);
    }
    let find = |g: &Children| {
        if koid != 0 {
            g.by_koid.get(&koid).copied()
        } else {
            g.of(pid)
        }
    };
    // (the handle of a child is used under the lock: it is closed, under it, as soon as the child's end is heard of)
    let held = {
        let g = CHILDREN.lock();
        let serial = find(&g);
        if koid != 0 && serial.is_none() {
            drop(g);
            errno::set(3);
            return -1;
        }
        match serial.and_then(|serial| g.all.get(&serial)) {
            // a child that is over and not yet waited for: a signal to it does nothing
            Some(c) if c.h == 0 => return 0,
            Some(c) => {
                if sig == 9 {
                    sys::process_kill(c.h, -1);
                    return 0;
                }
                // a child this process holds a handle to is stopped or continued directly (the handle carries SUSPEND)
                if sig == 19 || sig == 18 {
                    let r = if sig == 19 {
                        sys::process_suspend(c.h)
                    } else {
                        sys::process_resume(c.h)
                    };
                    if r.status == 0 {
                        // (the going on is told by the child's RESUMED signal, which is on the port already: whoever waits for it is woken by it)
                        drop(g);
                        if sig == 18 {
                            let _ = signal_via_shell(pid, 18); // (a handler of SIGCONT runs where the child waits)
                        }
                        return 0;
                    }
                }
                true
            }
            None => false,
        }
    };
    // a child this process holds exists until it is waited for, whatever the shell says (it has no grant of its own below the
    // depth limit, so the shell may not know it as a program of the chain)
    if sig == 0 && held {
        return 0;
    }
    match signal_via_shell(pid, sig) {
        Ok(()) => 0,
        Err(3) if held => {
            // the shell has no channel to it: a signal whose action for it is to end it ends it
            if ends_child(pid, sig) {
                let g = CHILDREN.lock();
                if let Some(c) = find(&g).and_then(|serial| g.all.get(&serial)) {
                    if c.h != 0 {
                        sys::process_kill(c.h, -1);
                    }
                }
            }
            0
        }
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

/// Ask the shell about the terminal (it answers a program of the foreground job): the answer (`proto::spawn::TERM_*`), or an `errno`
/// (`ENOTTY` when the program is not the foreground job or is not on a terminal).
pub fn term_via_shell(what: u16, value: u32) -> Result<u32, c_int> {
    let ch = SPAWN_CH.load(Ordering::Relaxed);
    if ch == 0 {
        return Err(25);
    }
    let txid = NEXT_TX.fetch_add(1, Ordering::Relaxed);
    let Ok(req) = proto::spawn::encode_term(txid, what, value) else {
        return Err(12);
    };
    match shell_call(ch, &req, &[]) {
        Ok((reply, h)) => {
            if let Some(x) = h {
                sys::handle_close(x);
            }
            match proto::spawn::decode_reply(&reply) {
                Some((_, 0, v)) => Ok(v),
                Some((_, _, _)) => Err(25),
                _ => Err(5),
            }
        }
        Err(e) => Err(if e.sent { e.errno } else { 25 }),
    }
}

/// `argv[0]` as the shell knows commands: a bare name, or `/bin/name`.
fn command_name(file: &[u8]) -> Option<&[u8]> {
    let n = file.strip_prefix(b"/bin/").unwrap_or(file);
    (!n.is_empty() && !n.contains(&b'/')).then_some(n)
}

/// What to ask the shell to start for `exec*(file, args)` or `posix_spawn(file, args)`: the program's name in the image, and its
/// `argv`. A bare name or `/bin/name` is a program of the image; **`sh` is the compat shell** (BusyBox `hush`, `ish` being the system
/// shell, which programs do not talk to: T139), so `execl("/bin/sh", "sh", "-c", cmd)` and `system` work the way programs expect;
/// a path to a file that starts with `#!` is that interpreter run on the file (`#!/bin/sh`, `#!/bin/busybox sh`).
unsafe fn plan(
    file: &[u8],
    args: Vec<Vec<u8>>,
    depth: u32,
) -> Result<(Vec<u8>, Vec<Vec<u8>>), c_int> {
    if let Some(name) = command_name(file) {
        if name == b"sh" {
            let mut v: Vec<Vec<u8>> = alloc::vec![b"busybox".to_vec(), b"hush".to_vec()];
            v.extend(args.into_iter().skip(1));
            return Ok((b"busybox".to_vec(), v));
        }
        return Ok((name.to_vec(), args));
    }
    if depth >= 4 {
        return Err(40); // ELOOP: interpreters naming scripts
    }
    // a script: its first line names the interpreter
    let mut path = file.to_vec();
    path.push(0);
    let fd = crate::fd::open(path.as_ptr() as *const c_char, 0, 0);
    if fd < 0 {
        return Err(2);
    }
    let mut head = [0u8; 256];
    let n = crate::fd::read(fd, head.as_mut_ptr() as *mut c_void, head.len());
    crate::fd::close(fd);
    let n = n.max(0) as usize;
    if n < 3 || &head[..2] != b"#!" {
        return Err(8); // ENOEXEC
    }
    let line = head[2..n].split(|&b| b == b'\n').next().unwrap_or(&[]);
    let mut words = line
        .split(|&b| b == b' ' || b == b'\t')
        .filter(|w| !w.is_empty());
    let Some(interp) = words.next() else {
        return Err(8);
    };
    let mut argv: Vec<Vec<u8>> = alloc::vec![interp.to_vec()];
    if let Some(opt) = words.next() {
        argv.push(opt.to_vec()); // (one optional argument, as on Linux: the rest of the line is not split)
    }
    argv.push(file.to_vec());
    argv.extend(args.into_iter().skip(1));
    plan(interp, argv, depth + 1)
}

// SAFETY (callers): `p` is a NULL-terminated array of NUL-terminated strings.
unsafe fn string_array(p: *const *const c_char) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    if p.is_null() {
        return v;
    }
    let mut i = 0;
    while !(*p.add(i)).is_null() {
        v.push(CStr::from_ptr(*p.add(i)).to_bytes().to_vec());
        i += 1;
    }
    v
}

unsafe fn current_env() -> Vec<Vec<u8>> {
    string_array(crate::stdlib::ENVIRON as *const *const c_char)
}

// ---- vfork ----

/// Where `vfork` was called (the `setjmp` layout, the whole of a `jmp_buf`: `setjmp` and `longjmp` use its last words), and which thread is a `vfork` child now (its owner id; 0 for none).
#[no_mangle]
pub static mut VFORK_BUF: JmpBuf = [0; JMP_BUF_WORDS];
#[no_mangle]
pub static VFORK_ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// One `vfork` child at a time in a process: where it comes back to and what its end restores are single. Held from `vfork` until
/// the child has started a program or ended; another thread's `vfork` meanwhile waits for that.
static VFORK_TURN: Semaphore = Semaphore::new(1);

core::arch::global_asm!(
    r#"
    .section .text.vfork,"ax",@progbits
    .globl vfork
vfork:
    addi sp, sp, -16
    sd ra, 8(sp)
    call vfork_prepare
    ld ra, 8(sp)
    addi sp, sp, 16
    la a0, VFORK_BUF
    tail setjmp
"#
);

/// Called by `vfork` before it records where to come back to: a child is about to run, and what it does to the signal
/// dispositions and the mask is its own, not its parent's.
#[no_mangle]
extern "C" fn vfork_prepare() {
    let _entry = crate::sig::enter();
    // (undefined in POSIX; waiting for the turn this thread holds would hang it for good)
    assert!(!in_vfork_child(), "vfork called in a vfork child");
    assert!(
        VFORK_TURN.wait_until(u64::MAX),
        "the wait for the vfork turn failed"
    );
    crate::sig::vfork_save();
    crate::fd::vfork_enter();
    VFORK_ACTIVE.store(crate::thread::owner_id(), Ordering::Relaxed);
}

extern "C" {
    fn longjmp(buf: *mut u64, val: c_int) -> !;
}

/// The `vfork` child is done (it started the program with that pid, or ended with that code): back to the caller of `vfork`,
/// with the child's pid.
fn vfork_return(end: Result<c_int, i32>) -> ! {
    VFORK_ACTIVE.store(0, Ordering::Relaxed);
    crate::sig::vfork_restore();
    // (another thread may have told the server of the child's dispositions meanwhile)
    crate::pids::publish();
    crate::fd::vfork_leave();
    // (after the parent's signal state is back: a child that is over is a SIGCHLD of the parent's)
    let pid = end.unwrap_or_else(ended_child);
    // SAFETY: `VFORK_BUF` was filled by this thread's `vfork`, and no other writes it while this one holds the turn.
    let mut back = unsafe { core::ptr::addr_of!(VFORK_BUF).read() };
    VFORK_TURN.post();
    // SAFETY: the frame `back` describes is still live (the child may not return from it), and nothing runs between the copy
    // on this thread's stack and `longjmp`'s reading of it.
    unsafe { longjmp(back.as_mut_ptr(), pid) }
}

/// `_exit` in a `vfork` child: the child ended with `code`; the caller of `vfork` resumes.
pub fn vfork_child_exit(code: c_int) {
    if in_vfork_child() {
        vfork_return(Err(code));
    }
}

// ---- exec ----

/// Ask for the program. Everything that allocates ends here, before any `longjmp` out of `exec_with`.
unsafe fn exec_start(
    file: *const c_char,
    argv: *const *const c_char,
    envp: Option<*const *const c_char>,
) -> Result<(u64, c_int), c_int> {
    if file.is_null() || argv.is_null() {
        return Err(14);
    }
    let (name, args) = plan(CStr::from_ptr(file).to_bytes(), string_array(argv), 0)?;
    let env = match envp {
        Some(e) => string_array(e),
        None => current_env(),
    };
    // the program is named by the file; `argv[0]` is what the program sees (an applet name, usually). Every descriptor not marked close-on-exec crosses (a
    // standard stream marked close-on-exec is not passed: the program sees it closed), and so does the working directory.
    let mut passing = Spawned::of_table()?.passing()?;
    // (`alarm` runs on in the program; a `vfork` child has none of its own)
    let alarm = if in_vfork_child() {
        None
    } else {
        crate::ptimer::alarm_take()
    };
    passing.alarm = alarm;
    let started = start(&name, &args, &env, passing);
    if let (Err(_), Some((deadline, period))) = (&started, alarm) {
        crate::ptimer::alarm_inherit(deadline, period);
    }
    started
}

unsafe fn exec_with(
    file: *const c_char,
    argv: *const *const c_char,
    envp: Option<*const *const c_char>,
) -> c_int {
    match exec_start(file, argv, envp) {
        Err(e) => {
            errno::set(e);
            -1
        }
        Ok((h, pid)) => {
            if in_vfork_child() {
                match adopt(pid, h) {
                    Ok((pid, _)) => vfork_return(Ok(pid)),
                    Err(e) => {
                        errno::set(e);
                        return -1;
                    }
                }
            }
            // not a `vfork` child: this process becomes the program (it runs, and this one ends with its status); what is
            // sent to this process meanwhile is the program's, so it is passed on. The program has started, so what this process
            // held is let go of: the program has its own (a pipe's reader must see the end when the program closes it). Not before:
            // a start that failed changes nothing, and not in a `vfork` child, which is its parent.
            FORWARD_TO.store(pid as u32, Ordering::Relaxed);
            // (this process's timers are over: `alarm`'s time is the program's now)
            crate::ptimer::release_for_exec();
            crate::fd::release_for_exec();
            loop {
                match crate::sig::wait_any(&[(h, signals::TERMINATED)], u64::MAX, true) {
                    crate::sig::Wait::Ready(_) => break,
                    // (the program is this process now: without room to hear signals meanwhile, its end is all that is waited for)
                    crate::sig::Wait::NoRoom => {
                        while sys::object_wait(h, signals::TERMINATED, u64::MAX).status
                            == rt::abi::status::Status::Interrupted.code()
                        {
                            crate::sig::deliver();
                        }
                        break;
                    }
                    _ => {}
                }
            }
            let code = sys::process_exit_code(h).a1 as i64 as i32;
            sys::handle_close(h);
            crate::compat::_exit(code)
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn execve(
    file: *const c_char,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    exec_with(file, argv, Some(envp))
}

#[no_mangle]
pub unsafe extern "C" fn execv(file: *const c_char, argv: *const *const c_char) -> c_int {
    let _entry = crate::sig::enter();
    exec_with(file, argv, None)
}

#[no_mangle]
pub unsafe extern "C" fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int {
    let _entry = crate::sig::enter();
    exec_with(file, argv, None)
}

#[no_mangle]
pub unsafe extern "C" fn execvpe(
    file: *const c_char,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    exec_with(file, argv, Some(envp))
}

// ---- posix_spawn ----

/// One file action, kept until the spawn.
enum Action {
    Dup2(c_int, c_int),
    Close(c_int),
    Open(c_int, Vec<u8>, c_int),
    Chdir(Vec<u8>),
}

/// `posix_spawn_file_actions_t` is `{ void *actions }`: a boxed list of actions.
#[repr(C)]
pub struct FileActions {
    list: *mut Vec<Action>,
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_init(fa: *mut FileActions) -> c_int {
    let _entry = crate::sig::enter();
    (*fa).list = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(Vec::new()));
    0
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_destroy(fa: *mut FileActions) -> c_int {
    let _entry = crate::sig::enter();
    if !(*fa).list.is_null() {
        drop(alloc::boxed::Box::from_raw((*fa).list));
        (*fa).list = core::ptr::null_mut();
    }
    0
}

unsafe fn add_action(fa: *mut FileActions, a: Action) -> c_int {
    if (*fa).list.is_null() {
        return 22;
    }
    let l = &mut *(*fa).list;
    if l.try_reserve(1).is_err() {
        return 12;
    }
    l.push(a);
    0
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_adddup2(
    fa: *mut FileActions,
    fd: c_int,
    to: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    if fd < 0 || to < 0 {
        return 9;
    }
    add_action(fa, Action::Dup2(fd, to))
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_addclose(
    fa: *mut FileActions,
    fd: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    if fd < 0 {
        return 9;
    }
    add_action(fa, Action::Close(fd))
}

/// `addopen`: at the spawn, `path` is opened with `flags` and is descriptor `fd` of the program (what `open` would do, in the order the actions were added).
/// `mode` is not used: the file systems here give files one mode.
#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_addopen(
    fa: *mut FileActions,
    fd: c_int,
    path: *const c_char,
    flags: c_int,
    _mode: u32,
) -> c_int {
    let _entry = crate::sig::enter();
    if fd < 0 {
        return 9;
    }
    if path.is_null() {
        return 22;
    }
    let p = CStr::from_ptr(path).to_bytes();
    let mut v = Vec::new();
    if v.try_reserve_exact(p.len()).is_err() {
        return 12;
    }
    v.extend_from_slice(p);
    add_action(fa, Action::Open(fd, v, flags))
}

/// `addchdir_np` (glibc 2.29, musl 1.2.5): the program's working directory is `path`.
#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_addchdir_np(
    fa: *mut FileActions,
    path: *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    if path.is_null() {
        return 22;
    }
    let p = CStr::from_ptr(path).to_bytes();
    let mut v = Vec::new();
    if v.try_reserve_exact(p.len()).is_err() {
        return 12;
    }
    v.extend_from_slice(p);
    add_action(fa, Action::Chdir(v))
}

/// The descriptors a program is started with when its starter asked for `actions` (none: the starter's own, as `exec` has them): the table is a copy and
/// each action is done to the copy in order, so an action that fails fails the start with nothing begun and nothing of the caller's changed. There is no
/// `POSIX_SPAWN_CLOEXEC_DEFAULT` (a glibc 2.34 extension): a descriptor is passed unless it is close-on-exec, and the attribute is not looked at.
fn passing_for(actions: Option<&[Action]>) -> Result<Passing, c_int> {
    let mut sp = Spawned::of_table()?;
    for a in actions.unwrap_or(&[]) {
        match a {
            Action::Dup2(f, t) => sp.dup2(*f, *t)?,
            Action::Close(f) => sp.close(*f)?,
            Action::Open(f, p, fl) => sp.open(*f, p, *fl)?,
            Action::Chdir(p) => sp.chdir(p)?,
        }
    }
    sp.passing()
}

unsafe fn spawn_impl(
    pid: *mut c_int,
    file: *const c_char,
    fa: *const FileActions,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let (name, args) = match plan(CStr::from_ptr(file).to_bytes(), string_array(argv), 0) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let actions = if !fa.is_null() && !(*fa).list.is_null() {
        Some((*(*fa).list).as_slice())
    } else {
        None
    };
    let passing = match passing_for(actions) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match start(&name, &args, &string_array(envp), passing) {
        Ok((h, spid)) => match adopt(spid, h) {
            Ok((p, _)) => {
                if !pid.is_null() {
                    *pid = p;
                }
                0
            }
            Err(e) => e,
        },
        Err(e) => e,
    }
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn(
    pid: *mut c_int,
    file: *const c_char,
    fa: *const FileActions,
    _attr: *const c_void,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    spawn_impl(pid, file, fa, argv, envp)
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawnp(
    pid: *mut c_int,
    file: *const c_char,
    fa: *const FileActions,
    _attr: *const c_void,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    spawn_impl(pid, file, fa, argv, envp)
}

// ---- waiting and killing ----

/// `WNOHANG`, `WUNTRACED` and `WCONTINUED`.
const WNOHANG: c_int = 1;
const WUNTRACED: c_int = 2;
const WCONTINUED: c_int = 8;

/// What a look at the children found for `waitpid`.
enum Look {
    /// A child to report: its pid and wait status.
    Found(c_int, c_int),
    None,
    /// Nothing yet.
    Wait,
}

/// Which children a wait is for (DSC5): any, the ones with a pid, or the one a `pidfd` names by the koid of its process (found by `Children::by_koid`).
#[derive(Clone, Copy)]
enum Sel {
    Any,
    Pid(c_int),
    Koid(u64),
}

impl Sel {
    /// `waitpid`'s argument: a pid above 0, or any.
    fn of_pid(pid: c_int) -> Sel {
        if pid > 0 {
            Sel::Pid(pid)
        } else {
            Sel::Any
        }
    }
}

/// What a wait asks for: `waitpid` is `exited` and takes what it reports; `waitid` says which of the three it wants (`WEXITED`) and whether it takes (`WNOWAIT`).
#[derive(Clone, Copy)]
struct Ask {
    sel: Sel,
    options: c_int,
    exited: bool,
    nowait: bool,
}

/// Look for a child that `ask` has something to say about, and take it (`waitpid(pid, _, options)` is `Sel::of_pid(pid)`, `exited`, not `nowait`; a pid 0 or less is any). Constant
/// work whatever the number of children: the ended and the stopped ones are kept aside.
fn look_for(ask: Ask) -> Look {
    let Ask {
        sel,
        options,
        exited,
        nowait,
    } = ask;
    let mut g = CHILDREN.lock();
    let target = match sel {
        Sel::Koid(k) => match g.by_koid.get(&k) {
            Some(&s) => Some(s),
            None => return Look::None,
        },
        _ => None,
    };
    let over = match sel {
        Sel::Pid(pid) => {
            if g.with(pid).next().is_none() {
                return Look::None;
            }
            if exited {
                g.with(pid).find(|s| g.done.contains(s))
            } else {
                None
            }
        }
        Sel::Koid(_) => target.filter(|s| exited && g.done.contains(s)),
        Sel::Any => {
            if exited {
                g.done.iter().next().copied()
            } else {
                None
            }
        }
    };
    if let Some(serial) = over {
        if nowait {
            // (`WNOWAIT`: it is reported and stays, to be waited for again)
            if let Some(c) = g.all.get(&serial) {
                return Look::Found(c.pid, wait_status(c.done.unwrap_or(0)));
            }
        } else if let Some(c) = g.remove(serial) {
            drop(g);
            forget_pid(c.pid);
            return Look::Found(c.pid, wait_status(c.done.unwrap_or(0)));
        }
    }
    if g.all.is_empty() {
        return Look::None;
    }
    // a stop is reported once to `WUNTRACED`, and the continue after it once to `WCONTINUED`
    let mut report = None;
    let Children { all, held, .. } = &mut *g;
    // (a pidfd's child alone: no walk of the others)
    let only = target.filter(|t| held.contains(t));
    for &serial in held
        .iter()
        .filter(|s| target.is_none() || Some(**s) == only)
    {
        let Some(c) = all.get_mut(&serial) else {
            continue;
        };
        match sel {
            Sel::Pid(pid) if c.pid != pid => continue,
            Sel::Koid(_) if Some(serial) != target => continue,
            _ => {}
        }
        // (without `WUNTRACED` a stop is left to be told; the going on after one that was told is taken either way)
        if c.stops.stopped() && options & WUNTRACED == 0 {
            continue;
        }
        let said = if nowait {
            c.stops.peek(options & WCONTINUED != 0)
        } else {
            c.stops.report(options & WCONTINUED != 0)
        };
        match said {
            Some(Report::Stopped) => {
                report = Some((c.pid, (19 << 8) | 0x7f)); // stopped by SIGSTOP
                break;
            }
            Some(Report::Continued) => {
                report = Some((c.pid, 0xffff));
                break;
            }
            None => {}
        }
    }
    match report {
        Some((pid, status)) => Look::Found(pid, status),
        None => Look::Wait,
    }
}

/// Wait as `ask` says: the child found (its pid and wait status), `Ok(None)` for `WNOHANG` with nothing to report, or the errno (`ECHILD`: nothing to wait for; `EINTR`).
fn wait_for(ask: Ask) -> Result<Option<(c_int, c_int)>, c_int> {
    let again = |ask: Ask| match look_for(ask) {
        Look::Found(p, st) => Some(Ok(Some((p, st)))),
        Look::None => Some(Err(10)), // ECHILD
        Look::Wait => None,
    };
    loop {
        // (read before the children are looked at: what is recorded after this ends the wait below)
        let seen = crate::reactor::changes();
        crate::reactor::check();
        if let Some(r) = again(ask) {
            return r;
        }
        if ask.options & WNOHANG != 0 {
            return Ok(None);
        }
        // (a continue someone else makes raises the child's RESUMED signal, which the port tells of: the wait has no deadline, NR13)
        if let crate::sig::Wait::Interrupted = crate::sig::wait_change(seen, u64::MAX, true) {
            // (the signal may be the news of this child's end: it is then reported, as the call's answer comes first)
            if let Look::Found(p, st) = look_for(ask) {
                return Ok(Some((p, st)));
            }
            return Err(4); // EINTR
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    let give = |found: c_int, st: c_int| {
        if !status.is_null() {
            *status = st;
        }
        // (a pending signal is delivered as the call returns, as on Linux: the `SIGCHLD` of a child reported here does not
        // wait to interrupt a later call)
        crate::sig::deliver();
        found
    };
    match wait_for(Ask {
        sel: Sel::of_pid(pid),
        options,
        exited: true,
        nowait: false,
    }) {
        Ok(Some((p, st))) => give(p, st),
        Ok(None) => 0,
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

const P_ALL: c_int = 0;
const P_PID: c_int = 1;
const P_PGID: c_int = 2;
const P_PIDFD: c_int = 3;
const WEXITED: c_int = 4;
const WNOWAIT: c_int = 0x0100_0000;
const SIGCHLD: i32 = 17;

/// `waitid` (DSC5): P_ALL, P_PID and P_PIDFD, with `WEXITED`, `WSTOPPED`, `WCONTINUED`, `WNOHANG` and `WNOWAIT`. P_PGID is `EINVAL`: there are no process groups to wait for (SGN7).
/// A report is a `siginfo_t` (`si_signo` SIGCHLD, `si_code` CLD_*, `si_pid`, `si_uid`, `si_status`); with nothing to report under `WNOHANG` it is all zeros and the call returns 0.
#[no_mangle]
pub unsafe extern "C" fn waitid(idtype: c_int, id: u32, info: *mut u8, options: c_int) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    const KNOWN: c_int = WNOHANG | WEXITED | WUNTRACED | WCONTINUED | WNOWAIT;
    if options & !KNOWN != 0 || options & (WEXITED | WUNTRACED | WCONTINUED) == 0 {
        errno::set(22);
        return -1;
    }
    let mut options = options;
    let mut nonblocking = false;
    let sel = match idtype {
        P_ALL => Sel::Any,
        P_PID if (id as c_int) <= 0 => {
            errno::set(22);
            return -1;
        }
        P_PIDFD if (id as c_int) < 0 => {
            errno::set(22);
            return -1;
        }
        P_PID => Sel::Pid(id as c_int),
        P_PGID => {
            errno::set(22); // (no process groups until SGN7)
            return -1;
        }
        P_PIDFD => match crate::fdkinds::pidfd_of(id as c_int) {
            Ok(p) => {
                if p.nonblock {
                    // (`PIDFD_NONBLOCK`: the wait does not block, and with nothing to report is `EAGAIN` unless the caller asked for `WNOHANG` itself)
                    nonblocking = options & WNOHANG == 0;
                    options |= WNOHANG;
                }
                if p.koid != 0 {
                    Sel::Koid(p.koid)
                } else {
                    Sel::Pid(p.pid)
                }
            }
            Err(e) => {
                errno::set(e);
                return -1;
            }
        },
        _ => {
            errno::set(22);
            return -1;
        }
    };
    if !info.is_null() {
        // SAFETY: the caller's `siginfo_t`, 128 bytes (the contract of `waitid`).
        core::ptr::write_bytes(info, 0, SIGINFO_BYTES);
    }
    match wait_for(Ask {
        sel,
        options,
        exited: options & WEXITED != 0,
        nowait: options & WNOWAIT != 0,
    }) {
        Ok(Some((pid, st))) => {
            if !info.is_null() {
                let (code, status) = if st == 0xffff {
                    (CLD_CONTINUED, SIGCONT as c_int)
                } else if st & 0xff == 0x7f {
                    (CLD_STOPPED, (st >> 8) & 0xff)
                } else if st & 0x7f == 0 {
                    (CLD_EXITED, (st >> 8) & 0xff)
                } else {
                    (CLD_KILLED, st & 0x7f)
                };
                // SAFETY: the caller's `siginfo_t` (128 bytes): `si_signo`, `si_errno`, `si_code`, then `si_pid`, `si_uid` and `si_status` where the union of the SIGCHLD fields starts.
                (info as *mut i32).write(SIGCHLD);
                (info.add(8) as *mut i32).write(i32::from(code));
                (info.add(16) as *mut i32).write(pid);
                (info.add(20) as *mut u32).write(crate::compat::getuid());
                (info.add(24) as *mut i32).write(status);
            }
            crate::sig::deliver();
            0
        }
        Ok(None) if nonblocking => {
            errno::set(11); // EAGAIN
            -1
        }
        Ok(None) => 0,
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

/// `sizeof(siginfo_t)`.
const SIGINFO_BYTES: usize = 128;

// ---- pidfd (DSC5) ----

/// What a `pidfd` is made of: the process handle (a duplicate, 0 if the child was over and its handle gone when it was made), the pid and the koid.
pub struct PidRef {
    pub handle: u64,
    pub pid: c_int,
    pub koid: u64,
}

/// `pidfd_open(pid)`: the child of this process with that pid. `ESRCH` for any other: until the process server can give a handle to a process that is not a child (SGN7), there is none to hold.
pub fn pid_open(pid: c_int) -> Result<PidRef, c_int> {
    if pid <= 0 {
        return Err(22);
    }
    let g = CHILDREN.lock();
    let Some(c) = g.of(pid).and_then(|s| g.all.get(&s)) else {
        return Err(3); // ESRCH
    };
    if c.h == 0 {
        // (over, and its handle was let go when its end was heard of: the pidfd is ready, and holds nothing)
        return Ok(PidRef {
            handle: 0,
            pid: c.pid,
            koid: c.koid,
        });
    }
    let d = sys::handle_duplicate(c.h, Rights::SAME.0);
    if d.status != 0 {
        return Err(
            if d.status == rt::abi::status::Status::AccessDenied.code() {
                1
            } else {
                12
            },
        );
    }
    Ok(PidRef {
        handle: d.a1 as u64,
        pid: c.pid,
        koid: c.koid,
    })
}

/// `pidfd_send_signal`: a signal to the process a pidfd names. A child of this process is signalled as `kill` does it (the one the pidfd's koid names, whatever pid another child may have); one
/// that is not (a pidfd a parent passed on) is killed by its handle for SIGKILL and asked of the shell for the others; one that is over, and not a child waiting for its parent, is `ESRCH`.
pub fn pid_signal(p: &PidRef, sig: c_int) -> c_int {
    // (a pidfd that came over a socket has no pid, SKT8: the sender's number is not believed. A child of this process is found by its koid, which is the kernel's answer for the handle)
    let child_pid = if p.koid != 0 {
        let g = CHILDREN.lock();
        g.by_koid
            .get(&p.koid)
            .and_then(|serial| g.all.get(serial))
            .map(|c| c.pid)
    } else {
        None
    };
    if let Some(pid) = child_pid {
        return kill_sel(pid, sig, p.koid);
    }
    let over = p.handle == 0 || sys::object_signals(p.handle).a1 as u32 & signals::TERMINATED != 0;
    if over {
        errno::set(3);
        return -1;
    }
    if !(0..=64).contains(&sig) {
        errno::set(22);
        return -1;
    }
    if sig == 0 {
        return 0;
    }
    if sig == 9 {
        sys::process_kill(p.handle, -1);
        return 0;
    }
    // (a process that is not this one's child: stopped and continued through the handle, as a child is; the rest through the shell, which may not know it, and then
    // a signal that would end it ends it, as for a child)
    if sig == 19 || sig == 18 {
        let r = if sig == 19 {
            sys::process_suspend(p.handle)
        } else {
            sys::process_resume(p.handle)
        };
        if r.status == 0 {
            if sig == 18 {
                let _ = signal_via_shell(p.pid, 18);
            }
            return 0;
        }
    }
    if p.pid <= 0 {
        // (a pidfd that came over a socket, of a process that is not this one's child: it has no pid to route a signal by, so the rest are refused)
        errno::set(1);
        return -1;
    }
    match signal_via_shell(p.pid, sig) {
        Ok(()) => 0,
        Err(3) => {
            if !matches!(sig, 17..=23 | 28) {
                sys::process_kill(p.handle, -1);
            }
            0
        }
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

/// `struct rusage` is 144 bytes (two `timeval`s and 14 `long`s); nothing is accounted, so it is all zero.
const RUSAGE_BYTES: usize = 144;

#[no_mangle]
pub unsafe extern "C" fn wait4(
    pid: c_int,
    status: *mut c_int,
    options: c_int,
    ru: *mut c_void,
) -> c_int {
    let _entry = crate::sig::enter();
    let r = waitpid(pid, status, options);
    if r > 0 && !ru.is_null() {
        core::ptr::write_bytes(ru as *mut u8, 0, RUSAGE_BYTES);
    }
    r
}

#[no_mangle]
pub unsafe extern "C" fn wait3(status: *mut c_int, options: c_int, ru: *mut c_void) -> c_int {
    let _entry = crate::sig::enter();
    wait4(-1, status, options, ru)
}

#[no_mangle]
pub unsafe extern "C" fn wait(status: *mut c_int) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    waitpid(-1, status, 0)
}

#[no_mangle]
pub extern "C" fn kill(pid: c_int, sig: c_int) -> c_int {
    let _entry = crate::sig::enter();
    kill_pid(pid, sig)
}

// ---- system and popen: the command goes to the compat shell (BusyBox `hush`, work item T139) ----

/// Start `busybox hush -c cmd` with the descriptors `actions` makes of the caller's (as `posix_spawn` with those file actions would).
unsafe fn start_shell(cmd: *const c_char, actions: &[Action]) -> Result<(u64, c_int), c_int> {
    let line = CStr::from_ptr(cmd).to_bytes().to_vec();
    let argv: Vec<Vec<u8>> =
        alloc::vec![b"busybox".to_vec(), b"hush".to_vec(), b"-c".to_vec(), line];
    let passing = passing_for(Some(actions))?;
    start(b"busybox", &argv, &current_env(), passing)
}

/// `system`: run the command with `hush` and wait; a null command asks whether there is a shell (there is, if this program may
/// start programs).
#[no_mangle]
pub unsafe extern "C" fn system(cmd: *const c_char) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if cmd.is_null() {
        return c_int::from(SPAWN_CH.load(Ordering::Relaxed) != 0);
    }
    match start_shell(cmd, &[]) {
        Ok((h, pid)) => {
            let pid = match adopt(pid, h) {
                Ok((pid, _)) => pid,
                Err(e) => {
                    errno::set(e);
                    return -1;
                }
            };
            let mut status = 0;
            if waitpid(pid, &mut status, 0) < 0 {
                return -1;
            }
            status
        }
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn popen(cmd: *const c_char, mode: *const c_char) -> *mut c_void {
    let _entry = crate::sig::enter();
    let read = match CStr::from_ptr(mode).to_bytes().first() {
        Some(b'r') => true,
        Some(b'w') => false,
        _ => {
            errno::set(22);
            return core::ptr::null_mut();
        }
    };
    let mut fds = [0 as c_int; 2];
    if crate::fd::pipe(fds.as_mut_ptr()) != 0 {
        return core::ptr::null_mut();
    }
    // reading: the shell writes into the pipe (its stdout); writing: it reads from it (its stdin)
    let (mine, theirs) = if read {
        (fds[0], fds[1])
    } else {
        (fds[1], fds[0])
    };
    // (this end is ours alone: a program started later does not get it)
    crate::fd::fcntl(mine, 2, 1);
    // the shell's own end is the pipe's other end on its standard output (reading) or input (writing); the number it was made at is closed for it
    let target = if read { 1 } else { 0 };
    let mut actions = alloc::vec![Action::Dup2(theirs, target)];
    if theirs != target {
        actions.push(Action::Close(theirs));
    }
    let started = start_shell(cmd, &actions);
    crate::fd::close(theirs);
    match started {
        Ok((h, pid)) => {
            let pid = match adopt(pid, h) {
                Ok((pid, _)) => pid,
                Err(e) => {
                    crate::fd::close(mine);
                    errno::set(e);
                    return core::ptr::null_mut();
                }
            };
            let f = crate::file::fdopen(mine, mode);
            if f.is_null() {
                crate::fd::close(mine);
                return core::ptr::null_mut();
            }
            // the shell's pid rides in the stream, as musl's `pipe_pid`: no list, no count
            (*f).popen_pid = pid;
            f as *mut c_void
        }
        Err(e) => {
            crate::fd::close(mine);
            errno::set(e);
            core::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn pclose(f: *mut c_void) -> c_int {
    let _entry = crate::sig::enter();
    let pid = (*(f as *mut crate::file::File)).popen_pid;
    if pid == 0 {
        errno::set(22);
        return -1;
    }
    crate::file::fclose(f as *mut crate::file::File);
    let mut status = 0;
    if waitpid(pid, &mut status, 0) < 0 {
        return -1;
    }
    status
}
