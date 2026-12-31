//! `fork` (S11-FORK, PXM0): a child that is a copy-on-write snapshot of the calling process, built from the kernel's pieces and nothing else.
//!
//! **What the parent does** (`os_fork_parent`, with the registers it was called with saved by the `fork` stub):
//! 1. refuses (`ENOSYS`) a process with a second thread (SCHED-SMP-SPEC 5.9: a snapshot cannot say what another thread was in the middle of), runs
//!    the `pthread_atfork` prepare handlers (last registered first);
//! 2. makes everything that allocates *before* the child's memory is copied: the child process (`process_create`, in the parent's own job, so the
//!    parent's limits bound it: COW2), the list of regions (`process_map_info`), the file lock owners held still (`fd::fork_prepare`), and, for every
//!    anonymous private VMO the library made (the pieces table of
//!    `mapcore`, OD220), a SNAPSHOT child of it that will be the child's own (so the child's table holds handles to the child's own VMOs);
//! 3. `process_clone_handles`: the child's handles are the parent's, at the same values (OD235 (5));
//! 4. every region of the parent but the system library's is made the child's at the same address: a piece of the C library's table by its kind
//!    (anonymous private: the child's own VMO, mapped with `process_map`; shared, anonymous or of a file: `SHARE`; a
//!    hole: `SHARE`), any other region (the image, the heap's chunks and large runs, the stacks) with `process_clone_region`: `SNAPSHOT` when it can be written
//!    and `SHARE` when it cannot (a read-only region is the same memory for both for good, and costs nobody a copy);
//!    a mapping of a LARGE VMO (large pages, T318) has no snapshot: a shared one (`MAP_SHARED`) is cloned `SHARE` as any, a private one fails the
//!    `fork` with `ENOMEM` (the kernel's NOT_SUPPORTED for a SNAPSHOT of it; nothing is left behind, the child is torn down as for any refusal);
//!    no allocation and no free happens between the first of these and the last: the allocator's state and the memory it manages must be copied
//!    at one moment;
//!    (SGN6: before that the child is **registered with the process server**: `RESERVE(FORK)` gives its PID and its own connection, and `BIND` names the
//!    process before the handles are cloned, so that the one-use token is never the child's);
//! 5. starts the child's only thread with `process_start` and NO_BOOTSTRAP (OD238: the child's handle 1 is its parent's bootstrap channel, shared,
//!    not a new one) at `os_fork_child_entry`, which restores the saved registers; the parent gets the child's pid (`pidd`'s; where there is no
//!    process server, its process koid, OD232),
//!    keeps the process handle in the table `waitpid` and `kill` use (`spawn.rs`), runs the parent handlers and returns.
//!
//! **What the child does** (`os_fork_child_main`): the kernel mapped the system library at a base of its own (`a2` of its first thread), so the first
//! act is `library::init` (until then it can make no call); then the state that names its parent is made its own (the process handle the heap and the
//! library cached, the signal channel, the pid, the children it copied, the numbers of its requests on connections it shares with its parent),
//! the pieces table is pointed at the child's own VMOs, the child handlers run, and the registers of the call are restored with 0 as the result.
//!
//! **What is shared and what is not.** Handles are the same objects (a pipe or a connection to a file server is one for both; file requests are
//! `channel_call`s that pick their own replies, `rt::fs`, `spawn.rs`), open files share their offsets (a file's stream is the same object in both, `fd.rs`), `MAP_SHARED` mappings are the same
//! pages. Everything else is copied at the moment of the call: memory, the signal handlers and mask (pending signals and alarms are not), the
//! environment, the buffers of standard I/O. **Sockets** (`socket()`) are inherited like any descriptor (SKT3): a connection, a listener and a datagram endpoint are handles of the stack's own objects, the same for both processes, and the stack's record of them (addresses, error, options) is the same too. The flags (`O_NONBLOCK`, `shutdown(SHUT_RD)`) are the description's event, shared. What a process remembers of a socket (the time-outs, a positive `SO_LINGER` time) is copied: each side's own after the `fork`. The connection to the network stack is shared (the kernel gives each call its own reply); **A `fork` from a signal handler** that interrupted a call holding one of a socket's locks (`ctl`, `shared`, `rx`, `tx`) gives the child that lock held: if the child uses that socket inside the handler it waits for ever, as the parent would (a `fork` is refused with a second thread, so no other thread can hold one); pipes and standard streams are handles and work. A child that outlives its parent is ended with it where
//! there is no process server (the parent's process handle is the one whose closing ends a created process); with one, which holds a handle on a
//! bound child and so keeps it, a `fork` that fails kills the child it made (SV2), and the server ends one its parent never started.

