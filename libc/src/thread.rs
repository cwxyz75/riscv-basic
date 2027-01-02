//! Threads (S7c-3b, S7-SPEC section 5): `pthread` on the kernel's futexes and `thread_spawn` (task 9: the kernel provisions and frees the stack),
//! per-thread `errno` and keys through the thread control block (TCB, [`rt::tls::Tcb`]) that lies below `tp`
//! (DL5), and the big main stack.
//!
//! The kernel saves and restores a user thread's `tp` across traps and starts a spawned thread with the
//! `tp` it was given (its static TLS, past its TCB); library calls from a thread with no block fall back to
//! process-wide state (a single static `errno`).

use crate::errno::ERANGE;
use crate::sync::Mutex;
use core::ffi::{c_char, c_int, c_long, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use rt::abi::signals;
use rt::abi::status::Status;
use rt::tls::{Tcb, KEYS};

pub const EAGAIN: c_int = 11;
pub const ENOMEM: c_int = 12;
pub const EBUSY: c_int = 16;
pub const EINVAL: c_int = 22;
const ENOTSUP: c_int = 95;
pub const EDEADLK: c_int = 35;
pub const EPERM: c_int = 1;
pub const ETIMEDOUT: c_int = 110;

/// The default thread stack: 256 KiB (the kernel maps it in the stack arena, committed lazily, with a guard below).
const STACK_BYTES: u64 = 256 * 1024;
/// Threads this library made that have not ended (the main thread is not counted): a `fork` is refused while there is one.
static OTHER_THREADS: AtomicU32 = AtomicU32::new(0);
/// The program's threads that have not reached their end, the main thread among them: the one that takes it to 0 ends the process
/// (`exit(0)`, as POSIX has it after the last thread; the library's own threads are not counted).
static LIVE: AtomicU32 = AtomicU32::new(1);

/// Whether no program thread is left: so only after a library thread's creation of one failed as the last of the others ended.
pub(crate) fn none_live() -> bool {
    LIVE.load(Ordering::SeqCst) == 0
}

/// A thread that was counted and will never run.
fn uncount() {
    OTHER_THREADS.fetch_sub(1, Ordering::SeqCst);
    LIVE.fetch_sub(1, Ordering::SeqCst);
}
/// Set before the process can have a second thread, and never cleared but in a `fork` child: from then on the one-byte stream calls take the
/// stream's lock. Set on the program's only thread (`pthread_create`, and where the timers' notifier is made, which later creates threads of its
/// own), which is then between stream calls or in one that holds the lock: no unlocked operation is under way when a second thread starts.
static THREADED: AtomicBool = AtomicBool::new(false);

#[inline]
pub(crate) fn threaded() -> bool {
    THREADED.load(Ordering::Relaxed)
}

pub(crate) fn set_threaded(on: bool) {
    let was = THREADED.swap(on, Ordering::Relaxed);
    if on && !was {
        // (the stream calls under way, this thread's alone, took no lock)
        crate::file::materialize();
    }
}

/// The kernel id this thread has cached (0: none asked for yet, so it holds no stream): a `fork` child reads its parent's here before
/// [`forget_tid`].
pub(crate) fn cached_tid() -> u64 {
    let t = tcb();
    if t.is_null() {
        0
    } else {
        // SAFETY: as in `my_tid`.
        unsafe { (*t).posix.tid.load(Ordering::Relaxed) }
    }
}

/// The handles of threads that have called `exit_thread` and were not yet seen ended (TERMINATED: the kernel frees a thread's stack as it ends, after
/// the library stopped counting it). `fork` waits for each, so that the regions it lists are the ones that will be there when it clones them.
/// Room for every push is made by `pthread_create` (capacity at least the entries plus the threads that will still push), so an ending thread
/// allocates nothing. An ending thread also closes the entries it finds ended already, so the list holds only threads in their last instants (the last
/// thread to end keeps its entry until the next ending or a `fork`: at most one more handle).
///
/// **Lock order (CONCURRENCY.md rules 5 to 7): a leaf.** Taken only by `pthread_create` (to reserve room), by an ending thread (to reap and push) and by
/// `fork` (to drain, while the process has one thread and no one else to take it); nothing else is taken while it is held but the kernel's non-blocking
/// `object_signals` and `handle_close`, and it is not taken from a signal handler. It is per process and per thread create and end, a path that already
/// makes a kernel call each, so its cost is a few instructions beside them.
static EXITING: Mutex<alloc::vec::Vec<u64>> = Mutex::new(alloc::vec::Vec::new());

/// Whether the process has only its main thread (the `fork` shim's test).
pub fn single_threaded() -> bool {
    OTHER_THREADS.load(Ordering::SeqCst) == 0
}

const EXITED: u32 = 1;
const DETACHED: u32 = 2;

/// Who owns a lock: the thread's TCB address, or 1 for a thread without one (never 0, which means
/// "unowned").
pub(crate) fn owner_id() -> usize {
    match tcb() as usize {
        0 => 1,
        p => p,
    }
}

/// The calling thread's word for its `poll` set (`poll.rs`); `None` for a thread with no control block.
pub(crate) fn poll_slot() -> Option<*mut usize> {
    let t = tcb();
    // SAFETY: the thread's own block, which lives until the thread's end; only the field's address is taken.
    (!t.is_null()).then(|| unsafe { core::ptr::addr_of_mut!((*t).posix.poll) })
}

/// The calling thread's word for its sleep port (`poll.rs`); `None` for a thread with no control block.
pub(crate) fn sleep_slot() -> Option<*mut usize> {
    let t = tcb();
    // SAFETY: the thread's own block, which lives until the thread's end; only the field's address is taken.
    (!t.is_null()).then(|| unsafe { core::ptr::addr_of_mut!((*t).posix.sleep) })
}

fn tcb() -> *mut Tcb {
    rt::tls::current().map_or(core::ptr::null_mut(), core::ptr::NonNull::as_ptr)
}

/// The fallback for a thread without a TCB: one racy int for the whole process.
static mut FALLBACK_ERRNO: c_int = 0;

/// `errno`'s address: the calling thread's, or the process-wide fallback when `tp` is not set.
pub fn errno_ptr() -> *mut c_int {
    let t = tcb();
    if t.is_null() {
        core::ptr::addr_of_mut!(FALLBACK_ERRNO)
    } else {
        // SAFETY: a TCB made by this library lives until its thread is joined.
        unsafe { core::ptr::addr_of_mut!((*t).posix.errno) }
    }
}

/// The calling (main) thread's block is the one the runtime's entry made (a creator that gave the thread its own `tp` left none: it gets one here).
pub fn init_main_thread() {
    let mut t = tcb();
    if t.is_null() {
        // (start-up: without a block there is no `errno` and no `pthread_self`)
        t = rt::tls::new_thread().expect("a block for the main thread");
        rt::tls::set_current(core::ptr::NonNull::new(t));
    }
    // SAFETY: the calling thread's own block.
    unsafe { (*t).posix.main = true };
    note_stack();
}

// ---- thread creation ----

#[repr(C)]
pub struct Attr {
    pub(crate) stacksize: u64,
    pub(crate) detached: c_int,
    /// `PTHREAD_INHERIT_SCHED` (0: the creator's scheduling) or `PTHREAD_EXPLICIT_SCHED` (1: `policy` and `priority`).
    pub(crate) inherit: c_int,
    pub(crate) policy: c_int,
    pub(crate) priority: c_int,
    /// The lowest address of a stack the program gives (`pthread_attr_setstack`: `stacksize` bytes of it); null: the library's.
    pub(crate) stackaddr: *mut c_void,
}

const EXPLICIT_SCHED: c_int = 1;
const SCOPE_SYSTEM: c_int = 0;
const SCOPE_PROCESS: c_int = 1;

pub type PthreadT = usize;

extern "C" fn thread_main(tcb_addr: usize, tid: usize) -> ! {
    note_stack();
    let t = tcb_addr as *mut Tcb;
    // SAFETY: `t` was filled by `pthread_create` before the thread started, and the kernel set `tp` past it from the spawn record. (A new thread's `a1` is
    // its kernel thread id.)
    let ret = unsafe {
        (*t).posix.tid.store(tid as u64, Ordering::Relaxed);
        ((*t).posix.start.expect("a thread has an entry"))((*t).posix.arg)
    };
    // SAFETY: as above.
    unsafe { exit_thread(t, ret) }
}

/// End the calling thread. Whoever sets the second of EXITED and DETACHED owns the TCB's memory: the thread (if it was
/// already detached) or `pthread_detach` (if the thread had already exited). The kernel frees the stack.
unsafe fn exit_thread(t: *mut Tcb, ret: *mut c_void) -> ! {
    // (the program's destructors run first, at depth 0: they may be cancelled no more, and signals reach them)
    (*t).signal
        .cancel
        .fetch_or(crate::cancel::DISABLED, Ordering::SeqCst);
    destroy_specifics(t);
    // (the last one stays counted: it runs the program's `atexit` functions, which may make threads and join them)
    if LIVE
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            (n > 1).then(|| n - 1)
        })
        .is_err()
    {
        crate::stdlib::exit(0);
    }
    // (never left: the thread ends)
    let _entry = crate::sig::enter();
    crate::file::leave_queue();
    // (a thread that ends holding a stream passes it on)
    crate::file::release_owned();
    crate::spawn::abandon_waits();
    let main = (*t).posix.main;
    if main {
        // (the first thread has no handle in its block but the signals' one, which goes with its registration: one for a joiner)
        let h = (*t).signal.handle.load(Ordering::SeqCst);
        let d = rt::sys::handle_duplicate(h, rt::abi::rights::Rights::SAME.0);
        if h != 0 && d.status == 0 {
            (*t).posix.handle.store(d.a1 as u64, Ordering::SeqCst);
        }
    }
    crate::sigsend::unregister(&(*t).signal, crate::thread::my_tid());
    crate::poll::retire_thread();
    // The thread leaves the list and gives back its slots of added modules (DL5), its cached blocks go back (LSC1), and `tp` lets go of the block before
    // anyone else may free it (a detacher or a joiner, once EXITED is set).
    rt::tls::detach_thread(t);
    rt::heap::retire_thread();
    rt::tls::set_current(None);
    (*t).posix.retval = ret;
    let word = (*t).posix.state.as_ptr();
    let fork_handle = (*t).posix.fork_handle;
    let old = (*t).posix.state.fetch_or(EXITED, Ordering::SeqCst);
    rt::sys::futex_wake(word, u32::MAX);
    // (the first thread's block stays: the library names it for as long as the process lives)
    if old & DETACHED != 0 && !main {
        rt::tls::free_thread(t);
    }
    // (counted until the last thing this thread does with the heap: `fork` is refused while it counts. The kernel's end of the thread, which frees its
    // stack, is the next instruction after that, so the thread's handle goes on `EXITING` first, and `fork` waits for its end there: no look again)
    if fork_handle != 0 {
        let mut l = EXITING.lock();
        l.retain(|&h| {
            let r = rt::sys::object_signals(h);
            let ended = r.status != 0 || r.a1 as u32 & signals::TERMINATED != 0;
            if ended {
                rt::sys::handle_close(h);
            }
            !ended
        });
        // (room was made by `pthread_create`: this allocates nothing)
        l.push(fork_handle);
    }
    if !main {
        OTHER_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
    rt::sys::thread_exit(0)
}

/// The handles of the threads that have ended their part (`exit_thread`) are waited for until the kernel has ended each: after this every stack of
/// a thread that has been counted out is gone, and `fork`'s list of regions will not name one. Called by `fork` with no other thread running.
pub(crate) fn wait_exited() {
    loop {
        let h = EXITING.lock().pop();
        let Some(h) = h else { return };
        loop {
            let w = rt::sys::object_wait(h, signals::TERMINATED, u64::MAX);
            let interrupted = w.status() == Some(Status::Interrupted);
            if !interrupted {
                break;
            }
        }
        rt::sys::handle_close(h);
    }
}