use crate::errno;
use crate::sync::Mutex;
use alloc::vec::Vec;
use core::arch::global_asm;
use core::ffi::c_int;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use rt::abi::{child_flags, clone_mode, start_features, vmo_flags};
use rt::sys;

/// The registers `fork` saves: `ra`, `sp` (as the caller had it), `tp`, `gp`, `s0` to `s11`, `fs0` to `fs11`.
const CTX_WORDS: usize = 28;

// The `fork` stub saves the callee-saved registers and calls `os_fork_parent` with their address; the child's thread starts at
// `os_fork_child_entry` with that address in `a0` and the system library's base in `a2`, on a scratch stack, and leaves it as the caller of `fork`
// would see the return: the registers back, `0` in `a0`.
global_asm!(
    r#"
    .section .text.os_fork,"ax",@progbits
    .globl fork
    .type fork,@function
fork:
    addi sp, sp, -240
    sd ra, 0(sp)
    addi t0, sp, 240
    sd t0, 8(sp)
    sd tp, 16(sp)
    sd gp, 24(sp)
    sd s0, 32(sp)
    sd s1, 40(sp)
    sd s2, 48(sp)
    sd s3, 56(sp)
    sd s4, 64(sp)
    sd s5, 72(sp)
    sd s6, 80(sp)
    sd s7, 88(sp)
    sd s8, 96(sp)
    sd s9, 104(sp)
    sd s10, 112(sp)
    sd s11, 120(sp)
    fsd fs0, 128(sp)
    fsd fs1, 136(sp)
    fsd fs2, 144(sp)
    fsd fs3, 152(sp)
    fsd fs4, 160(sp)
    fsd fs5, 168(sp)
    fsd fs6, 176(sp)
    fsd fs7, 184(sp)
    fsd fs8, 192(sp)
    fsd fs9, 200(sp)
    fsd fs10, 208(sp)
    fsd fs11, 216(sp)
    mv a0, sp
    call os_fork_parent
    ld ra, 0(sp)
    addi sp, sp, 240
    ret
    .size fork, .-fork

    .globl os_fork_child_entry
    .type os_fork_child_entry,@function
os_fork_child_entry:
    ld tp, 16(a0)
    call os_fork_child_main
    ld ra, 0(a0)
    ld sp, 8(a0)
    ld gp, 24(a0)
    ld s0, 32(a0)
    ld s1, 40(a0)
    ld s2, 48(a0)
    ld s3, 56(a0)
    ld s4, 64(a0)
    ld s5, 72(a0)
    ld s6, 80(a0)
    ld s7, 88(a0)
    ld s8, 96(a0)
    ld s9, 104(a0)
    ld s10, 112(a0)
    ld s11, 120(a0)
    fld fs0, 128(a0)
    fld fs1, 136(a0)
    fld fs2, 144(a0)
    fld fs3, 152(a0)
    fld fs4, 160(a0)
    fld fs5, 168(a0)
    fld fs6, 176(a0)
    fld fs7, 184(a0)
    fld fs8, 192(a0)
    fld fs9, 200(a0)
    fld fs10, 208(a0)
    fld fs11, 216(a0)
    li a0, 0
    ret
    .size os_fork_child_entry, .-os_fork_child_entry
"#
);

extern "C" {
    fn os_fork_child_entry();
}

/// What the child reads of the plan: its pid and its parent's, and the table of the VMOs that are its own now (`(parent's handle, child's handle)`
/// pairs). Written before the memory is copied; the child's copy of the statics holds them.
static CHILD_PID: AtomicU32 = AtomicU32::new(0);
static PARENT_PID: AtomicU32 = AtomicU32::new(0);
/// The child's connection to the process server (0: none): cloned with the other handles.
static CHILD_CONN: AtomicU64 = AtomicU64::new(0);
static REMAP_PTR: AtomicUsize = AtomicUsize::new(0);
static REMAP_LEN: AtomicUsize = AtomicUsize::new(0);
/// A `fork` is being made (a handler that forks again would deadlock on the plan: refused with `EAGAIN`).
static IN_FORK: AtomicBool = AtomicBool::new(false);

/// The library depth of `fork`'s caller, for the child.
static FORK_DEPTH: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

type Handler = Option<unsafe extern "C" fn()>;

/// The forking thread's scheduling, for the child (`sched::before_fork`).
static SCHED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The registered `pthread_atfork` handlers: prepare, parent, child.
static ATFORK: Mutex<Vec<(Handler, Handler, Handler)>> = Mutex::new(Vec::new());

/// `pthread_atfork`: handlers run around `fork`. A prepare handler runs before it in the parent (the last registered first); the parent and child
/// handlers run after, each in the process they are for (the first registered first).
#[no_mangle]
pub unsafe extern "C" fn pthread_atfork(
    prepare: Handler,
    parent: Handler,
    child: Handler,
) -> c_int {
    let _entry = crate::sig::enter();
    let mut t = ATFORK.lock();
    if t.try_reserve(1).is_err() {
        return 12;
    }
    t.push((prepare, parent, child));
    0
}

fn handlers() -> Vec<(Handler, Handler, Handler)> {
    ATFORK.lock().clone()
}

unsafe fn run(hs: impl Iterator<Item = Handler>) {
    for h in hs.flatten() {
        crate::sig::callback(|| h());
    }
}

use mapcore::fork::mem_errno;

/// A region of the parent as `process_map_info` describes it.
#[derive(Clone, Copy)]
struct Region {
    base: u64,
    len: u64,
    perms: u64,
    ceiling: u64,
    off: u64,
}

fn regions(me: u64, out: &mut Vec<Region>) -> Result<(), c_int> {
    let (lib_lo, lib_hi) = {
        let (base, text_end) = rt::library::text();
        let data = rt::library::data_addr();
        // (a frame of a handler around this `fork` may say an address here: `forkframes.rs`)
        crate::forkframes::note_library(base, text_end.max(data + 4096));
        (base as u64, (text_end.max(data + 4096)) as u64)
    };
    let mut at = 0u64;
    loop {
        // (the layout only: six words, so the kernel counts no committed pages, T208)
        let mut rec = [0u64; 8];
        let r = sys::process_map_info_raw(me, at, rec.as_mut_ptr() as usize, 48);
        if r.status != 0 {
            return Err(mem_errno(r.status));
        }
        if rec[1] == 0 {
            return Ok(());
        }
        let in_lib = rec[0] >= lib_lo && rec[0] < lib_hi;
        if !in_lib {
            if out.try_reserve(1).is_err() {
                return Err(12);
            }
            out.push(Region {
                base: rec[0],
                len: rec[1],
                perms: rec[2],
                ceiling: rec[3],
                off: rec[5],
            });
        }
        if r.a1 == 0 {
            return Ok(());
        }
        at = r.a1 as u64;
    }
}

/// The child's own VMO for the parent's `vmo`: a SNAPSHOT child of it when any of its pieces holds pages (a guard range, every piece of which has
/// none, gets a new RESERVE VMO of the same size instead: nothing is copied, nothing is charged).
fn child_vmo(vmo: u64, any_committed: bool) -> Result<u64, c_int> {
    let size = sys::vmo_size(vmo);
    if size.status != 0 {
        return Err(12);
    }
    let r = if any_committed {
        sys::vmo_create_child(vmo, 0, size.a1 as u64, 0, child_flags::SNAPSHOT)
    } else {
        sys::vmo_create_bytes(size.a1 as u64, 0, vmo_flags::RESERVE)
    };
    if r.status != 0 {
        return Err(mem_errno(r.status));
    }
    Ok(r.a1 as u64)
}

#[repr(C)]
struct Ctx([u64; CTX_WORDS]);

/// The pid the child gets where there is no process server: its process koid (OD232), the id `object_get_info`'s HANDLE_BASIC of the process handle gives.
fn pid_of(h: u64) -> Option<u32> {
    let r = sys::koids(h);
    (r.status == 0 && r.a1 != 0).then_some(r.a1 as u32)
}