/// The entry of a thread whose creation was given up after it was made (`pthread_create` could not duplicate its handle): it ends at once.
extern "C" fn abandoned(_: *mut c_void) -> *mut c_void {
    core::ptr::null_mut()
}

/// A detached thread with a stack of `stack` bytes (0: the default), with the caller's signal mask: false if there is no room. (A timer's
/// `SIGEV_THREAD`.)
pub(crate) fn start_detached(
    f: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    arg: *mut c_void,
    stack: u64,
    sched: (u8, bool),
) -> bool {
    let attr = Attr {
        stacksize: stack,
        detached: 1,
        inherit: 0,
        policy: 0,
        priority: 0,
        stackaddr: core::ptr::null_mut(),
    };
    let mut t: PthreadT = 0;
    // SAFETY: a local `pthread_t` and attribute object.
    unsafe { create(&mut t, &attr, f, arg, Some(sched)) == 0 }
}

/// The policy and priority an attribute object asks for explicitly (`None`: the creator's, or no object).
///
/// # Safety
/// `a` is null or an initialised `pthread_attr_t`.
pub(crate) unsafe fn explicit_sched_of(a: *const Attr) -> Option<crate::sched::Sched> {
    // SAFETY: the caller's.
    let a = unsafe { a.as_ref() }?;
    (a.inherit == EXPLICIT_SCHED).then_some(crate::sched::Sched {
        policy: a.policy,
        priority: a.priority,
    })
}