#[no_mangle]
unsafe extern "C" fn os_fork_parent(ctx: *mut Ctx) -> c_int {
    // (before the entry: the child returns to `fork`'s caller without unwinding this frame, and takes this depth)
    let outer = crate::sig::depth();
    let _entry = crate::sig::enter();
    if !crate::thread::single_threaded() {
        errno::set(38); // ENOSYS: not in a process with a second thread
        return -1;
    }
    if IN_FORK.swap(true, Ordering::SeqCst) {
        errno::set(11);
        return -1;
    }
    let hs = handlers();
    run(hs.iter().rev().map(|h| h.0));
    // (a thread that has just ended may still have its stack in the list of regions: each is waited for until the kernel has ended it, so the list
    // is the one that will be there when the regions are cloned)
    crate::thread::wait_exited();
    FORK_DEPTH.store(outer, Ordering::SeqCst);
    // (POSIX: the child is scheduled as this thread is)
    SCHED.store(crate::sched::before_fork(), Ordering::SeqCst);
    // (the timers' notifier holds no lock over the copy; a thread it made before this is a second thread after all)
    let mut quiet = Some(crate::ptimer::quiet_notifier());
    let r = if crate::thread::single_threaded() {
        // (one the notifier made and that has ended since the wait above)
        crate::thread::wait_exited();
        fork_inner(ctx, &mut quiet)
    } else {
        errno::set(38);
        -1
    };
    drop(quiet);
    // (the plan is done with: a signal delivered in a handler below may fork, or jump out of this `fork` for good)
    IN_FORK.store(false, Ordering::SeqCst);
    run(hs.iter().map(|h| h.1));
    r
}

unsafe fn fork_inner(
    ctx: *mut Ctx,
    notifier: &mut Option<crate::sync::MutexGuard<'static, ()>>,
) -> c_int {
    let Some(me) = crate::compat::my_process() else {
        errno::set(12);
        return -1;
    };
    // (SGN6: the child's PID and connection; what it starts with of the signal sets is what the server has been told)
    let pidd = crate::pids::conn();
    let mut reserved = None;
    if pidd != 0 {
        crate::pids::publish();
        match rt::pid::reserve(pidd, proto::pid::reserve::FORK) {
            Ok(r) => reserved = Some(r),
            Err(e) => {
                errno::set(mem_errno(rt::pid::kernel_status(e)));
                return -1;
            }
        }
    }
    let created = sys::process_create();
    if created.status != 0 {
        // (QUOTA, the job's process limit, is EAGAIN; no memory is ENOMEM)
        errno::set(mem_errno(created.status));
        return -1;
    }
    let child = created.a1 as u64;
    let koid = sys::koids(child).a1 as u64;
    // (a handle of this call's own to make the child by: the table's is closed when the signal thread hears that the child has ended, which
    // a signal may bring about from the moment it has its PID)
    let own = sys::handle_duplicate(child, rt::abi::rights::Rights::SAME.0);
    let own = if own.status == 0 { own.a1 as u64 } else { 0 };
    // the child is in the table before it runs (what the server then says of it finds it), and before the memory it is a copy of is taken
    let number = reserved.as_ref().map(|r| r.pid).or_else(|| pid_of(child));
    let watched = number
        .ok_or(22)
        .map(|pid| crate::spawn::adopt_child(pid as c_int, child));
    let mut made: Vec<(u64, u64)> = Vec::new();
    // (bound before the handles are cloned: the token is used up and is not the child's)
    let bound = match reserved.as_mut() {
        Some(r) => rt::pid::bind(pidd, r.take_token(), child, None)
            .map(|_| ())
            .map_err(|e| mem_errno(rt::pid::kernel_status(e))),
        None => Ok(()),
    };
    CHILD_CONN.store(reserved.as_ref().map_or(0, |r| r.conn), Ordering::SeqCst);
    if own != 0 && bound.is_ok() {
        crate::sigthread::end_an_unstarted_child(own, 16);
    }
    // (this call's, not `build`'s: closing it lets a child that has no signal thread end by itself, so it is closed only once nothing of
    // such a child is left to be told of)
    let mut report = None;
    let built = match watched.and_then(|w| bound.map(|()| w)) {
        Ok(_) if own == 0 => Err(12),
        Ok((pid, _)) => build(me, own, pid as u32, ctx, &mut made, notifier, &mut report),
        Err(e) => Err(e),
    };
    // (the child's connection is the child's: ours is closed when the reservation is dropped, below)
    CHILD_CONN.store(0, Ordering::SeqCst);
    match built {
        Ok(pid) => {
            drop(report);
            // (the child holds its own handles to what it was given; ours are closed)
            for &(_, new) in &made {
                sys::handle_close(new);
            }
            let p = REMAP_PTR.swap(0, Ordering::SeqCst);
            REMAP_LEN.store(0, Ordering::SeqCst);
            if p != 0 {
                // SAFETY: the pointer and length are those `build` made of one boxed slice; they are swapped out here, so it is freed once.
                drop(alloc::boxed::Box::from_raw(
                    core::ptr::slice_from_raw_parts_mut(p as *mut (u64, u64), made.len()),
                ));
            }
            sys::handle_close(own);
            pid as c_int
        }
        Err(e) => {
            crate::sigthread::hold_for_a_refused_child(child);
            if own != 0 {
                sys::handle_close(own);
            }
            // Nothing of the child is left (SV2): a bound one is held by the process server, so closing our handle would not end it,
            // and it holds every handle of ours. It is killed while the handle is still ours.
            let h = watched.map_or(child, |(_, serial)| crate::spawn::take_back_child(serial));
            // (told before the kill, so that the server lets the entry go as it sees the end, with no `SIGCHLD` for a child that never
            // was; told of one that is over already too)
            if let Some(r) = &reserved {
                crate::spawn::forget_pid(r.pid as c_int, koid);
            }
            if h != 0 {
                sys::process_kill(h, -1);
                sys::handle_close(h);
            }
            drop(report);
            for &(_, new) in &made {
                sys::handle_close(new);
            }
            let p = REMAP_PTR.swap(0, Ordering::SeqCst);
            if p != 0 {
                // SAFETY: the pointer and length are those `build` made of one boxed slice; they are swapped out here, so it is freed once.
                drop(alloc::boxed::Box::from_raw(
                    core::ptr::slice_from_raw_parts_mut(
                        p as *mut (u64, u64),
                        REMAP_LEN.swap(0, Ordering::SeqCst),
                    ),
                ));
            }
            errno::set(e);
            -1
        }
    }
}