/// The stack size an attribute object asks for (0: none, or no object).
///
/// # Safety
/// `a` is null or an initialised `pthread_attr_t`.
pub(crate) unsafe fn stack_size_of(a: *const Attr) -> u64 {
    if a.is_null() {
        0
    } else {
        // SAFETY: the caller's.
        unsafe { (*a).stacksize }
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_create(
    out: *mut PthreadT,
    attr: *const Attr,
    start: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    arg: *mut c_void,
) -> c_int {
    create(out, attr, start, arg, None)
}

/// [`pthread_create`], with the base priority and round-robin bit to make the thread with (`None`: what the attribute object says).
unsafe fn create(
    out: *mut PthreadT,
    attr: *const Attr,
    start: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    arg: *mut c_void,
    sched: Option<(u8, bool)>,
) -> c_int {
    let _entry = crate::sig::enter();
    let (detached, size) = if attr.is_null() {
        (false, STACK_BYTES)
    } else {
        (
            (*attr).detached != 0,
            if (*attr).stacksize == 0 {
                STACK_BYTES
            } else {
                (*attr).stacksize
            },
        )
    };
    // (scheduling the attribute object asks for: a policy and priority that do not go together are refused before anything is made)
    let explicit = if attr.is_null() || (*attr).inherit != EXPLICIT_SCHED {
        None
    } else {
        let s = crate::sched::Sched {
            policy: (*attr).policy,
            priority: (*attr).priority,
        };
        if let Err(e) = s.check() {
            return e;
        }
        Some(s)
    };
    // (a stack of the program's own: the thread starts at its top, and the kernel provisions nothing)
    let own_sp = if attr.is_null() || (*attr).stackaddr.is_null() {
        0
    } else {
        ((*attr).stackaddr as u64).wrapping_add(size) & !15
    };
    // (KLIM4, OD407 (4): a thread's stack has no maximum but the stack arena's size, and what it costs is the job's quota)
    if own_sp == 0 && size > rt::abi::user::STACK_ARENA_END - rt::abi::user::STACK_ARENA_BASE {
        return EINVAL;
    }
    let size = if own_sp == 0 {
        size.max(16 * 1024).next_multiple_of(4096)
    } else {
        0
    };
    // the thread's one allocation: its TCB, its static TLS and every module's loaded now (DL5); refused, the creation is EAGAIN
    let Ok(t) = rt::tls::new_thread() else {
        *out = 0;
        return EAGAIN;
    };
    (*t).posix.start = Some(start);
    (*t).posix.arg = arg;
    // (a new thread inherits its creator's signal mask; nothing is pending for it)
    (*t).signal.mask.store(
        crate::sig::me().mask.load(Ordering::Relaxed),
        Ordering::Relaxed,
    );
    if detached {
        (*t).posix.state.store(DETACHED, Ordering::SeqCst);
    }
    // the creator's `pthread_t` is stored before the thread can run (a thread may read it at once)
    *out = t as PthreadT;
    // Every thread is made SUSPENDED (EX1) and resumed only once its handles are in its TCB, so whoever holds its `pthread_t` (the thread itself, a joiner,
    // a detacher) finds the handle there from the thread's first instruction: nobody waits for the creator to get round to it, which under strict
    // priorities, with the creator below them, it might never do (T83 (7)). A detached thread is made with a handle too (it is not the kernel's
    // DETACHED kind): its end is what `fork` waits for (`EXITING`), and the thread hands the handle over as it ends.
    let rec = rt::SpawnArgs {
        entry: thread_main as *const () as usize as u64,
        arg: t as u64,
        tp: rt::tls::tp_of(t) as u64,
        stack_bytes: size,
        // (the kernel gives the new thread its creator's priority; the round-robin bit is the library's to pass on)
        flags: rt::abi::spawn::SUSPENDED
            | crate::sched::inherited_flags()
            | if own_sp != 0 {
                rt::abi::spawn::CALLER_STACK
            } else {
                0
            },
        sp: own_sp,
        ..Default::default()
    };
    // (a stack of the program's own is bounded by what the program said: the mapping it lies in may hold other stacks)
    if own_sp != 0 {
        let lo = (*attr).stackaddr as u64;
        (*t).signal.own_lo.store(lo as usize, Ordering::Relaxed);
        (*t).signal.own_hi.store(
            lo.wrapping_add((*attr).stacksize as u64) as usize,
            Ordering::Release,
        );
    }
    // room for the thread's entry on `EXITING` (the entries and every thread that will still push), made before it exists
    {
        let mut l = EXITING.lock();
        if l.try_reserve(OTHER_THREADS.load(Ordering::SeqCst) as usize + 1)
            .is_err()
        {
            drop(l);
            rt::tls::free_thread(t);
            *out = 0;
            return EAGAIN;
        }
        OTHER_THREADS.fetch_add(1, Ordering::SeqCst);
        LIVE.fetch_add(1, Ordering::SeqCst);
    }
    // (a library thread that creates one was made after the flag was set, or it could be set under a byte call that runs unlocked)
    debug_assert!(crate::sig::me().library.load(Ordering::Relaxed) == 0 || threaded());
    set_threaded(true);
    let me = rt::sys::process_self().a1 as u64;
    let r = rt::sys::thread_spawn(me, &rec);
    rt::sys::handle_close(me);
    if r.status != 0 {
        uncount();
        rt::tls::free_thread(t);
        *out = 0;
        // (the one argument of the program's own that the kernel refuses: a stack that is not its memory's addresses)
        return if own_sp != 0 && r.status == Status::InvalidArgs.code() {
            EINVAL
        } else {
            EAGAIN
        };
    }
    let handle = r.a1 as u64;
    // (asked for and refused, the thread never runs a line of the program: `EPERM` for a priority its job does not allow)
    let refused = match sched {
        Some((base, rr)) => crate::sched::write(handle, base, rr).err(),
        None => explicit.and_then(|s| crate::sched::set(handle, s).err()),
    };
    if let Some(e) = refused {
        end_refused(t, handle);
        *out = 0;
        return e;
    }
    if detached {
        (*t).posix.fork_handle = handle;
    } else {
        let dup = rt::sys::handle_duplicate(handle, rt::abi::rights::Rights::SAME.0);
        if dup.status != 0 {
            (*t).posix.fork_handle = handle;
            end_unstarted(t, handle);
            *out = 0;
            return EAGAIN;
        }
        (*t).posix.fork_handle = dup.a1 as u64;
        (*t).posix.handle.store(handle, Ordering::SeqCst);
    }
    // (signals: the first thread has a handle by now, and the new one has a handle of the library's and is listed before it runs)
    crate::sigsend::first_thread();
    let own = rt::sys::handle_duplicate(handle, rt::abi::rights::Rights::SAME.0);
    let listed = own.status == 0
        && crate::sigsend::register(&(*t).signal, own.a1 as u64, r.a2 as u64).is_ok();
    if !listed {
        if own.status == 0 {
            rt::sys::handle_close(own.a1 as u64);
        }
        // (as above: it ends at once, and frees its own record)
        (*t).posix.start = Some(abandoned);
        (*t).posix.state.store(DETACHED, Ordering::SeqCst);
        if !detached {
            rt::sys::handle_close(handle);
            (*t).posix.handle.store(0, Ordering::SeqCst);
        }
        *out = 0;
        let h = if detached {
            handle
        } else {
            (*t).posix.fork_handle
        };
        if rt::sys::thread_resume(h).status != 0 {
            uncount();
            rt::sys::handle_close(h);
            rt::tls::free_thread(t);
        }
        return EAGAIN;
    }
    let resumed = rt::sys::thread_resume(handle).status;
    if resumed == rt::abi::status::Status::BadState as i32 {
        // (the thread has ended without running a line: its process is being killed; nothing else holds `t`)
        uncount();
        crate::sigsend::unregister(&(*t).signal, r.a2 as u64);
        rt::sys::handle_close(handle);
        if !detached {
            rt::sys::handle_close((*t).posix.fork_handle);
        }
        rt::tls::free_thread(t);
        *out = 0;
        return EAGAIN;
    }
    // (any other refusal means the handle was taken from under the creator, by a program that used the `pthread_t` before `pthread_create`
    // returned: the thread could never run, so this is loud rather than a thread parked for ever)
    assert!(
        resumed == 0,
        "pthread_create: thread_resume refused ({resumed})"
    );
    0
}

/// A thread made SUSPENDED whose creation is given up: it has to end. It is given an entry that returns, and is left detached to free its own
/// record; `t`'s `fork_handle` is `handle`.
unsafe fn end_unstarted(t: *mut Tcb, handle: u64) {
    (*t).posix.start = Some(abandoned);
    (*t).posix.state.store(DETACHED, Ordering::SeqCst);
    if rt::sys::thread_resume(handle).status != 0 {
        // (it ended without running a line: its process is being killed; nothing else holds `t`)
        uncount();
        rt::sys::handle_close(handle);
        rt::tls::free_thread(t);
    }
}

/// A thread made SUSPENDED whose scheduling was refused: it ends, and is waited for here, so that a refused `pthread_create` leaves the process as it
/// was (a `fork` right after it finds no thread). The wait lends no priority: the thread runs at the base priority the caller was made with it at, so
/// a caller running on a lent one waits for a lower thread.
unsafe fn end_refused(t: *mut Tcb, handle: u64) {
    (*t).posix.start = Some(abandoned);
    (*t).posix.state.store(0, Ordering::SeqCst);
    (*t).posix.fork_handle = 0;
    if rt::sys::thread_resume(handle).status != 0 {
        // (it ended without running a line: its process is being killed)
        uncount();
    } else {
        loop {
            let w = rt::sys::object_wait(handle, signals::TERMINATED, u64::MAX);
            if w.status == 0 && w.a1 as u32 & signals::TERMINATED != 0 {
                break;
            }
            if w.status() != Some(Status::Interrupted) {
                // (the wait is refused: the thread may still be using its record, which it frees itself as a detached one, unless it is past that)
                if (*t).posix.state.fetch_or(DETACHED, Ordering::SeqCst) & EXITED != 0 {
                    break;
                }
                rt::sys::handle_close(handle);
                return;
            }
        }
    }
    rt::sys::handle_close(handle);
    rt::tls::free_thread(t);
}

/// The first thread's handle, for a call from another thread (made when the first thread was: `sigsend::first_thread`); 0 from the first thread.
pub(crate) fn first_thread_handle() -> Option<u64> {
    let first = crate::sig::initial()?;
    if core::ptr::eq(first, crate::sig::me()) {
        return Some(0);
    }
    match first.handle.load(Ordering::SeqCst) {
        0 => None,
        h => Some(h),
    }
}

/// The handle to read or set the scheduling of thread `th` by: 0 for the caller, else the first thread's, or the one `fork` waits for, which the
/// thread keeps until it ends (the joinable thread's other one is closed by a `pthread_detach` that may run meanwhile). `None`: `ESRCH`.
///
/// # Safety
/// `th` is 0 or a `pthread_t` whose thread has not been joined, and is not detached and ended.
pub(crate) unsafe fn sched_handle(th: PthreadT) -> Option<u64> {
    let t = th as *mut Tcb;
    if t.is_null() {
        return None;
    }
    if t == tcb() {
        return Some(0);
    }
    if (*t).posix.main {
        return first_thread_handle();
    }
    if (*t).posix.state.load(Ordering::SeqCst) & EXITED != 0 {
        return None;
    }
    let h = (*t).posix.fork_handle;
    (h != 0).then_some(h)
}

/// The thread object's handle: in the TCB before the thread first runs (`pthread_create` resumes it only then), so whoever holds a joinable
/// thread's `pthread_t` finds it there.
unsafe fn handle_of(t: *mut Tcb) -> u64 {
    let h = (*t).posix.handle.load(Ordering::SeqCst);
    // (a joinable thread without its handle is the hand-off broken: a thread ran before its creator stored it, T83 (7); the C transcript's
    // self-detaching threads end the program here if that ever comes back)
    assert!(h != 0, "a joinable thread has no handle in its TCB");
    h
}

#[no_mangle]
pub unsafe extern "C" fn pthread_join(th: PthreadT, retval: *mut *mut c_void) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    let t = th as *mut Tcb;
    if t == tcb() {
        return EDEADLK;
    }
    loop {
        let s = (*t).posix.state.load(Ordering::SeqCst);
        if s & DETACHED != 0 {
            return EINVAL;
        }
        if s & EXITED != 0 {
            break;
        }
        // (`pthread_join` has no ENOMEM in POSIX either: a refused wait ends the process naming the status, as `pthread_once`'s)
        expect_wait(wait_on(&(*t).posix.state, s, u64::MAX, 0));
        // (a cancelled join leaves the thread joinable)
        if crate::cancel::interrupts() {
            return 0;
        }
    }
    // it announced its exit; wait until the thread object is really finished (its stack is freed by the kernel then)
    let main = (*t).posix.main;
    // (the first thread may have ended before it had a handle to give)
    let handle = if main {
        (*t).posix.handle.load(Ordering::SeqCst)
    } else {
        handle_of(t)
    };
    loop {
        if handle == 0 {
            break;
        }
        let w = heard(rt::sys::object_wait_c(
            crate::sig::poke(),
            handle,
            signals::TERMINATED,
            u64::MAX,
        ));
        if w.status == 0 && w.a1 as u32 & signals::TERMINATED != 0 {
            break;
        }
        if crate::cancel::interrupts() {
            return 0;
        }
    }
    if !retval.is_null() {
        *retval = (*t).posix.retval;
    }
    if main {
        // (its block stays, so what says it was joined does too)
        (*t).posix.state.fetch_or(DETACHED, Ordering::SeqCst);
        (*t).posix.handle.store(0, Ordering::SeqCst);
        if handle != 0 {
            rt::sys::handle_close(handle);
        }
    } else {
        rt::sys::handle_close(handle);
        rt::tls::free_thread(t);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_detach(th: PthreadT) -> c_int {
    let _entry = crate::sig::enter();
    let t = th as *mut Tcb;
    // (the thread's stack is the kernel's to free; its TCB is freed by whoever comes second: see `exit_thread`)
    let old = (*t).posix.state.fetch_or(DETACHED, Ordering::SeqCst);
    if old & DETACHED != 0 {
        return EINVAL; // already detached (a second detach, or a thread made detached): nothing to do
    }
    if (*t).posix.main {
        // (its TCB lives as long as the process; it has a handle for a joiner only once it has ended)
        let h = (*t).posix.handle.swap(0, Ordering::SeqCst);
        if h != 0 {
            rt::sys::handle_close(h);
        }
        return 0;
    }
    rt::sys::handle_close(handle_of(t));
    if old & EXITED != 0 {
        rt::tls::free_thread(t);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_exit(ret: *mut c_void) -> ! {
    // (POSIX: the cleanup handlers that are pushed run, the newest first; no cancellation reaches them)
    crate::sig::me()
        .cancel
        .fetch_or(crate::cancel::DISABLED, Ordering::SeqCst);
    // (the streams the calls under this one hold are let go first: a cleanup handler may use them; `flockfile`'s stay)
    crate::file::leave_holds(0, u64::MAX);
    crate::cancel::run_cleanups();
    let t = tcb();
    // (in a `vfork` child the thread is its parent's: the child ends, as by `_exit`)
    {
        let _entry = crate::sig::enter();
        crate::spawn::vfork_child_exit(0);
    }
    if t.is_null() {
        crate::stdlib::exit(0);
    }
    exit_thread(t, ret)
}

/// The calling thread's kernel id (`tgkill`'s name for it).
#[no_mangle]
pub extern "C" fn gettid() -> c_int {
    let _entry = crate::sig::enter();
    my_tid() as c_int
}

#[no_mangle]
pub extern "C" fn pthread_self() -> PthreadT {
    tcb() as PthreadT
}

/// The handle to name or read the thread `t` by: 0 (the calling thread) for the caller's own thread, the thread object's handle for another joinable thread, and
/// `None` for a thread this process holds no handle to (the main thread when it is not the caller, a detached thread): `ESRCH`.
unsafe fn name_handle(t: *mut Tcb) -> Option<u64> {
    if t.is_null() {
        return None;
    }
    if t == tcb() {
        return Some(0);
    }
    if (*t).posix.main || (*t).posix.state.load(Ordering::SeqCst) & DETACHED != 0 {
        return None;
    }
    match (*t).posix.handle.load(Ordering::SeqCst) {
        0 => None,
        h => Some(h),
    }
}

/// `pthread_setname_np`: label thread `th` for a dump, `ps` or a debugger (OF6). **A label only (INVARIANTS NM1)**: the name is never compared, looked up or
/// relied on; it is not unique, and a program can set any name. `ERANGE` for a name over 32 bytes, `EINVAL` for one with a control character or that is not UTF-8,
/// `ESRCH` for a thread this process holds no handle to.
#[no_mangle]
pub unsafe extern "C" fn pthread_setname_np(th: PthreadT, name: *const c_char) -> c_int {
    if name.is_null() {
        return EINVAL;
    }
    let bytes = core::ffi::CStr::from_ptr(name).to_bytes();
    if bytes.len() > rt::abi::name::MAX_BYTES {
        return ERANGE;
    }
    let Some(h) = name_handle(th as *mut Tcb) else {
        return 3; // ESRCH
    };
    let st = rt::sys::object_set_name(h, bytes).status;
    if st == 0 {
        0
    } else if rt::abi::status::Status::from_code(st) == Some(rt::abi::status::Status::InvalidArgs) {
        EINVAL
    } else {
        3 // ESRCH: the thread is gone
    }
}

/// `pthread_getname_np`: copy thread `th`'s label, NUL-terminated, into `buf` (`ERANGE` if `len` is too small; the empty name is valid). **To print, never to
/// compare (NM1).**
#[no_mangle]
pub unsafe extern "C" fn pthread_getname_np(th: PthreadT, buf: *mut c_char, len: usize) -> c_int {
    let _entry = crate::sig::enter();
    if buf.is_null() {
        return EINVAL;
    }
    let Some(h) = name_handle(th as *mut Tcb) else {
        return 3; // ESRCH
    };
    let Ok(n) = rt::name::get(h) else {
        return 3; // ESRCH
    };
    let b = n.as_bytes();
    if b.len() + 1 > len {
        return ERANGE;
    }
    core::ptr::copy_nonoverlapping(b.as_ptr(), buf as *mut u8, b.len());
    *buf.add(b.len()) = 0;
    0
}

#[no_mangle]
pub extern "C" fn pthread_equal(a: PthreadT, b: PthreadT) -> c_int {
    c_int::from(a == b)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_init(a: *mut Attr) -> c_int {
    *a = Attr {
        stacksize: 0,
        detached: 0,
        inherit: 0,
        policy: 0,
        priority: 0,
        stackaddr: core::ptr::null_mut(),
    };
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setinheritsched(a: *mut Attr, inherit: c_int) -> c_int {
    if inherit != 0 && inherit != EXPLICIT_SCHED {
        return EINVAL;
    }
    (*a).inherit = inherit;
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_getinheritsched(
    a: *const Attr,
    inherit: *mut c_int,
) -> c_int {
    *inherit = (*a).inherit;
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setschedpolicy(a: *mut Attr, policy: c_int) -> c_int {
    if !(crate::sched::SCHED_OTHER..=crate::sched::SCHED_RR).contains(&policy) {
        return EINVAL;
    }
    (*a).policy = policy;
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_getschedpolicy(a: *const Attr, policy: *mut c_int) -> c_int {
    *policy = (*a).policy;
    0
}
/// The priority is checked against the object's policy, as glibc's: set the policy first.
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setschedparam(
    a: *mut Attr,
    param: *const crate::sched::SchedParam,
) -> c_int {
    let s = crate::sched::Sched {
        policy: (*a).policy,
        priority: (*param).sched_priority,
    };
    if let Err(e) = s.check() {
        return e;
    }
    (*a).priority = s.priority;
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_getschedparam(
    a: *const Attr,
    param: *mut crate::sched::SchedParam,
) -> c_int {
    (*param).sched_priority = (*a).priority;
    0
}
/// Every thread competes with every other on the machine: `PTHREAD_SCOPE_PROCESS` is `ENOTSUP`, as Linux's.
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setscope(_a: *mut Attr, scope: c_int) -> c_int {
    match scope {
        SCOPE_SYSTEM => 0,
        SCOPE_PROCESS => ENOTSUP,
        _ => EINVAL,
    }
}
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_getscope(_a: *const Attr, scope: *mut c_int) -> c_int {
    *scope = SCOPE_SYSTEM;
    0
}
#[no_mangle]
pub extern "C" fn pthread_attr_destroy(_a: *mut Attr) -> c_int {
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setstacksize(a: *mut Attr, size: usize) -> c_int {
    // (`PTHREAD_STACK_MIN`: with a stack of the program's, the thread starts `size` bytes above it)
    if size < 16 * 1024 {
        return EINVAL;
    }
    (*a).stacksize = size as u64;
    0
}
/// The `size` bytes at `addr` are the stack of a thread made with `a`: the program's, with no guard, and its to free once the thread
/// has been joined.
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setstack(
    a: *mut Attr,
    addr: *mut c_void,
    size: usize,
) -> c_int {
    if addr.is_null() || size < 16 * 1024 || (addr as usize).checked_add(size).is_none() {
        return EINVAL;
    }
    (*a).stackaddr = addr;
    (*a).stacksize = size as u64;
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_getstack(
    a: *const Attr,
    addr: *mut *mut c_void,
    size: *mut usize,
) -> c_int {
    *addr = (*a).stackaddr;
    *size = (*a).stacksize as usize;
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setdetachstate(a: *mut Attr, state: c_int) -> c_int {
    (*a).detached = state;
    0
}

// ---- mutexes ----

/// A mutex (`pthread_mutex_t`, 24 bytes: the header's `sizeof` test pins it). `kind` holds the type in bits 0 and 1 and the flags below.
///
/// Three kinds of lock word, by the flags:
/// * the default, **private** one: 0 free, 1 locked, 2 locked with sleepers (the futex of this process, the fast path of every program that makes no attribute);
/// * a **process-shared** one (`K_SHARED`): the same word, but every call on it names the futex by the VMO and the offset (`futex_flags::SHARED`), so the processes that map
///   the memory sleep and wake on one word;
/// * a **priority-inheritance** one (`K_PI`: `PTHREAD_PRIO_INHERIT`, and every **robust** mutex, `K_ROBUST`: OF4 made a robust mutex a PI futex whatever its protocol): the word
///   holds the owner's kernel thread id, which is what lets the kernel lend its priority and say that the owner died holding it (OD270).
#[repr(C)]
pub struct Mutex_ {
    /// A plain mutex's 0/1/2 word is the low 32 bits of this (a futex word is 32 bits; RISC-V is little-endian: `plain`); a priority-inheritance mutex's is the whole
    /// 64-bit PI lock word, 8-byte aligned as the kernel wants it (OD289): owner tid in bits 0-61, `OWNER_DIED` bit 62, `WAITERS` bit 63.
    pub(crate) state: AtomicU64,
    pub(crate) kind: AtomicU32,
    pub(crate) count: u32,
    pub(crate) owner: AtomicUsize,
}

/// The type: `PTHREAD_MUTEX_NORMAL` 0, `RECURSIVE` 1, `ERRORCHECK` 2.
const K_TYPE: u32 = 3;
/// `PTHREAD_PROCESS_SHARED`.
const K_SHARED: u32 = 4;
/// `PTHREAD_MUTEX_ROBUST`.
const K_ROBUST: u32 = 8;
/// A priority-inheritance futex word (`PTHREAD_PRIO_INHERIT`; a robust mutex is one too).
const K_PI: u32 = 16;
/// A robust mutex whose owner died: the next owner holds it and has not yet called `pthread_mutex_consistent`.
const K_INCONSISTENT: u32 = 0x100;
/// A robust mutex that was unlocked while inconsistent: no one can lock it again.
const K_NOTRECOVERABLE: u32 = 0x200;

/// The owner-died bit of a PI word (SCHED-SMP-SPEC 4.8): the kernel sets it, and refuses the lock, when the owner's thread or process ended holding it.
const OWNER_DIED: u64 = 1 << 62;
/// The owner bits of a PI word (a thread id fits them: the kernel's ids stop at 2^62 - 1).
const OWNER_MASK: u64 = (1 << 62) - 1;

const EOWNERDEAD: c_int = 130;
const ENOTRECOVERABLE: c_int = 131;

/// A plain (non-PI) mutex's futex word: the low half of its state word (a futex word is 32 bits).
unsafe fn plain<'a>(m: *mut Mutex_) -> &'a AtomicU32 {
    const _: () = assert!(cfg!(target_endian = "little"));
    // SAFETY: the state word is 8 bytes at an 8-aligned address, its low 32 bits are the first four (little-endian), and a mutex is a plain one or a PI one for good
    // (its kind is fixed at `pthread_mutex_init`), so nothing else treats these four bytes as another type.
    AtomicU32::from_ptr((*m).state.as_ptr().cast::<u32>())
}

/// The futex flags word a lock with these kind bits uses.
fn futex_flags_of(kind: u32) -> u64 {
    if kind & K_SHARED != 0 {
        rt::abi::futex_flags::SHARED
    } else {
        0
    }
}

/// Set once any wait has found that its memory cannot hold a shared futex (see `wait_on`): from then on a shared wake also wakes the private key.
static SHARED_REFUSED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// `futex_wait` for a word of a lock with these flags: the plain call for a private one (nothing about it changed), the extended one with the SHARED flag for a shared one.
/// A process-shared object may lie in any memory, and the kernel refuses (BAD_STATE) a shared futex in a mapping a write can replace the page of (a private or copy-on-write
/// mapping: every page of a process that has forked). Such an object can only be shared by the threads of one process, so the wait falls back to the private key, and wakes
/// (`wake_on`) then name both keys.
pub(crate) fn wait_on(w: &AtomicU32, expected: u32, deadline: u64, flags: u64) -> rt::Ret {
    wait_flags(w, expected, deadline, flags, 0)
}

/// `expect_wait` for a caller that can say the call failed: a word whose page the kernel could not make (NO_MEMORY, or QUOTA of the job: the one refusal a futex call
/// has left, which it makes before it queues anything) is the call's error, `ENOMEM`, and nothing else is looked at again.
pub(crate) fn wait_result(r: rt::Ret) -> Result<Status, c_int> {
    match r.status() {
        Some(Status::NoMemory) => Err(12),
        Some(Status::Quota) => Err(12), // (as the C library maps it everywhere: compat.rs)
        _ => Ok(expect_wait(r)),
    }
}

/// The status of a futex wait that a caller may look again on: woken, the word differed, interrupted, or the deadline passed. Any other answer is a
/// bug (NR10: no futex call is refused for memory, so there is no "try again" status left): loud in a debug build, an abort naming the status in a release build, never a spin.
pub(crate) fn expect_wait(r: rt::Ret) -> Status {
    match r.status() {
        Some(s @ (Status::Ok | Status::ShouldWait | Status::Interrupted | Status::TimedOut)) => s,
        other => {
            debug_assert!(
                false,
                "a futex wait answered the unexpected status {other:?}"
            );
            rt::println!(
                "##ABORT a futex wait answered the unexpected status {:?} (raw {})",
                other,
                r.status
            );
            rt::sys::exit(134)
        }
    }
}

/// `wait_on` with a bitset (`bits` 0: none). An interrupt is a signal's: its handlers run here, and the caller looks at its word again (a lock's wait
/// goes on, a condition wait may return).
pub(crate) fn wait_flags(
    w: &AtomicU32,
    expected: u32,
    deadline: u64,
    flags: u64,
    bits: u32,
) -> rt::Ret {
    let shared = flags & rt::abi::futex_flags::SHARED != 0;
    let bitset = if bits != 0 {
        rt::abi::futex_flags::BITSET
    } else {
        0
    };
    let poke = crate::sig::poke();
    let watch = crate::wallclock::watch(deadline);
    let until = watch.mono();
    let mut r = crate::sig::in_library_wait(|| {
        rt::sys::futex_wait_c(poke, w.as_ptr(), expected, until, flags | bitset, bits)
    });
    if shared && r.status() == Some(Status::BadState) {
        SHARED_REFUSED.store(true, Ordering::SeqCst);
        r = crate::sig::in_library_wait(|| {
            rt::sys::futex_wait_c(poke, w.as_ptr(), expected, until, bitset, bits)
        });
    }
    if r.status() == Some(Status::TimedOut) && !watch.reached() {
        r.status = Status::Interrupted.code(); // (the clock was set back meanwhile: the caller looks again)
    }
    drop(watch);
    heard(r)
}

/// Run the handlers a `thread_interrupt` that ended the wait `r` was for.
fn heard(r: rt::Ret) -> rt::Ret {
    if r.status() == Some(Status::Interrupted) {
        crate::sig::deliver();
    }
    r
}

/// `futex_wake` likewise.
pub(crate) fn wake_on(w: &AtomicU32, count: u32, flags: u64) {
    wake_flags(w, count, flags, 0);
}

/// `wake_on` with a bitset (`bits` 0: none).
pub(crate) fn wake_flags(w: &AtomicU32, count: u32, flags: u64, bits: u32) {
    wake_at(w.as_ptr(), count, flags, bits);
}

/// `wake_flags` by address alone, for a word whose memory may be gone already (a lock destroyed by the thread that took it next).
pub(crate) fn wake_at(w: *const u32, count: u32, flags: u64, bits: u32) {
    let bitset = if bits != 0 {
        rt::abi::futex_flags::BITSET
    } else {
        0
    };
    if flags == 0 && bits == 0 {
        rt::sys::futex_wake(w, count);
        return;
    }
    let r = rt::sys::futex_wake_ext(w, count, flags | bitset, bits);
    // (a sleeper that fell back to the private key: a waiter sets the flag before it sleeps, so a wake that reads it clear follows a change the waiter's own check saw)
    if flags & rt::abi::futex_flags::SHARED != 0
        && SHARED_REFUSED.load(Ordering::SeqCst)
        && (r.status != 0 || (r.a1 as u64) < u64::from(count))
    {
        rt::sys::futex_wake_ext(w, count, bitset, bits);
    }
}

/// The kernel's thread id of the calling thread: the owner a priority-inheritance word holds, and who owns a shared lock (a thread control block's address means nothing in another
/// process). Cached in the thread's control block (a fork child clears it: `forget_tid`).
pub fn my_tid() -> u64 {
    let t = tcb();
    if !t.is_null() {
        // SAFETY: a TCB made by this library lives until its thread is joined.
        let v = unsafe { (*t).posix.tid.load(Ordering::Relaxed) };
        if v != 0 {
            return v;
        }
    }
    let id = rt::sys::thread_record(0).map_or(0, |r| r.tid);
    if !t.is_null() && id != 0 {
        // SAFETY: as above.
        unsafe { (*t).posix.tid.store(id, Ordering::Relaxed) };
    }
    id
}

/// A fork child's thread has a new kernel thread id: the copy of the TCB holds its parent's.
pub fn forget_tid() {
    let t = tcb();
    if !t.is_null() {
        // SAFETY: a TCB made by this library lives until its thread is joined.
        unsafe { (*t).posix.tid.store(0, Ordering::Relaxed) };
    }
}

/// Who owns this lock: a kernel thread id for a shared or priority-inheritance one, the TCB's address for the rest.
fn owner_of_kind(kind: u32) -> usize {
    if kind & (K_SHARED | K_PI) != 0 {
        my_tid() as usize
    } else {
        owner_id()
    }
}

#[repr(C)]
pub struct MutexAttr {
    pub(crate) kind: u32,
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_init(a: *mut MutexAttr) -> c_int {
    (*a).kind = 0;
    0
}
#[no_mangle]
pub extern "C" fn pthread_mutexattr_destroy(_a: *mut MutexAttr) -> c_int {
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_settype(a: *mut MutexAttr, kind: c_int) -> c_int {
    if !(0..=2).contains(&kind) {
        return EINVAL;
    }
    (*a).kind = ((*a).kind & !K_TYPE) | kind as u32;
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_gettype(a: *const MutexAttr, kind: *mut c_int) -> c_int {
    *kind = ((*a).kind & K_TYPE) as c_int;
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_setpshared(a: *mut MutexAttr, shared: c_int) -> c_int {
    match shared {
        0 => (*a).kind &= !K_SHARED,
        1 => (*a).kind |= K_SHARED,
        _ => return EINVAL,
    }
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_getpshared(
    a: *const MutexAttr,
    shared: *mut c_int,
) -> c_int {
    *shared = c_int::from((*a).kind & K_SHARED != 0);
    0
}
/// `PTHREAD_MUTEX_STALLED` (0) or `PTHREAD_MUTEX_ROBUST` (1).
#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_setrobust(a: *mut MutexAttr, robust: c_int) -> c_int {
    match robust {
        0 => (*a).kind &= !K_ROBUST,
        1 => (*a).kind |= K_ROBUST,
        _ => return EINVAL,
    }
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_getrobust(
    a: *const MutexAttr,
    robust: *mut c_int,
) -> c_int {
    *robust = c_int::from((*a).kind & K_ROBUST != 0);
    0
}
/// `PTHREAD_PRIO_NONE` (0) or `PTHREAD_PRIO_INHERIT` (1): the mutex is a priority-inheritance futex. `PTHREAD_PRIO_PROTECT` (2, a ceiling) is `ENOTSUP`: the kernel lends
/// priority to the owner of a lock that is waited for (OD88) and has no ceiling.
#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_setprotocol(
    a: *mut MutexAttr,
    protocol: c_int,
) -> c_int {
    match protocol {
        0 => (*a).kind &= !K_PI,
        1 => (*a).kind |= K_PI,
        2 => return ENOTSUP,
        _ => return EINVAL,
    }
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_getprotocol(
    a: *const MutexAttr,
    protocol: *mut c_int,
) -> c_int {
    *protocol = c_int::from((*a).kind & K_PI != 0);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_init(m: *mut Mutex_, attr: *const MutexAttr) -> c_int {
    let mut kind = if attr.is_null() { 0 } else { (*attr).kind };
    if kind & K_ROBUST != 0 {
        kind |= K_PI; // (a robust mutex is a PI futex whatever its protocol, OF4)
    }
    (*m).state.store(0, Ordering::Relaxed);
    (*m).kind.store(kind, Ordering::Relaxed);
    (*m).count = 0;
    (*m).owner.store(0, Ordering::Relaxed);
    0
}
#[no_mangle]
pub extern "C" fn pthread_mutex_destroy(_m: *mut Mutex_) -> c_int {
    0
}

/// The slow part of a lock on the 0/1/2 word: announce a sleeper (2), sleep while it says 2; if the lock just became free we own it (as contended).
/// `false` only on a timeout.
/// `Err`: the kernel could not make the word's page (`wait_result`), and the lock is not taken.
fn lock_slow(w: &AtomicU32, deadline: u64, flags: u64) -> Result<bool, c_int> {
    loop {
        if w.swap(2, Ordering::Acquire) == 0 {
            return Ok(true);
        }
        if wait_result(wait_on(w, 2, deadline, flags))? == Status::TimedOut {
            return Ok(false);
        }
    }
}

fn lock_word(w: &AtomicU32, deadline: u64, flags: u64) -> Result<bool, c_int> {
    if w.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
    {
        return Ok(true);
    }
    lock_slow(w, deadline, flags)
}

/// How a lock call waits.
#[derive(Clone, Copy, PartialEq)]
enum Wait {
    /// Until the lock is free.
    Forever,
    /// Not at all (`pthread_mutex_trylock`: `EBUSY`).
    Never,
    /// Until this time in milliseconds (`pthread_mutex_timedlock`: `ETIMEDOUT`).
    Until(u64),
}

/// A lock of the library's own that lends a waiter's priority to the holder (a priority-inheritance word, as `PTHREAD_PRIO_INHERIT`'s).
/// Its holder and its waiters run no handler (`sync::taken`).
pub(crate) struct PiLock(core::cell::UnsafeCell<Mutex_>);
// SAFETY: the mutex is used only through the `pthread_mutex_*` calls, which are made for any thread.
unsafe impl Sync for PiLock {}

pub(crate) struct PiGuard(&'static PiLock);

impl PiLock {
    pub(crate) const fn new() -> PiLock {
        PiLock(core::cell::UnsafeCell::new(Mutex_ {
            state: AtomicU64::new(0),
            kind: AtomicU32::new(K_PI),
            count: 0,
            owner: AtomicUsize::new(0),
        }))
    }

    /// Or the `errno` (the kernel cannot make the word's page).
    pub(crate) fn lock(&'static self) -> Result<PiGuard, c_int> {
        crate::sync::taken();
        // SAFETY: the static mutex, initialised as a PI one.
        match unsafe { pthread_mutex_lock(self.0.get()) } {
            0 => Ok(PiGuard(self)),
            e => {
                crate::sync::given();
                Err(e)
            }
        }
    }
}

impl Drop for PiGuard {
    fn drop(&mut self) {
        // SAFETY: the static mutex, held by this thread.
        unsafe { pthread_mutex_unlock(self.0 .0.get()) };
        crate::sync::given();
    }
}

/// A stream's lock (`stdio`, T52): recursive, priority-inheriting and robust (a thread that ends holding it passes it on). It is **not** one
/// of the library's counted locks (`sync::taken`): handlers run while it is held, and use the stream. Every change of it is made with no
/// handler able to run in between (inside `sig::enter` or `sig::unseen`); recursion is told by the word, which changes hands at once.
pub(crate) struct StreamLock(core::cell::UnsafeCell<Mutex_>);
// SAFETY: the word is atomic, and `count` and `owner` are the holder's.
unsafe impl Sync for StreamLock {}

impl StreamLock {
    pub(crate) const fn new() -> StreamLock {
        StreamLock(core::cell::UnsafeCell::new(Mutex_ {
            state: AtomicU64::new(0),
            kind: AtomicU32::new(K_PI | K_ROBUST | 1),
            count: 0,
            owner: AtomicUsize::new(0),
        }))
    }

    #[inline]
    fn word(&self) -> &AtomicU64 {
        // SAFETY: an atomic, always shared.
        unsafe { &*core::ptr::addr_of!((*self.0.get()).state) }
    }

    /// The id the word names (0: free).
    pub(crate) fn owner(&self) -> u64 {
        self.word().load(Ordering::Relaxed) & OWNER_MASK
    }

    /// Whether the thread `tid` holds it.
    #[inline]
    pub(crate) fn mine(&self, tid: u64) -> bool {
        self.word().load(Ordering::Relaxed) & OWNER_MASK == tid
    }

    /// How often the calling thread holds it (0: it does not).
    ///
    /// # Safety
    /// Inside an entry, or with nothing else of this thread's running.
    pub(crate) unsafe fn takes(&self) -> u32 {
        let tid = my_tid();
        if tid == 0 || !self.mine(tid) {
            return 0;
        }
        // SAFETY: `count` is the holder's, which is this thread.
        unsafe { (*self.0.get()).count }
    }

    /// Take a free lock for a few words' work under `sig::unseen`: no count, no nested take.
    #[inline]
    pub(crate) fn try_free(&self, tid: u64) -> bool {
        self.word()
            .compare_exchange(0, tid, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// Undo [`try_free`](Self::try_free). False: threads wait, and [`hand_over`](Self::hand_over) is owed, inside an entry.
    #[inline]
    pub(crate) fn release_free(&self, tid: u64) -> bool {
        self.word()
            .compare_exchange(tid, 0, Ordering::Release, Ordering::Relaxed)
            .is_ok()
    }

    /// # Safety
    /// The caller holds the word, by [`try_free`](Self::try_free), and is inside an entry.
    pub(crate) unsafe fn hand_over(&self) {
        let m = self.0.get();
        // SAFETY: the lock is the caller's.
        unsafe { stream_release(m, my_tid()) }
    }

    /// Take it (again), waiting unless `wait` is false. Handlers run while it waits; the wait is no cancellation point. `EBUSY` (not
    /// waiting), `ENOMEM` (the kernel cannot make the word's page) or `EDEADLK` (the wait would close a cycle, or a chain too deep): nothing
    /// is taken.
    ///
    /// # Safety
    /// Inside an entry.
    pub(crate) unsafe fn lock(&self, wait: bool) -> Result<(), c_int> {
        let m = self.0.get();
        // SAFETY: `count` is the holder's, which is this thread.
        unsafe {
            let tid = my_tid();
            // (a free lock: the word is all that says who holds it, and `count` how often)
            if tid != 0 && self.try_free(tid) {
                (*m).count = 1;
                return Ok(());
            }
            if self.mine(tid) {
                (*m).count = (*m).count.saturating_add(1);
                return Ok(());
            }
            debug_assert!(
                !wait || !crate::sig::lock_held(),
                "a stream is waited for under a library lock"
            );
            match pi_lock(m, if wait { Wait::Forever } else { Wait::Never }) {
                0 => Ok(()),
                // (the owner ended holding it: the stream is as its last call left it, the library's own holds being let go at thread end)
                EOWNERDEAD => {
                    (*m).kind.fetch_and(!K_INCONSISTENT, Ordering::Relaxed);
                    Ok(())
                }
                EBUSY => Err(EBUSY),
                // (a handler run in the wait took it and returned holding it: one take more)
                EDEADLK if self.mine(my_tid()) => {
                    (*m).count = (*m).count.saturating_add(1);
                    Ok(())
                }
                EDEADLK | EINVAL => Err(EDEADLK),
                e => Err(e),
            }
        }
    }

    /// Take it, waiting, unless `give_up` says to stop: it is asked before each sleep, and whoever makes it true interrupts the sleep.
    /// False: gave up, nothing taken. The errors are [`lock`](Self::lock)'s.
    ///
    /// # Safety
    /// Inside an entry, by a thread that does not hold it.
    pub(crate) unsafe fn lock_unless(&self, give_up: impl Fn() -> bool) -> Result<bool, c_int> {
        let m = self.0.get();
        // SAFETY: the caller's.
        unsafe {
            match pi_lock_unless(m, Wait::Forever, Some(&give_up)) {
                0 => Ok(true),
                EOWNERDEAD => {
                    (*m).kind.fetch_and(!K_INCONSISTENT, Ordering::Relaxed);
                    Ok(true)
                }
                GAVE_UP => Ok(false),
                EDEADLK if self.mine(my_tid()) => {
                    (*m).count = (*m).count.saturating_add(1);
                    Ok(true)
                }
                EDEADLK | EINVAL => Err(EDEADLK),
                e => Err(e),
            }
        }
    }

    /// Give back one take; nothing if the calling thread does not hold it. `last` runs before the take that lets go of it does so.
    ///
    /// # Safety
    /// Inside an entry.
    pub(crate) unsafe fn unlock(&self, last: impl FnOnce()) {
        let m = self.0.get();
        let tid = my_tid();
        if !self.mine(tid) {
            return;
        }
        // SAFETY: held by this thread.
        unsafe {
            if (*m).count > 1 {
                (*m).count -= 1;
                return;
            }
            last();
            (*m).count = 0;
            if !self.release_free(tid) {
                stream_release(m, tid);
            }
        }
    }

    /// In a `fork` child: what the forking thread (`old`, its parent's id) held, the child's thread holds. A word that names a thread that
    /// had ended holding it stays, and is taken over as before.
    pub(crate) fn after_fork(&self, old: u64, new: u64) {
        if old != 0 && self.mine(old) {
            self.word().store(new, Ordering::Relaxed);
            // SAFETY: one thread.
            unsafe { (*self.0.get()).owner.store(new as usize, Ordering::Relaxed) };
        }
    }
}

/// A stream's hand-over never runs a handler in place: a call that is being left releases its streams where none may run (the restorer,
/// `file::leave_holds`). What is owed is looked for here and runs as the outermost entry is left.
unsafe fn stream_release(m: *mut Mutex_, tid: u64) {
    // SAFETY: the caller's.
    if unsafe { pi_hand_over(m, (*m).kind.load(Ordering::Relaxed), tid) } {
        crate::sig::owed();
    }
}

/// The lock of a priority-inheritance word (a robust mutex, or `PTHREAD_PRIO_INHERIT`): user mode takes a free word by compare-and-swap of 0 to the thread id; the kernel does the
/// rest. 0, or `EOWNERDEAD` (a robust mutex whose owner died: the caller holds it and must make it consistent), `ENOTRECOVERABLE`, `EBUSY`, `ETIMEDOUT`, `EDEADLK`.
unsafe fn pi_lock(m: *mut Mutex_, wait: Wait) -> c_int {
    // SAFETY: the caller's.
    unsafe { pi_lock_unless(m, wait, None) }
}

/// [`pi_lock_unless`] stopped because it was asked to.
const GAVE_UP: c_int = -1;

/// [`pi_lock`], which `give_up` may end: it is asked before each sleep.
unsafe fn pi_lock_unless(m: *mut Mutex_, wait: Wait, give_up: Option<&dyn Fn() -> bool>) -> c_int {
    let kind = (*m).kind.load(Ordering::Relaxed);
    if kind & K_NOTRECOVERABLE != 0 {
        return ENOTRECOVERABLE;
    }
    let flags = futex_flags_of(kind);
    let tid = my_tid();
    if tid == 0 || tid > OWNER_MASK {
        return EINVAL; // (cannot happen: the kernel's ids stop at 2^62 - 1, the word's 62 bits)
    }
    let w = &(*m).state;
    loop {
        // (read each time: a handler run in the wait may have forked, and the child has another id)
        let tid = my_tid();
        if w.compare_exchange(0, tid, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return pi_acquired(m, tid, false);
        }
        let deadline = match wait {
            Wait::Never => 0,
            Wait::Until(ms) => ms,
            Wait::Forever => u64::MAX,
        };
        if give_up.is_some_and(|g| g()) {
            return GAVE_UP;
        }
        let before = w.load(Ordering::SeqCst);
        // (through the cancellable stub: a signal posted since the thread last looked is not slept past)
        let watch = crate::wallclock::watch(deadline);
        let r = crate::sig::in_library_wait(|| {
            rt::sys::futex_lock_pi_c(crate::sig::poke(), w.as_ptr(), watch.mono(), flags)
        });
        let early = r.status() == Some(Status::TimedOut) && !watch.reached();
        drop(watch);
        if early {
            continue;
        }
        match r.status() {
            Some(Status::Ok) => return pi_acquired(m, tid, false),
            Some(Status::TimedOut) => {
                return if wait == Wait::Never {
                    EBUSY
                } else {
                    ETIMEDOUT
                }
            }
            Some(Status::BadState) => {
                // The kernel refuses a word whose owner died holding it (it has set the owner-died bit in it by now), and a lock that would wait for the caller itself.
                let v = w.load(Ordering::Relaxed);
                if v & OWNER_DIED != 0 {
                    if kind & K_ROBUST == 0 {
                        // (a lock that is not robust and whose owner died is held for good, as on any system; the call says so instead of sleeping for ever)
                        return ENOTRECOVERABLE;
                    }
                    // The owner died: the first thread to replace the word with its own id owns the lock (the others find a live owner and wait for it as for any
                    // lock). The state is kept in the mutex, not in the word, so that the kernel can queue waiters on it as on any lock.
                    if w.compare_exchange(v, tid, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                    {
                        return pi_acquired(m, tid, true);
                    }
                    continue;
                }
                // No owner-died bit: either the word moved on since the call began (an owner died with several waiters queued, and the first to wake has taken the word, or let go
                // of it again: look again), or it is the caller's own (a lock it would wait for itself: EDEADLK, or EBUSY for a try), or the kernel refuses the memory (a shared
                // PI futex in a private or copy-on-write mapping, which has no other process to share with: the call cannot be made good).
                if v != before {
                    continue;
                }
                if v & OWNER_MASK == tid {
                    return if wait == Wait::Never { EBUSY } else { EDEADLK };
                }
                return EINVAL;
            }
            // (a signal's interrupt: the handlers run, and the lock's wait goes on)
            Some(Status::Interrupted) => {
                crate::sig::deliver();
            }
            // (the kernel could not make the word's page: the call fails, and nothing was queued)
            Some(Status::NoMemory) => return 12,
            Some(Status::Quota) => return 12,
            _ => return EINVAL,
        }
    }
}

/// The caller now owns the PI word. A robust mutex that was left unrecoverable is let go and refused; one whose owner died is the caller's, inconsistent.
unsafe fn pi_acquired(m: *mut Mutex_, tid: u64, owner_died: bool) -> c_int {
    let kind = (*m).kind.load(Ordering::Relaxed);
    if kind & K_NOTRECOVERABLE != 0 {
        pi_release(m, kind, tid);
        return ENOTRECOVERABLE;
    }
    (*m).owner.store(tid as usize, Ordering::Relaxed);
    (*m).count = 1;
    if owner_died || kind & K_INCONSISTENT != 0 {
        (*m).kind.fetch_or(K_INCONSISTENT, Ordering::Relaxed);
        return EOWNERDEAD;
    }
    0
}

/// Let go of a PI word the caller owns: compare-and-swap of its id to 0, or the kernel's hand-over when waiters have marked it.
unsafe fn pi_release(m: *mut Mutex_, kind: u32, tid: u64) {
    if pi_hand_over(m, kind, tid) {
        crate::sig::deliver_as_left();
    }
}

/// [`pi_release`] without the delivery. True: a `thread_interrupt` came meanwhile, and the handlers are owed.
unsafe fn pi_hand_over(m: *mut Mutex_, kind: u32, tid: u64) -> bool {
    let w = &(*m).state;
    if w.compare_exchange(tid, 0, Ordering::Release, Ordering::Relaxed)
        .is_err()
    {
        // (INTERRUPTED: a `thread_interrupt` ended the call before it handed over, with nothing changed; the interrupt is taken, so the call is made again, or
        // the waiters are never woken; the handlers run once the lock has been handed over)
        let mut interrupted = crate::testhooks::at_hand_over();
        loop {
            let s = Status::from_code(
                rt::sys::futex_unlock_pi_flags(w.as_ptr(), futex_flags_of(kind)).status,
            );
            match s {
                Some(Status::Interrupted) => interrupted = true,
                // (the word's page could not be made: the lock is not handed over, and the caller has let go of its mutex already; there is no way back, and the waiters
                // would never be woken: the process ends naming the status)
                Some(Status::NoMemory) | Some(Status::Quota) => {
                    rt::println!("##ABORT futex_unlock_pi answered {:?}", s);
                    rt::sys::exit(134)
                }
                _ => break,
            }
        }
        return interrupted;
    }
    false
}

/// The lock calls' common body: `contended` is a lock taken to come back from a condition wait, which marks the word as having sleepers (a broadcast may have moved sleepers
/// onto it, `pthread_cond_broadcast`).
unsafe fn mutex_lock(m: *mut Mutex_, wait: Wait, contended: bool) -> c_int {
    let kind = (*m).kind.load(Ordering::Relaxed);
    let me = owner_of_kind(kind);
    if kind & K_TYPE != 0 && (*m).owner.load(Ordering::Relaxed) == me {
        if kind & K_TYPE == 1 {
            (*m).count += 1;
            return 0;
        }
        return if wait == Wait::Never { EBUSY } else { EDEADLK };
    }
    if kind & K_PI != 0 {
        return pi_lock(m, wait);
    }
    let flags = futex_flags_of(kind);
    let got = match wait {
        Wait::Never => Ok(plain(m)
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()),
        Wait::Forever if contended => lock_slow(plain(m), u64::MAX, flags),
        Wait::Forever => lock_word(plain(m), u64::MAX, flags),
        Wait::Until(ms) if contended => lock_slow(plain(m), ms, flags),
        Wait::Until(ms) => lock_word(plain(m), ms, flags),
    };
    let got = match got {
        Ok(g) => g,
        Err(e) => return e,
    };
    if !got {
        return if wait == Wait::Never {
            EBUSY
        } else {
            ETIMEDOUT
        };
    }
    (*m).owner.store(me, Ordering::Relaxed);
    (*m).count = 1;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_lock(m: *mut Mutex_) -> c_int {
    mutex_lock(m, Wait::Forever, false)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_trylock(m: *mut Mutex_) -> c_int {
    mutex_lock(m, Wait::Never, false)
}

/// Lock, giving up at the absolute `CLOCK_REALTIME` time `abs`.
#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_timedlock(m: *mut Mutex_, abs: *const Timespec) -> c_int {
    mutex_lock(m, Wait::Until(deadline_of(&*abs)), false)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_unlock(m: *mut Mutex_) -> c_int {
    let kind = (*m).kind.load(Ordering::Relaxed);
    let me = owner_of_kind(kind);
    let checked = kind & (K_TYPE | K_PI) != 0;
    if checked && (*m).owner.load(Ordering::Relaxed) != me {
        return EPERM;
    }
    if kind & K_TYPE == 1 && (*m).count > 1 {
        (*m).count -= 1;
        return 0;
    }
    (*m).owner.store(0, Ordering::Relaxed);
    (*m).count = 0;
    if kind & K_PI != 0 {
        // A robust mutex let go while inconsistent is lost: no later lock gets it (`ENOTRECOVERABLE`).
        if kind & K_INCONSISTENT != 0 {
            (*m).kind
                .fetch_xor(K_INCONSISTENT | K_NOTRECOVERABLE, Ordering::Relaxed);
        }
        pi_release(m, kind, me as u64);
        return 0;
    }
    if plain(m).swap(0, Ordering::Release) == 2 {
        wake_on(plain(m), 1, futex_flags_of(kind));
    }
    0
}

/// A robust mutex that `pthread_mutex_lock` gave to its caller with `EOWNERDEAD` is made usable again by the state it protects having been repaired.
#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_consistent(m: *mut Mutex_) -> c_int {
    let kind = (*m).kind.load(Ordering::Relaxed);
    if kind & K_ROBUST == 0 || kind & K_INCONSISTENT == 0 {
        return EINVAL;
    }
    if (*m).owner.load(Ordering::Relaxed) != owner_of_kind(kind) {
        return EPERM;
    }
    (*m).kind.fetch_and(!K_INCONSISTENT, Ordering::Relaxed);
    0
}

// ---- condition variables ----

/// A condition variable (`pthread_cond_t`, 16 bytes). A waiter sleeps on `seq`; a signal changes it and wakes one; a broadcast changes it, wakes one and **requeues the rest onto the
/// mutex's word** (`futex_requeue`), so that they do not all wake to fight for the lock the broadcaster still holds. `state`: bit 0 process-shared, bit 1 the mutex word below may
/// be requeued onto, bit 2 a destroy waits, bit 3 the clock of
/// timed waits is the monotonic one, the waiters counted from bit 8 (a signal or a broadcast with no waiter makes no call). `mutex`: the address of the lock word of the mutex the waiters hold
/// (for a shared condition variable the distance from the condition variable, valid in any process that maps both in one region).
#[repr(C)]
pub struct Cond {
    pub(crate) seq: AtomicU32,
    pub(crate) state: AtomicU32,
    pub(crate) mutex: AtomicUsize,
}

const C_SHARED: u32 = 1;
const C_REQUEUE: u32 = 2;
const C_DESTROY: u32 = 4;
/// The condition variable's timed waits are against `CLOCK_MONOTONIC` (`pthread_condattr_setclock`).
const C_MONOTONIC: u32 = 8;
const C_WAITER: u32 = 0x100;

/// `pthread_condattr_t`: bit 0 process-shared, bit 1 the monotonic clock.
const A_SHARED: c_int = 1;
const A_MONOTONIC: c_int = 2;

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_init(c: *mut Cond, attr: *const c_int) -> c_int {
    (*c).seq.store(0, Ordering::Relaxed);
    let attr = if attr.is_null() { 0 } else { *attr };
    let mut state = 0;
    if attr & A_SHARED != 0 {
        state |= C_SHARED;
    }
    if attr & A_MONOTONIC != 0 {
        state |= C_MONOTONIC;
    }
    (*c).state.store(state, Ordering::Relaxed);
    (*c).mutex.store(0, Ordering::Relaxed);
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_cond_destroy(c: *mut Cond) -> c_int {
    // The waiters a broadcast has woken (or moved onto the mutex) still touch the condition variable once as they leave, so a destroy that frees the memory waits for them.
    let state = (*c).state.fetch_or(C_DESTROY, Ordering::SeqCst) | C_DESTROY;
    let flags = cond_flags(state);
    loop {
        let s = (*c).state.load(Ordering::SeqCst);
        if s < C_WAITER {
            return 0;
        }
        if let Err(e) = wait_result(wait_on(&(*c).state, s, u64::MAX, flags)) {
            return e;
        }
    }
}
#[no_mangle]
pub unsafe extern "C" fn pthread_condattr_init(a: *mut c_int) -> c_int {
    *a = 0;
    0
}
#[no_mangle]
pub extern "C" fn pthread_condattr_destroy(_a: *mut c_int) -> c_int {
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_condattr_setpshared(a: *mut c_int, shared: c_int) -> c_int {
    match shared {
        0 | 1 => {
            *a = (*a & !A_SHARED) | shared;
            0
        }
        _ => EINVAL,
    }
}
#[no_mangle]
pub unsafe extern "C" fn pthread_condattr_getpshared(a: *const c_int, shared: *mut c_int) -> c_int {
    *shared = *a & A_SHARED;
    0
}

const CLOCK_REALTIME: c_int = 0;
const CLOCK_MONOTONIC: c_int = 1;

/// The clock of the timed waits: `CLOCK_REALTIME` (the default) or `CLOCK_MONOTONIC`; any other is EINVAL, as on Linux (a CPU-time clock too).
#[no_mangle]
pub unsafe extern "C" fn pthread_condattr_setclock(a: *mut c_int, clock: c_int) -> c_int {
    match clock {
        CLOCK_REALTIME => *a &= !A_MONOTONIC,
        CLOCK_MONOTONIC => *a |= A_MONOTONIC,
        _ => return EINVAL,
    }
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_condattr_getclock(a: *const c_int, clock: *mut c_int) -> c_int {
    *clock = if *a & A_MONOTONIC != 0 {
        CLOCK_MONOTONIC
    } else {
        CLOCK_REALTIME
    };
    0
}

fn cond_flags(state: u32) -> u64 {
    if state & C_SHARED != 0 {
        rt::abi::futex_flags::SHARED
    } else {
        0
    }
}

/// Whether the two addresses are in one mapping of the calling process: a shared condition variable and its mutex are found by their distance, which means the same words in every
/// process only when both lie in one region of the memory they share.
fn one_region(a: usize, b: usize) -> bool {
    let Some(me) = crate::compat::my_process() else {
        return false;
    };
    let mut rec = [0u64; 8];
    // (the cheap form: the layout only, the first two words, the base and the length)
    let r = rt::sys::process_map_info_raw(me, a as u64, rec.as_mut_ptr() as usize, 16);
    if r.status != 0 {
        return false;
    }
    let (base, len) = (rec[0] as usize, rec[1] as usize);
    base <= a && a < base + len && base <= b && b + 4 <= base + len
}

/// Remember the mutex the caller is about to give up, for a broadcast to requeue onto (only a private-futex mutex of the same sharing as the condition variable: a priority-inheritance
/// word's waiters are queued by the kernel's own unlock, which a plain requeue would bypass).
unsafe fn note_mutex(c: *mut Cond, m: *mut Mutex_, state: u32) {
    let kind = (*m).kind.load(Ordering::Relaxed);
    let word = plain(m).as_ptr() as usize;
    let same = (kind & K_SHARED != 0) == (state & C_SHARED != 0);
    if kind & K_PI != 0 || !same {
        if state & C_REQUEUE != 0 {
            (*c).state.fetch_and(!C_REQUEUE, Ordering::Relaxed);
        }
        return;
    }
    let stored = if state & C_SHARED != 0 {
        word.wrapping_sub(c as usize)
    } else {
        word
    };
    if state & C_REQUEUE != 0 && (*c).mutex.load(Ordering::Relaxed) == stored {
        return;
    }
    if state & C_SHARED != 0 && !one_region(c as usize, word) {
        (*c).state.fetch_and(!C_REQUEUE, Ordering::Relaxed);
        return;
    }
    (*c).mutex.store(stored, Ordering::Relaxed);
    (*c).state.fetch_or(C_REQUEUE, Ordering::SeqCst);
}

unsafe fn cond_wait(c: *mut Cond, m: *mut Mutex_, deadline: u64) -> c_int {
    let kind = (*m).kind.load(Ordering::Relaxed);
    if kind & (K_TYPE | K_PI) != 0 && (*m).owner.load(Ordering::Relaxed) != owner_of_kind(kind) {
        return EPERM; // (the caller does not hold it)
    }
    let state = (*c).state.fetch_add(C_WAITER, Ordering::SeqCst) + C_WAITER;
    let seq = (*c).seq.load(Ordering::SeqCst);
    note_mutex(c, m, state);
    // release the mutex completely (a recursive one is released to depth 0 and restored after)
    let depth = (*m).count;
    (*m).count = 1;
    pthread_mutex_unlock(m);
    crate::cancel::mark_point();
    let flags = cond_flags(state);
    // (a cancellation that is there already is not slept past: the word is looked at by the stub)
    let r = if crate::cancel::interrupts() {
        rt::Ret {
            status: 0,
            a1: 0,
            a2: 0,
            a3: 0,
        }
    } else {
        wait_on(&(*c).seq, seq, deadline, flags)
    };
    // (POSIX: a cancelled wait takes no signal of the condition variable, so what may have woken it wakes another; the mutex is held again
    // before the cleanup handlers run)
    if crate::cancel::interrupts() {
        pthread_cond_signal(c);
    }
    // (the last touch of the condition variable: a destroy that waits for the count to go (`pthread_cond_destroy`) is woken by it)
    let old = (*c).state.fetch_sub(C_WAITER, Ordering::SeqCst);
    if old & C_DESTROY != 0 && old - C_WAITER < C_WAITER {
        wake_on(&(*c).state, u32::MAX, flags);
    }
    // (a sleeper a broadcast moved onto the mutex's word is woken by an unlock, which wakes one only if the word says there are sleepers: so the lock comes back marked as one)
    let rc = mutex_lock(m, Wait::Forever, true);
    if rc == 12 {
        // (the kernel could not make the mutex word's page: `cond_wait` returns with the mutex held or not at all, and the lock is not ours: the process ends naming it)
        rt::println!("##ABORT pthread_cond_wait could not take its mutex again: the word's page could not be made");
        rt::sys::exit(134)
    }
    (*m).count = depth.max(1);
    let rc = if rc == 0 && matches!(r.status(), Some(Status::NoMemory) | Some(Status::Quota)) {
        12 // (the wait on the sequence word could not be made: the mutex is held again, and the call says so)
    } else {
        rc
    };
    if rc != 0 {
        rc // (EOWNERDEAD: the caller holds the mutex, and has to make it consistent)
    } else if r.status() == Some(Status::TimedOut) {
        ETIMEDOUT
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_wait(c: *mut Cond, m: *mut Mutex_) -> c_int {
    let _point = crate::cancel::point();
    cond_wait(c, m, u64::MAX)
}

#[repr(C)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: c_long,
}

/// An absolute `CLOCK_REALTIME` time as a deadline of the library's waits: milliseconds of wall time, tagged (`wallclock::REAL`); the places that
/// sleep turn it into a monotonic one (`wallclock::watch`).
fn deadline_of(ts: &Timespec) -> u64 {
    crate::wallclock::real_deadline(ts.tv_sec, ts.tv_nsec)
}

/// An absolute `CLOCK_MONOTONIC` time as a deadline of the library's waits: untagged milliseconds of the monotonic clock (rounded up; never the
/// value that means no deadline, and never one with the wall-clock tag).
fn monotonic_deadline_of(ts: &Timespec) -> u64 {
    let ms = ts
        .tv_sec
        .saturating_mul(1000)
        .saturating_add((ts.tv_nsec as i64 + 999_999) / 1_000_000)
        .clamp(1, i64::MAX);
    ms as u64
}

/// `deadline_of` for the C library's other modules (semaphores, barriers, read-write locks): the caller's `timespec` pointer.
pub(crate) unsafe fn deadline_of_ptr(ts: *const Timespec) -> u64 {
    deadline_of(&*ts)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_timedwait(
    c: *mut Cond,
    m: *mut Mutex_,
    abs: *const Timespec,
) -> c_int {
    let _point = crate::cancel::point();
    let abs = &*abs;
    if !(0..1_000_000_000).contains(&abs.tv_nsec) {
        return EINVAL; // (as glibc: refused with the mutex still held)
    }
    let deadline = if (*c).state.load(Ordering::Relaxed) & C_MONOTONIC != 0 {
        monotonic_deadline_of(abs)
    } else {
        deadline_of(abs)
    };
    cond_wait(c, m, deadline)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_signal(c: *mut Cond) -> c_int {
    (*c).seq.fetch_add(1, Ordering::SeqCst);
    let state = (*c).state.load(Ordering::SeqCst);
    if state >= C_WAITER {
        wake_on(&(*c).seq, 1, cond_flags(state));
    }
    0
}

/// Wake every waiter: one is woken and the rest are moved to the mutex's word (`futex_requeue`, with the SHARED flag for a shared condition variable), and each wakes in turn as the
/// one before it unlocks. A waiter whose mutex cannot be a requeue target (a priority-inheritance one, one of another sharing than the condition variable, or one the two do
/// not share a region with), a requeue that finds the word changed, or one that reaches fewer than are counted as waiting, wake everyone.
#[no_mangle]
pub unsafe extern "C" fn pthread_cond_broadcast(c: *mut Cond) -> c_int {
    let new = (*c).seq.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    let state = (*c).state.load(Ordering::SeqCst);
    if state < C_WAITER {
        return 0;
    }
    let flags = cond_flags(state);
    if state & C_REQUEUE != 0 {
        let stored = (*c).mutex.load(Ordering::Relaxed);
        let word = if flags != 0 {
            (c as usize).wrapping_add(stored)
        } else {
            stored
        };
        if flags == 0 || one_region(c as usize, word) {
            let r = rt::sys::futex_requeue(
                (*c).seq.as_ptr(),
                word as *const u32,
                1,
                u32::MAX,
                new,
                flags,
            );
            // (sleepers moved, whatever the status: a call that ran out of memory part way has moved some, and they are on the word now; a call that moved none must not touch the
            // word, which its mutex may no longer own)
            if r.a2 > 0 {
                // SAFETY: the word of a mutex that sleepers are queued on, which exists while they wait.
                mark_contended(&*(word as *const AtomicU32), flags);
            }
            // (a kernel short of memory moves fewer than there are and still answers OK: the waiters counted after the change of `seq` are all who can
            // be left on it, and one that is woken or moved by no count here is woken below)
            if r.status == 0 && r.a1 + r.a2 >= (state / C_WAITER) as usize {
                return 0;
            }
        }
    }
    wake_on(&(*c).seq, u32::MAX, flags);
    0
}

/// After a requeue the sleepers are on the mutex's word, and only an unlock that finds it at 2 wakes one: a word that says "locked" is made to say "locked, with sleepers", and one that
/// is free (the broadcaster did not hold the mutex, and it was let go before the requeue) wakes one sleeper, which takes the lock as contended and wakes the next as it lets go.
fn mark_contended(w: &AtomicU32, flags: u64) {
    loop {
        match w.load(Ordering::SeqCst) {
            0 => {
                wake_on(w, 1, flags);
                return;
            }
            1 => {
                if w.compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return;
                }
            }
            _ => return,
        }
    }
}

// ---- once and keys ----

#[no_mangle]
pub unsafe extern "C" fn pthread_once(once: *mut AtomicU32, f: extern "C" fn()) -> c_int {
    loop {
        match (*once).compare_exchange(0, 1, Ordering::Acquire, Ordering::Acquire) {
            Ok(_) => {
                f();
                (*once).store(2, Ordering::Release);
                rt::sys::futex_wake((*once).as_ptr(), u32::MAX);
                return 0;
            }
            Err(2) => return 0,
            Err(_) => {
                // (POSIX gives `pthread_once` no error to return, and a caller that ignores one would carry on before `f` had run: a wait the
                // kernel refused for want of the word's page ends the process naming the status, `expect_wait`)
                expect_wait(wait_on(&*once, 1, u64::MAX, 0));
            }
        }
    }
}

/// The keys made, as an id allocator behind one mutex taken only by `pthread_key_create` and `_delete` (never on a per-call path of
/// `setspecific` or `getspecific`).
static KEY_USED: Mutex<fdtable::Ids> = Mutex::new(fdtable::Ids::new());
/// The destructors of the keys, by key: a tree of four levels of 256, made as keys are (under `KEY_USED`'s lock) and never freed, so that a
/// thread that ends reads its keys' destructors with no lock (0: none).
static KEY_DTORS: Level = [const { AtomicUsize::new(0) }; 256];
/// The generations of the keys past the inline ones, in a tree of the same shape, made as the keys are.
static MORE_GENERATIONS: Level = [const { AtomicUsize::new(0) }; 256];
/// The generations of the first keys: how many times each has been deleted (under `KEY_USED`; read with no lock).
static GENERATIONS: [AtomicUsize; KEYS] = [const { AtomicUsize::new(0) }; KEYS];
type Level = [AtomicUsize; 256];

/// The generation of `key` now: a value set under an earlier one is the deleted key's, which the key made again with its number does not show.
#[inline(always)]
fn generation(key: usize) -> u32 {
    match GENERATIONS.get(key) {
        Some(g) => g.load(Ordering::Relaxed) as u32,
        None => key_slot(&MORE_GENERATIONS, key as u32, false)
            .map_or(0, |g| g.load(Ordering::Relaxed) as u32),
    }
}

/// The word of `key` in the tree at `root`. With `make` the levels on the way are made; `None`: there is none, or no memory for it.
fn key_slot(root: &'static Level, key: u32, make: bool) -> Option<&'static AtomicUsize> {
    let [a, b, c, d] = key.to_be_bytes();
    let mut at = root;
    for i in [a, b, c] {
        let slot = &at[i as usize];
        let mut next = slot.load(Ordering::Acquire);
        if next == 0 {
            if !make {
                return None;
            }
            let layout = core::alloc::Layout::new::<Level>();
            // SAFETY: the layout has a size; zeroed memory is a level of empty words.
            next = unsafe { alloc::alloc::alloc_zeroed(layout) } as usize;
            if next == 0 {
                return None;
            }
            // (one maker at a time: the caller holds `KEY_USED`)
            slot.store(next, Ordering::Release);
        }
        // SAFETY: a level, made above by this call or an earlier one, and never freed.
        at = unsafe { &*(next as *const Level) };
    }
    Some(&at[d as usize])
}
/// `PTHREAD_DESTRUCTOR_ITERATIONS`.
const DESTRUCTOR_ROUNDS: usize = 4;

/// The ending thread's values are given to their keys' destructors (T52), again while a destructor leaves some, four times at most. No lock is
/// held while one runs.
unsafe fn destroy_specifics(t: *mut Tcb) {
    for _ in 0..DESTRUCTOR_ROUNDS {
        let mut ran = false;
        let mut key = 0;
        loop {
            let more = &mut *core::ptr::addr_of_mut!((*t).posix.more);
            if key >= KEYS + more.len() {
                break;
            }
            let (slot, made) = if key < KEYS {
                (&mut (*t).posix.keys[key], (*t).posix.generations[key])
            } else {
                let (v, g) = &mut more[key - KEYS];
                (v, *g)
            };
            let value = *slot;
            if !value.is_null() {
                // (the destructor first, then the generation: a key made again meanwhile has raised it before its destructor is seen)
                let dtor = key_slot(&KEY_DTORS, key as u32, false)
                    .map(|d| d.load(Ordering::Acquire))
                    .filter(|&d| d != 0 && made == generation(key));
                if let Some(d) = dtor {
                    *slot = core::ptr::null_mut();
                    // SAFETY: the function the program registered with `pthread_key_create`.
                    let d: extern "C" fn(*mut c_void) = core::mem::transmute(d);
                    d(value);
                    ran = true;
                }
            }
            key += 1;
        }
        if !ran {
            return;
        }
    }
}
/// One past the highest key ever made: what `pthread_setspecific` checks a key past the inline ones against, with no lock (CONCURRENCY.md).
static KEYS_MADE: AtomicU32 = AtomicU32::new(0);

#[no_mangle]
pub unsafe extern "C" fn pthread_key_create(key: *mut u32, destructor: *const c_void) -> c_int {
    let _entry = crate::sig::enter();
    // no count (OD406): the lowest freed key or a new one; refused (EAGAIN, POSIX's code) only when memory is
    let i = {
        let mut ids = KEY_USED.lock();
        let Some(i) = ids.take() else {
            return EAGAIN;
        };
        KEYS_MADE.store(ids.issued(), Ordering::Release);
        let made = i as usize >= KEYS && key_slot(&MORE_GENERATIONS, i, true).is_none();
        let slot = key_slot(&KEY_DTORS, i, !destructor.is_null());
        if made || (slot.is_none() && !destructor.is_null()) {
            ids.give(i);
            return EAGAIN;
        }
        if let Some(d) = slot {
            d.store(destructor as usize, Ordering::Release);
        }
        i
    };
    *key = i;
    0
}

#[no_mangle]
pub extern "C" fn pthread_key_delete(key: u32) -> c_int {
    let _entry = crate::sig::enter();
    let mut ids = KEY_USED.lock();
    if let Some(d) = key_slot(&KEY_DTORS, key, false) {
        d.store(0, Ordering::Release);
    }
    if !ids.give(key) {
        return EINVAL;
    }
    // (no thread's value of this key is one of the next key of its number)
    let slot = GENERATIONS
        .get(key as usize)
        .or_else(|| key_slot(&MORE_GENERATIONS, key, false));
    if let Some(g) = slot {
        g.fetch_add(1, Ordering::Relaxed);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_setspecific(key: u32, value: *const c_void) -> c_int {
    let _entry = crate::sig::enter();
    let t = tcb();
    if t.is_null() {
        return EINVAL;
    }
    let i = key as usize;
    if i < KEYS {
        (*t).posix.keys[i] = value as *mut c_void;
        (*t).posix.generations[i] = generation(i);
        return 0;
    }
    // (a key never made is refused before anything grows)
    if key >= KEYS_MADE.load(Ordering::Acquire) {
        return EINVAL;
    }
    let more = &mut *core::ptr::addr_of_mut!((*t).posix.more);
    let at = i - KEYS;
    if more.len() <= at && more.try_resize(at + 1, (core::ptr::null_mut(), 0)).is_err() {
        return ENOMEM;
    }
    more[at] = (value as *mut c_void, generation(i));
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_getspecific(key: u32) -> *mut c_void {
    let t = tcb();
    if t.is_null() {
        return core::ptr::null_mut();
    }
    let i = key as usize;
    let (value, made) = if i < KEYS {
        ((*t).posix.keys[i], (*t).posix.generations[i])
    } else {
        let more = &*core::ptr::addr_of!((*t).posix.more);
        match more.get(i - KEYS) {
            Some(&v) => v,
            None => return core::ptr::null_mut(),
        }
    };
    if value.is_null() || made == generation(i) {
        value
    } else {
        core::ptr::null_mut()
    }
}

// ---- time and scheduling helpers ----

/// `prctl`'s options this library has (Linux's numbers): the calling thread's timer slack (T363, VID6).
const PR_SET_TIMERSLACK: c_int = 29;
const PR_GET_TIMERSLACK: c_int = 30;

/// `prctl(PR_SET_TIMERSLACK, ns)` sets the calling thread's timer slack, in nanoseconds with no maximum (as Linux's); a sleep or a timer wait of the thread may be
/// late by up to it so that nearby wakes share one interrupt. 0 sets the slack the thread was made with (its creator's, 50 us for a thread the kernel made); a thread in the
/// real-time band sleeps with none whatever it has set. `prctl(PR_GET_TIMERSLACK)` returns it (as a `long`, so a slack over 2 s is not cut to an `int` as Linux's is).
/// Any other option is `EINVAL`. The arguments are the registers a variadic call passes them in.
#[no_mangle]
pub extern "C" fn prctl(option: c_int, arg2: u64, _arg3: u64, _arg4: u64, _arg5: u64) -> c_long {
    match option {
        PR_SET_TIMERSLACK => {
            let r = rt::sys::thread_set_slack(0, arg2);
            if r.status == 0 {
                return 0;
            }
            crate::errno::set(if r.status == -4 {
                EINVAL
            } else {
                crate::fd::errno_of(r.status)
            });
            -1
        }
        PR_GET_TIMERSLACK => {
            let r = rt::sys::thread_slack(0);
            if r.status == 0 {
                return r.a1 as c_long;
            }
            crate::errno::set(crate::fd::errno_of(r.status));
            -1
        }
        _ => {
            crate::errno::set(EINVAL);
            -1
        }
    }
}

#[no_mangle]
pub extern "C" fn sched_yield() -> c_int {
    rt::sys::thread_yield();
    0
}

#[no_mangle]
pub unsafe extern "C" fn clock_gettime(clock: c_int, ts: *mut Timespec) -> c_int {
    // (CLOCK_REALTIME is the clock page and the monotonic clock: no system call, SGN5)
    let Some(ns) = crate::ptimer::clock_now(clock) else {
        crate::errno::set(22);
        return -1;
    };
    (*ts).tv_sec = (ns / 1_000_000_000) as i64;
    (*ts).tv_nsec = (ns % 1_000_000_000) as c_long;
    0
}

/// Sleep until `deadline` (ms): the milliseconds left if a signal's handler ran first (`errno` `EINTR`) or the sleep could not be
/// made (`ENOMEM`), else 0.
fn sleep_until(deadline: u64) -> u64 {
    match crate::sig::wait_any(&[], deadline, false) {
        crate::sig::Wait::Interrupted => {
            crate::errno::set(4); // EINTR
            deadline.saturating_sub(rt::sys::clock_get())
        }
        crate::sig::Wait::NoRoom => {
            crate::errno::set(12);
            deadline.saturating_sub(rt::sys::clock_get()).max(1)
        }
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn nanosleep(req: *const Timespec, rem: *mut Timespec) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if (*req).tv_sec < 0 || !(0..1_000_000_000).contains(&(*req).tv_nsec) {
        crate::errno::set(22); // EINVAL
        return -1;
    }
    let ms = (*req)
        .tv_sec
        .saturating_mul(1000)
        .saturating_add(((*req).tv_nsec + 999_999) / 1_000_000);
    let left = if ms > 0 {
        sleep_until(rt::sys::clock_get() + ms as u64 + 1) // (+1: `clock_get` floors, so the sleep is never short)
    } else {
        0
    };
    if !rem.is_null() {
        (*rem).tv_sec = (left / 1000) as i64;
        (*rem).tv_nsec = ((left % 1000) * 1_000_000) as c_long;
    }
    if left > 0 {
        return -1;
    }
    0
}

#[no_mangle]
pub extern "C" fn sleep(s: u32) -> u32 {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    sleep_until(rt::sys::clock_get() + u64::from(s) * 1000 + 1).div_ceil(1000) as u32
}

#[no_mangle]
pub extern "C" fn usleep(us: u32) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if sleep_until(rt::sys::clock_get() + u64::from(us).div_ceil(1000) + 1) > 0 {
        return -1;
    }
    0
}

/// Note where the calling thread's own stack is: its mapping is looked up when first needed (`words.rs`).
pub(crate) fn note_stack() {
    let here = 0u8;
    let me = crate::sig::me();
    // (a stack the program gave has its bounds already)
    if me.own_hi.load(Ordering::Acquire) == 0 {
        me.own_lo
            .store(core::ptr::addr_of!(here) as usize, Ordering::Relaxed);
    }
}