/// What the child of a `fork` that needs a signal thread says of it (T417): signals raised on a channel, and the port on which the parent hears
/// them, the child's end or its stop. Made before the child's handles are cloned and its memory copied, so that the child has the channel's
/// ends and the port; each closes the other's end, so that each hears if the other is gone.
struct Report {
    /// The parent's end, and the child's.
    ours: u64,
    theirs: u64,
    port: u64,
    /// A handle of its own to the child's process: the table of children closes the other when it hears of the child's end, and a binding
    /// ends with the handle it was made through. (A handle to the target itself is not cloned into it.)
    child: u64,
}

/// The child's copies of the three handles: how it answers.
static REPORT_OURS: AtomicU64 = AtomicU64::new(0);
static REPORT_THEIRS: AtomicU64 = AtomicU64::new(0);
static REPORT_PORT: AtomicU64 = AtomicU64::new(0);
const CHILD_READY: u32 = 1 << 24;
const CHILD_FAILED: u32 = 1 << 25;

impl Report {
    /// `ENOMEM`: there is no room to hear from the child, which is found out before there is one.
    fn new(child: u64) -> Result<Report, c_int> {
        let mut r = Report {
            ours: 0,
            theirs: 0,
            port: 0,
            child: 0,
        };
        let ch = sys::channel_create();
        if ch.status != 0 {
            return Err(12);
        }
        (r.ours, r.theirs) = (ch.a1 as u64, ch.a2 as u64);
        let port = sys::port_create();
        if port.status != 0 {
            return Err(12);
        }
        r.port = port.a1 as u64;
        let dup = sys::handle_duplicate(child, rt::abi::rights::Rights::SAME.0);
        if dup.status != 0 {
            return Err(12);
        }
        r.child = dup.a1 as u64;
        let bound = |object: u64, mask: u32, key: u64| {
            sys::port_bind_flags(r.port, object, mask, key, 0).status == 0
        };
        if !bound(r.ours, CHILD_READY | CHILD_FAILED, 1)
            || !bound(
                r.child,
                rt::abi::signals::TERMINATED | rt::abi::signals::STOPPED,
                2,
            )
        {
            return Err(12);
        }
        REPORT_OURS.store(r.ours, Ordering::SeqCst);
        REPORT_THEIRS.store(r.theirs, Ordering::SeqCst);
        REPORT_PORT.store(r.port, Ordering::SeqCst);
        Ok(r)
    }

    /// Wait for the child's answer, its end or its stop: false if it said it has no signal thread. A child that something else ended first
    /// was made, and so was one that is stopped before it answers (as `fork` answers for a child stopped at once): should it find no room
    /// for its thread when it is continued, it ends itself, killed. So `fork` waits for nothing that may never come. (A wait is never
    /// refused for memory.)
    fn ready(&mut self, child: u64) -> bool {
        sys::handle_close(core::mem::take(&mut self.theirs));
        crate::sigthread::hold_for_a_dead_child(child);
        loop {
            let mut packets = [rt::PortPacket::default(); 2];
            let r = sys::port_wait_many(self.port, &mut packets, u64::MAX);
            match r.status() {
                Some(rt::abi::status::Status::Ok) => {}
                // (a signal of the parent's own, which it takes when the call is done)
                Some(rt::abi::status::Status::Interrupted) => continue,
                _ => return false,
            }
            // (the child's state first and its answer second: an answer written before it stopped or ended is seen)
            let state = sys::object_signals(self.child);
            let said = sys::object_signals(self.ours);
            if said.status != 0 {
                return true;
            }
            if said.a1 as u32 & CHILD_FAILED != 0 {
                return false;
            }
            let over = rt::abi::signals::TERMINATED | rt::abi::signals::STOPPED;
            if said.a1 as u32 & CHILD_READY != 0
                || (state.status == 0 && state.a1 as u32 & over != 0)
            {
                return true;
            }
            // (stopped and continued again before it was looked at)
        }
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        REPORT_OURS.store(0, Ordering::SeqCst);
        REPORT_THEIRS.store(0, Ordering::SeqCst);
        REPORT_PORT.store(0, Ordering::SeqCst);
        for h in [self.ours, self.theirs, self.port, self.child] {
            if h != 0 {
                sys::handle_close(h);
            }
        }
    }
}

/// In the child: tell a parent that waits whether the signal thread is there. If it is not, stay here until the parent ends this process (a
/// child that ended by itself could be told of as one that ran), or until the parent has gone on or gone: it counted this child as made if
/// it found it stopped, and this one then ends killed, which is nobody's answer of the program's.
fn report(ready: bool) {
    let (ours, theirs, port) = (
        REPORT_OURS.swap(0, Ordering::SeqCst),
        REPORT_THEIRS.swap(0, Ordering::SeqCst),
        REPORT_PORT.swap(0, Ordering::SeqCst),
    );
    if theirs == 0 {
        return;
    }
    sys::handle_close(ours);
    sys::handle_close(port);
    let said = if ready { CHILD_READY } else { CHILD_FAILED };
    sys::object_signal_peer(theirs, 0, said);
    if !ready {
        // (a signal thread that did start may interrupt the wait)
        while sys::object_wait(theirs, rt::abi::signals::PEER_CLOSED, u64::MAX).status()
            == Some(rt::abi::status::Status::Interrupted)
        {}
        sys::exit(crate::sig::SIGNALED_BASE - crate::sig::SIGKILL);
    }
    sys::handle_close(theirs);
}

/// Everything from the plan to the child's start; the child's pid. `made` holds the VMOs made for it (closed by the caller either way).
unsafe fn build(
    me: u64,
    child: u64,
    pid: u32,
    ctx: *mut Ctx,
    made: &mut Vec<(u64, u64)>,
    notifier: &mut Option<crate::sync::MutexGuard<'static, ()>>,
    report: &mut Option<Report>,
) -> Result<u32, c_int> {
    let ppid = crate::sig::getpid() as u32;

    // ---- the plan: everything that allocates ----
    // (the list of regions is taken last: an allocation can make the heap map a new chunk or run, which the child would lack)
    crate::fd::fork_prepare()?;
    let aborted = |e: c_int| -> c_int {
        crate::fd::fork_abort();
        e
    };
    // the signal thread is quiet from here to the child's start: it changes no memory of the process without the table's lock, and it uses no heap (SGN3)
    // (the connection's reader and the table of children are let go of too: the signal thread takes all three)
    let told = crate::pids::fork_lock();
    let drain = crate::reactor::fork_lock();
    let children = crate::spawn::fork_lock();
    let quiet = crate::sig::table();
    // (T417: a child with a handler to run needs its signal thread; it says whether it has one, and with none there is no child)
    if crate::sig::fork_needs_thread(&quiet) {
        match Report::new(child) {
            Ok(r) => *report = Some(r),
            Err(e) => return Err(aborted(e)),
        }
    }
    let pieces = crate::compat::pieces_for_fork();
    // the anonymous private VMOs: the child's own, one for each of the parent's handles (`made`, sorted by the parent's VMO, which the lookups
    // below and the child's `fork_child_fix` search)
    let Some(private) = mapcore::fork::private_vmos(&pieces) else {
        return Err(aborted(12));
    };
    if made.try_reserve(private.len()).is_err() {
        return Err(aborted(12));
    }
    for (vmo, any) in private {
        let new = child_vmo(vmo, any).map_err(aborted)?;
        made.push((vmo, new));
    }
    let mut table: Vec<(u64, u64)> = Vec::new();
    if table.try_reserve_exact(made.len()).is_err() {
        return Err(aborted(12));
    }
    table.extend_from_slice(made);
    let table = table.into_boxed_slice();
    REMAP_LEN.store(table.len(), Ordering::SeqCst);
    REMAP_PTR.store(
        alloc::boxed::Box::into_raw(table) as *mut (u64, u64) as usize,
        Ordering::SeqCst,
    );
    CHILD_PID.store(pid, Ordering::SeqCst);
    PARENT_PID.store(ppid, Ordering::SeqCst);
    // the regions: counted, room made with some to spare, then listed (the listing allocates nothing)
    let mut regs: Vec<Region> = Vec::new();
    let mut counted = Vec::new();
    regions(me, &mut counted).map_err(aborted)?; // (a list of its own: `regions` is the one place that knows what is left out)
    if regs.try_reserve_exact(counted.len() + 32).is_err() {
        return Err(aborted(12));
    }
    drop(counted);
    regions(me, &mut regs).map_err(aborted)?;
    let find = |at: u64| mapcore::fork::piece_at(&pieces, at, &mut ());

    // ---- from here to the child's start nothing allocates or frees ----
    let clone_and_start = || -> Result<(), i32> {
        let r = sys::process_clone_handles(me, child);
        if r.status != 0 {
            return Err(r.status);
        }
        for g in &regs {
            let share = |why: u64| sys::process_clone_region(me, child, g.base, why);
            let r = if let Some(p) = find(g.base) {
                match p.kind {
                    mapcore::Kind::Anon { shared: true }
                    | mapcore::Kind::File { shared: true }
                    | mapcore::Kind::Hole => share(clone_mode::SHARE),
                    mapcore::Kind::Anon { shared: false } => {
                        let new = mapcore::fork::made_for(made, p.vmo, &mut ());
                        sys::process_map(child, new, g.base, g.off, g.len, g.perms)
                    }
                    mapcore::Kind::File { shared: false } => share(by_ceiling(g)),
                }
            } else {
                share(by_ceiling(g))
            };
            if r.status != 0 {
                return Err(r.status);
            }
        }
        let sp = ((ctx as usize).wrapping_sub(4096) & !15) as u64;
        crate::sigthread::stop_an_unstarted_child(child);
        crate::sigthread::end_an_unstarted_child(child, 32);
        let r = sys::process_start_features(
            child,
            os_fork_child_entry as *const () as usize as u64,
            sp,
            0,
            ctx as u64,
            start_features::NO_BOOTSTRAP,
        );
        if r.status != 0 {
            return Err(r.status);
        }
        Ok(())
    };
    // (the child has its PID from the start of this: a signal to it may end it at any step, and every step then answers BAD_STATE. Such a
    // child was made, and has ended of the signal, OD493; BAD_STATE for a child that lives is a failure like any other)
    if let Err(status) = clone_and_start() {
        let ended = CHILD_CONN.load(Ordering::SeqCst) != 0
            && status == rt::abi::status::Status::BadState.code()
            // (changes nothing: a child that lives is refused for the address)
            && sys::process_unmap(child, 1).status == status;
        if !ended {
            return Err(aborted(mem_errno(status)));
        }
    }
    drop(quiet);
    drop(children);
    drop(drain);
    drop(told);
    crate::fd::fork_release();
    // (no lock of the library's is held while waiting)
    notifier.take();
    if report.as_mut().is_some_and(|r| !r.ready(child)) {
        return Err(12);
    }
    Ok(pid)
}

/// A region nobody may write (its ceiling has no write) is the same memory for parent and child for good; any other is a copy.
fn by_ceiling(g: &Region) -> u64 {
    if g.ceiling & 2 == 0 {
        clone_mode::SHARE
    } else {
        clone_mode::SNAPSHOT
    }
}

/// The child's first code (on a scratch stack below the saved registers, with the library's base in `a2`). Returns the saved registers' address.
#[no_mangle]
unsafe extern "C" fn os_fork_child_main(ctx: *mut Ctx, _a1: usize, lib: usize) -> *mut Ctx {
    let _entry = crate::sig::enter();
    // (no call is possible until this: the copied table of entry points is the parent's library's)
    if !rt::library::init(lib) {
        // nothing can be said: no call can be made
        core::arch::asm!("unimp", options(noreturn));
    }
    // (before anything makes a handle: the signal thread's were copied; and the lock the parent held over the copy)
    crate::sigthread::fork_child_close();
    crate::sig::fork_child_unlock_table();
    crate::spawn::fork_child_unlock();
    crate::reactor::fork_child_unlock();
    crate::pids::fork_child_unlock();
    IN_FORK.store(false, Ordering::SeqCst);
    let (pid, ppid) = (
        CHILD_PID.load(Ordering::SeqCst),
        PARENT_PID.load(Ordering::SeqCst),
    );
    let (p, n) = (
        REMAP_PTR.load(Ordering::SeqCst),
        REMAP_LEN.load(Ordering::SeqCst),
    );
    let remap: &[(u64, u64)] = if p == 0 {
        &[]
    } else {
        core::slice::from_raw_parts(p as *const (u64, u64), n)
    };
    rt::heap::HEAP.after_fork();
    // (the list of threads is the parent's: only this one is here, DL5)
    rt::tls::after_fork();
    // (the thread control block is the parent's copy, with the parent's thread's kernel id in it)
    let parent = crate::thread::cached_tid();
    crate::thread::forget_tid();
    crate::thread::set_threaded(false);
    crate::file::fork_child(parent, crate::thread::my_tid());
    crate::compat::fork_child_fix(remap);
    // (this process's own connection, no children and no bell of the parent's, before anything reads a connection: `sig::fork_child`
    // may start the signal thread)
    crate::pids::fork_child(CHILD_CONN.load(Ordering::SeqCst), pid, ppid);
    crate::reactor::fork_child();
    crate::spawn::fork_child();
    // (before the pending signals are cleared: a signalfd's event is shared with the parent until this)
    crate::sig::renew_signalfds();
    report(crate::sig::fork_child());
    // (the server gave this process what it had been told of its parent; a fork from a handler has another mask)
    crate::pids::publish();
    crate::fd::fork_child();
    // (`/proc` is the parent's connection, tagged as the parent: one of its own, tagged as this process)
    crate::fd::retag_proc(pid);
    // (the sockets are the parent's handles at the same values, as the pipes are; the connection to the stack is shared too, for the kernel gives each call its own reply)
    // (what an epoll set still has is bound to a port of the child's own)
    crate::poll::fork_child();
    crate::fd::rebuild_sets();
    crate::sched::after_fork(SCHED.load(Ordering::SeqCst));
    let hs = handlers();
    run(hs.iter().map(|h| h.2));
    drop(_entry);
    crate::sig::fork_child_depth(FORK_DEPTH.load(Ordering::SeqCst));
    ctx
}
