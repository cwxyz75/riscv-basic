//! The signal thread (SGN3, SGN4): the library's own thread that delivers a signal to a thread wherever it runs, on a frame of Linux's layout
//! (`sigframe`), and puts the state back when the handler returns: a fault's to the thread that faulted, any other to a thread stopped at its
//! return to user code. Only a program that asks for it has one.
//!
//! It owns a port, an event, a stack and one **save area** for each thread. It **never touches a target's stack** (OD454): it writes a
//! frame into the area and points the thread at [`__os_sigstub`], which copies it to the stack and calls the handler; the handler's return goes to
//! [`__os_sigreturn`], which copies it back, signals the event and sleeps. So a stack that cannot be written, or whose pager never answers, stops
//! that thread alone, and the signal thread waits for no one thread: every wait of its is on its port.
//!
//! **A delivery needs no kernel memory** (WN8): the save area, the handle and the binding that reports the thread's stop are made with the thread
//! (or when this thread starts), and what the watchdog and a handler's return ask of it is said with a word in the area and `object_signal`.
//!
//! Its timers' and the wall clock's work is `ptimer`'s and `sig::stepped`; a `SIGEV_THREAD` expiry only wakes the notifier, a thread of the
//! library's that makes the program's thread.
//!
//! It takes no lock but the action table's and uses no heap. It blocks every signal. A thread is stopped only at its return to user code
//! (`abi::suspend_flags::AT_USER`), never in a call.
//!
//! **The watchdog**, a second thread with a port of its own, takes no lock at all. It resolves every stop a sender asked for: a thread inside
//! the library is resumed (it delivers as it leaves), one that runs the program's code is handed to the signal thread, which may then take the
//! table's lock: whoever holds that lock is inside the library, and so is resumed here. A thread's stop is reported
//! by a binding made with its area and armed by each sender, so that asking makes nothing (T417); the area carries the stop's word and a
//! generation, and is never unmapped, so that a late report is seen for what it is. It also waits for the signal thread's SUSPENDED signal
//! and, on a fault of that thread's (which would wait on the exception channel it reads itself), ends the process with a line on the standard
//! error that names the fault.

use core::ffi::{c_int, c_void};
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use rt::abi::arch::fault;
use rt::abi::signals as sg;
use rt::abi::thread_state as ts;
use rt::sys;
use rt::tls::{SignalState, Tcb};

use crate::errno;
use crate::sig::SA_ONSTACK;
use crate::sync::Mutex;

const PAGE: usize = 4096;
const WATCH_STACK: usize = 16 * 1024;
const STACK: usize = 64 * 1024;
/// The area's header: the frame follows it.
const HEADER: usize = 64;

/// The key of the exception channel's binding (every other binding's key is an area's address).
const KEY_EXC: u64 = 1;
/// The key of the shell's signal channel's binding.
const KEY_CHAN: u64 = 3;
const OP_CRASH: u64 = 3;
/// Test hook (WN8): the signal thread, or with `payload[1]` the watchdog, has every allocation of the kernel's for it refused from now on.
const OP_REFUSE: u64 = 5;
/// Test hook: the word [`__os_test_refuse_library_thread`] waits on.
static REFUSING: AtomicU32 = AtomicU32::new(0);
/// The clock page's generation when the signal thread started, or at the last step it acted on.
static STEPPED: AtomicU64 = AtomicU64::new(0);
/// The key of the wall clock's step event (an area's address has bit 62 clear, and a timer's key has bit 63).
const KEY_STEP: u64 = 1 << 62;
/// On the watchdog's port: the signal thread stopped.
const KEY_CRASH: u64 = 1;
/// On the watchdog's port: a thread's stop, the address of its area with this bit, and the area's generation above it ([`stop_key`]).
const KEY_STOP: u64 = 4;
/// The key of [`EVENT`]'s binding: an area asks for something.
const KEY_ASK: u64 = 5;
/// The bit of [`EVENT`] a thread that asks asserts (the binding is edge-triggered: it is not cleared).
const ASKED: u32 = 1 << 24;
/// [`Area::wait`] while the restorer sleeps.
const WAITING: u32 = 1;

static PORT: AtomicU64 = AtomicU64::new(0);
static THREAD: AtomicU64 = AtomicU64::new(0);
static TID: AtomicU64 = AtomicU64::new(0);
static WATCH: AtomicU64 = AtomicU64::new(0);
static WATCH_PORT: AtomicU64 = AtomicU64::new(0);
static CHANNEL: AtomicU64 = AtomicU64::new(0);
/// The exception channel `unreadable` closed, for a `fork` child to close its copy (a handle value is not reused).
static RETIRED: AtomicU64 = AtomicU64::new(0);
static EVENT: AtomicU64 = AtomicU64::new(0);
static BLOCK: AtomicUsize = AtomicUsize::new(0);
static WATCH_BLOCK: AtomicUsize = AtomicUsize::new(0);
/// The timers' notifier (`ptimer`): its block, and its stack's mapping (a guard page under it).
static NOTE_BLOCK: AtomicUsize = AtomicUsize::new(0);
static NOTE_MEM: AtomicUsize = AtomicUsize::new(0);
/// The one mapping of the two stacks and the vector scratch.
static MEM: AtomicUsize = AtomicUsize::new(0);
static MEM_LEN: AtomicUsize = AtomicUsize::new(0);
static SCRATCH: AtomicUsize = AtomicUsize::new(0);
/// The areas, as a list; changed under the table's lock alone (so that `fork`, which holds it, finds it still).
static AREAS: AtomicUsize = AtomicUsize::new(0);
/// Serialises the threads that start it.
static START: Mutex<()> = Mutex::new(());

#[repr(C)]
struct Area {
    next: usize,
    prev: usize,
    /// The bytes mapped.
    len: usize,
    target: *const SignalState,
    /// A handle to the target (MANAGE, WAIT).
    thread: AtomicU64,
    /// The frame is on its way: from the signal thread's write until the stub has copied it, and from the restorer's start until the state is back.
    busy: AtomicU32,
    wait: AtomicU32,
    /// How many stops the watchdog left for the signal thread to deliver at (each holds a count of the thread's).
    deliver: AtomicU32,
    /// The signal thread asked the thread, which is in its restorer, to stop (it alone reads and writes this).
    expect: AtomicU32,
    /// The stop a sender asked for, with the area's generation (`waitcore::sigpoke`). In the area and not the thread's block: the watchdog
    /// reads it of a report that may be old, and **an area is never unmapped**, only used again for another thread.
    stop: AtomicU64,
}

/// The areas of ended threads, linked by `next` (changed under the table's lock).
static FREE: AtomicUsize = AtomicUsize::new(0);

const _: () = assert!(core::mem::size_of::<Area>() <= HEADER);

/// The bytes of a vector register on this machine.
pub(crate) fn vlenb() -> usize {
    let n: usize;
    // SAFETY: a read of a CSR user code may read (RVA23 has the vector unit).
    unsafe { core::arch::asm!("csrr {}, vlenb", out(reg) n, options(nomem, nostack)) };
    n
}

/// # Safety
/// `area` is a live area.
unsafe fn frame_of<'a>(area: *mut Area) -> &'a mut [u8] {
    // SAFETY: the area is at least the header and a frame; the protocol (`busy`, `wait`) gives the frame one user at a time.
    unsafe {
        core::slice::from_raw_parts_mut(
            area.cast::<u8>().add(HEADER),
            sigframe::frame_size(vlenb()),
        )
    }
}

pub(crate) fn running() -> bool {
    PORT.load(Ordering::Acquire) != 0
}

/// A thread of the program has had a real-time policy.
static REALTIME: AtomicBool = AtomicBool::new(false);
/// The handle of the timers' notifier (0: none).
static NOTE_THREAD: AtomicU64 = AtomicU64::new(0);
/// The highest level of the normal band.
const NORMAL_TOP: u8 = 31;

// Once a program uses a real-time policy, the signal thread, the watchdog and the timers' notifier run at the top of the normal band, and are
// never real-time themselves. The kernel's throttle gives that band its share of a hart however busy the real-time band is, and a real-time
// thread demoted for its job's budget takes turns with its equals there, so they are never starved. A real-time level of their own would have
// to stay above every program thread through concurrent raises and the job's limit, and one below a FIFO thread never runs.

/// A thread of the program is about to be given a real-time priority (`sched.rs`): the library's threads move first, for that thread may preempt
/// this one the moment it is raised. Every raise moves them all: a move that was refused, or undone by the job's maximum going down, is so made
/// again, and two raisers move them to the same place.
pub(crate) fn before_realtime() {
    REALTIME.store(true, Ordering::SeqCst);
    for h in [&THREAD, &WATCH, &NOTE_THREAD] {
        to_normal(h.load(Ordering::SeqCst));
    }
}

/// A service thread (its handle stored), which has its maker's priority: with real time in use, it goes to the top of the normal band.
fn to_normal(h: u64) {
    if h != 0 && REALTIME.load(Ordering::SeqCst) {
        sys::thread_set_sched(h, NORMAL_TOP, 0);
    }
}

/// The lowest base priority of the signal thread and the watchdog (0: they are not running): for a test.
pub(crate) fn service_prio() -> c_int {
    let base = |h: &AtomicU64| match h.load(Ordering::SeqCst) {
        0 => 0,
        h => (sys::thread_sched(h).a1 & 0xff) as c_int,
    };
    base(&THREAD).min(base(&WATCH))
}

/// Start the thread if there is none, and with `faults` the exception channel if there is none: a fault signal is caught from now on. A `vfork` child
/// starts neither (the memory is its parent's).
pub(crate) fn need(faults: bool) -> Result<(), c_int> {
    if crate::spawn::in_vfork_child() {
        return Ok(());
    }
    // (the first thread's handle: without it a signal for the process cannot reach that thread while it runs)
    crate::sigsend::first_thread();
    if WATCH_PORT.load(Ordering::Acquire) != 0 && (!faults || CHANNEL.load(Ordering::Acquire) != 0)
    {
        return Ok(());
    }
    let _one = START.lock();
    if !running() {
        start()?;
    }
    if WATCH_PORT.load(Ordering::Acquire) == 0 {
        watcher()?;
    }
    if faults && CHANNEL.load(Ordering::Acquire) == 0 {
        install()?;
    }
    Ok(())
}

fn map(me: u64, len: usize) -> Option<usize> {
    let v = sys::vmo_create((len / PAGE) as u64);
    if v.status != 0 {
        return None;
    }
    let r = sys::process_map(
        me,
        v.a1 as u64,
        0,
        0,
        len as u64,
        3 | rt::abi::map_flags::ANYWHERE,
    );
    sys::handle_close(v.a1 as u64);
    (r.status == 0).then_some(r.a1)
}

fn spawn(me: u64, entry: usize, sp: usize, tp: usize) -> Option<(u64, u64)> {
    let rec = rt::SpawnArgs {
        entry: entry as u64,
        arg: 0,
        tp: tp as u64,
        sp: sp as u64,
        flags: rt::abi::spawn::CALLER_STACK | rt::abi::spawn::SUSPENDED,
        ..Default::default()
    };
    let r = sys::thread_spawn(me, &rec);
    (r.status == 0).then_some((r.a1 as u64, r.a2 as u64))
}

/// `EAGAIN`: there is no room for the thread.
const EAGAIN: c_int = 11;

/// Test hook: refuse to start the signal thread from now on (0: no longer), as for want of memory.
static START_REFUSED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[no_mangle]
pub extern "C" fn __os_test_refuse_signal_thread(on: c_int) {
    START_REFUSED.store(on != 0, Ordering::SeqCst);
}

fn start() -> Result<(), c_int> {
    if START_REFUSED.load(Ordering::SeqCst) {
        return Err(EAGAIN);
    }
    let me = crate::compat::my_process().ok_or(EAGAIN)?;
    let port = sys::port_create();
    if port.status != 0 {
        return Err(EAGAIN);
    }
    let port = port.a1 as u64;
    let Ok(t) = rt::tls::new_thread() else {
        sys::handle_close(port);
        return Err(EAGAIN);
    };
    let scratch = (32 + 32 * vlenb()).next_multiple_of(PAGE);
    let len = PAGE + WATCH_STACK + PAGE + STACK + scratch;
    let fail = |mem: usize| {
        if mem != 0 {
            sys::process_unmap_range(me, mem as u64, len as u64);
        }
        // SAFETY: the block was made above and no thread ran with it.
        unsafe { rt::tls::free_thread(t) };
        sys::handle_close(port);
        Err(EAGAIN)
    };
    let Some(mem) = map(me, len) else {
        return fail(0);
    };
    for guard in [mem, mem + PAGE + WATCH_STACK] {
        if sys::process_protect(me, guard as u64, PAGE as u64, 0).status != 0 {
            return fail(mem);
        }
    }
    let top = mem + PAGE + WATCH_STACK + PAGE + STACK;
    // SAFETY: the block is new and no thread runs with it yet.
    unsafe { (*t).signal.mask.store(u64::MAX, Ordering::Relaxed) };
    let conn = crate::pids::conn();
    let ev = sys::event_create();
    let ev = if ev.status == 0 { ev.a1 as u64 } else { 0 };
    let asked = ev != 0
        && sys::port_bind_flags(port, ev, ASKED, KEY_ASK, rt::abi::port_flags::EDGE).status == 0;
    let failed = |mem: usize| {
        if ev != 0 {
            sys::handle_close(ev);
        }
        fail(mem)
    };
    if !asked
        || (conn != 0 && sys::port_bind(port, conn, crate::reactor::HEARS, KEY_CHAN).status != 0)
    {
        return failed(mem);
    }
    // (the wall clock's steps: what is armed or asleep for a wall-clock time is turned again)
    let step = crate::wallclock::step_event();
    STEPPED.store(crate::wallclock::params().generation, Ordering::Relaxed);
    if step != 0
        && sys::port_bind_flags(
            port,
            step,
            proto::clock::STEP_SIGNAL,
            KEY_STEP,
            rt::abi::port_flags::EDGE,
        )
        .status
            != 0
    {
        return failed(mem);
    }
    // (the pages the signal thread writes at its first delivery are touched now: a first use would take a fault, and with it memory, WN8)
    for at in (top - 4 * PAGE..top + scratch).step_by(PAGE) {
        // SAFETY: inside the mapping made above, below no live frame: no thread runs with it yet.
        unsafe { (at as *mut u8).write_volatile(0) };
    }
    let Some((thread, tid)) = spawn(me, main as *const () as usize, top, rt::tls::tp_of(t)) else {
        return failed(mem);
    };
    EVENT.store(ev, Ordering::Relaxed);
    MEM.store(mem, Ordering::Relaxed);
    MEM_LEN.store(len, Ordering::Relaxed);
    SCRATCH.store(top, Ordering::Relaxed);
    BLOCK.store(t as usize, Ordering::Relaxed);
    THREAD.store(thread, Ordering::SeqCst);
    to_normal(thread);
    TID.store(tid, Ordering::Relaxed);
    PORT.store(port, Ordering::Release);
    sys::thread_resume(thread);
    let mut table = crate::sig::table();
    let mut after = 0;
    // (one at a time, in the order of their addresses: the map is borrowed from the table that `prepare` takes)
    while let Some(at) = table.threads().states().filter(|&at| at > after).min() {
        after = at;
        // SAFETY: a registered thread's block: it leaves the map, under this lock, before it is freed.
        prepare(&mut table, unsafe { &*(at as *const SignalState) });
    }
    Ok(())
}

/// Start the timers' notifier, once: a third library thread, with every signal blocked, which `fork` drops as it does the other two.
pub(crate) fn need_notifier(entry: extern "C" fn(usize, usize) -> !) -> Result<(), c_int> {
    if NOTE_BLOCK.load(Ordering::Acquire) != 0 {
        return Ok(());
    }
    if crate::spawn::in_vfork_child() {
        return Err(EAGAIN);
    }
    // (a `SIGEV_THREAD` thread may name the first thread, by the process's PID)
    crate::sigsend::first_thread();
    let _one = START.lock();
    if NOTE_BLOCK.load(Ordering::Acquire) != 0 {
        return Ok(());
    }
    let me = crate::compat::my_process().ok_or(EAGAIN)?;
    let Ok(t) = rt::tls::new_thread() else {
        return Err(EAGAIN);
    };
    let len = PAGE + STACK;
    let fail = |mem: usize| {
        if mem != 0 {
            sys::process_unmap_range(me, mem as u64, len as u64);
        }
        // SAFETY: the block was made above and no thread ran with it.
        unsafe { rt::tls::free_thread(t) };
        Err(EAGAIN)
    };
    let Some(mem) = map(me, len) else {
        return fail(0);
    };
    if sys::process_protect(me, mem as u64, PAGE as u64, 0).status != 0 {
        return fail(mem);
    }
    // SAFETY: the block is new and no thread runs with it yet.
    unsafe { (*t).signal.mask.store(u64::MAX, Ordering::Relaxed) };
    let Some((thread, _)) = spawn(
        me,
        entry as *const () as usize,
        mem + len,
        rt::tls::tp_of(t),
    ) else {
        return fail(mem);
    };
    NOTE_MEM.store(mem, Ordering::Relaxed);
    NOTE_BLOCK.store(t as usize, Ordering::Release);
    NOTE_THREAD.store(thread, Ordering::SeqCst);
    to_normal(thread);
    sys::thread_resume(thread);
    Ok(())
}

/// Start the watchdog (the signal thread runs).
fn watcher() -> Result<(), c_int> {
    let me = crate::compat::my_process().ok_or(EAGAIN)?;
    let port = sys::port_create();
    if port.status != 0 {
        return Err(EAGAIN);
    }
    let port = port.a1 as u64;
    let fail = || {
        sys::handle_close(port);
        Err(EAGAIN)
    };
    if !watch_the_signal_thread(port) {
        return fail();
    }
    // (a block of its own: it looks at the descriptor table for its line)
    let Ok(t) = rt::tls::new_thread() else {
        return fail();
    };
    // SAFETY: the block is new and no thread runs with it yet.
    unsafe { (*t).signal.mask.store(u64::MAX, Ordering::Relaxed) };
    let top = MEM.load(Ordering::Relaxed) + PAGE + WATCH_STACK;
    let Some((w, _)) = spawn(me, watch as *const () as usize, top, rt::tls::tp_of(t)) else {
        // SAFETY: no thread ran with the block.
        unsafe { rt::tls::free_thread(t) };
        return fail();
    };
    WATCH_BLOCK.store(t as usize, Ordering::Relaxed);
    WATCH.store(w, Ordering::SeqCst);
    to_normal(w);
    WATCH_PORT.store(port, Ordering::Release);
    sys::thread_resume(w);
    // (the areas made before the port: an area made from here on binds itself)
    let _table = crate::sig::table();
    let mut at = AREAS.load(Ordering::Acquire) as *mut Area;
    while !at.is_null() {
        bind_watch(at);
        // SAFETY: a listed area is live under the table's lock.
        at = unsafe { (*at).next as *mut Area };
    }
    Ok(())
}

fn watch_the_signal_thread(port: u64) -> bool {
    sys::port_bind_flags(
        port,
        THREAD.load(Ordering::Acquire),
        sg::SUSPENDED | sg::TERMINATED,
        KEY_CRASH,
        rt::abi::port_flags::ONESHOT,
    )
    .status
        == 0
}

/// Take the process's faults. Another holder of them (`BAD_STATE`: a supervisor's channel), or a job that allows no channel, keeps them: faults then
/// end the program as they did.
fn install() -> Result<(), c_int> {
    use rt::abi::status::Status;
    let me = crate::compat::my_process().ok_or(EAGAIN)?;
    let r = sys::process_exception_channel(me);
    match r.status() {
        Some(Status::Ok) => {}
        Some(Status::BadState | Status::AccessDenied) => return Ok(()),
        _ => return Err(12),
    }
    let ch = r.a1 as u64;
    CHANNEL.store(ch, Ordering::Release);
    let b = sys::port_bind_flags(PORT.load(Ordering::Acquire), ch, sg::READABLE, KEY_EXC, 0);
    if b.status != 0 {
        CHANNEL.store(0, Ordering::Release);
        sys::handle_close(ch);
        return Err(12);
    }
    Ok(())
}

/// End the process as `sig` ends one that cannot be told of it.
fn die(sig: c_int) -> ! {
    sys::exit(crate::sig::SIGNALED_BASE - sig)
}

const SIGSEGV: c_int = 11;

/// Ask the thread of `t` (not the caller) to stop at its return to user code; the watchdog resolves it. One stop at a time: whoever resolves it
/// sees what was posted before this. The caller holds the table's lock. **Nothing is made** (T417): the binding that reports the stop was made
/// with the thread's area and is armed again here.
pub(crate) fn stop(t: &SignalState, handle: u64) {
    let port = WATCH_PORT.load(Ordering::Acquire);
    if port == 0 {
        return;
    }
    // (a thread whose area could not be made with it: made now, or it delivers at its next call)
    let area = area_of(t);
    if area.is_null() {
        return;
    }
    // SAFETY: an area is never unmapped, and this one is `t`'s while the table's lock is held.
    let a = unsafe { &*area };
    if !waitcore::sigpoke::claim_stop(&a.stop) {
        return;
    }
    if sys::thread_suspend_flags(handle, rt::abi::suspend_flags::AT_USER).status != 0 {
        // (it has ended)
        waitcore::sigpoke::release_stop(&a.stop);
        return;
    }
    waitcore::sigpoke::arm_stop(&a.stop);
    if sys::port_rearm(port, stop_key(area)).status != 0
        && !bind_watch(area)
        && waitcore::sigpoke::release_stop(&a.stop)
    {
        // (no binding could be made with the thread or now: it delivers at its next call)
        sys::thread_resume_flags(handle, rt::abi::suspend_flags::AT_USER);
    }
}

/// The area of the thread of `t`, made now if it has none; null if it cannot be. Under the table's lock.
fn area_of(t: &SignalState) -> *mut Area {
    let area = t.save.load(Ordering::Acquire) as *mut Area;
    let handle = t.handle.load(Ordering::SeqCst);
    if !area.is_null() || handle == 0 || t.gone.load(Ordering::SeqCst) != 0 || !running() {
        return area;
    }
    let dup = sys::handle_duplicate(handle, rt::abi::rights::Rights::SAME.0);
    if dup.status != 0 {
        return core::ptr::null_mut();
    }
    new_area(t, dup.a1 as u64).unwrap_or_else(|| {
        sys::handle_close(dup.a1 as u64);
        core::ptr::null_mut()
    })
}

/// Whether the calling thread can send a handler's frame back through the signal thread: the thread runs (started now if need be) and the
/// caller has its save area.
pub(crate) fn can_return() -> bool {
    need(false).is_ok() && {
        let _table = crate::sig::table();
        !area_of(crate::sig::me()).is_null()
    }
}

/// The bits of an area's generation that its stop binding's key carries, above the address.
const KEY_GEN_BITS: u32 = 16;
const KEY_GEN_SHIFT: u32 = 64 - KEY_GEN_BITS;

/// The key of the stop binding of `area` on the watchdog's port.
fn stop_key(area: *mut Area) -> u64 {
    // SAFETY: an area is never unmapped.
    let word = unsafe { (*area).stop.load(Ordering::SeqCst) };
    area as u64 | KEY_STOP | waitcore::sigpoke::generation(word) << KEY_GEN_SHIFT
}

/// The binding that tells the watchdog the thread of `area` has stopped at its return. Made with the area; `ONESHOT`, armed again by each
/// sender ([`stop`]).
fn bind_watch(area: *mut Area) -> bool {
    let port = WATCH_PORT.load(Ordering::Acquire);
    // SAFETY: a live area.
    let thread = unsafe { (*area).thread.load(Ordering::Acquire) };
    port != 0
        && thread != 0
        && sys::port_bind_flags(
            port,
            thread,
            crate::sigsend::STOPPED,
            stop_key(area),
            rt::abi::port_flags::ONESHOT,
        )
        .status
            == 0
}

/// The thread of `t` ends with a stop unresolved: take it back. Under the table's lock.
pub(crate) fn take_back_stop(t: &SignalState) {
    let area = t.save.load(Ordering::Acquire) as *mut Area;
    if area.is_null() {
        return;
    }
    // SAFETY: `t`'s area, under the table's lock.
    let a = unsafe { &*area };
    if a.stop.load(Ordering::SeqCst) & waitcore::sigpoke::PENDING != 0 {
        // (resumed first, while the watchdog may still resolve it: a thread that parks on the way here is resumed by one of the two)
        sys::thread_resume_flags(
            a.thread.load(Ordering::Acquire),
            rt::abi::suspend_flags::AT_USER,
        );
        waitcore::sigpoke::release_stop(&a.stop);
    }
}

/// The binding of `key` reported its thread stopped. Takes no lock: that thread may be the holder of any. The report may be old, or of a stop
/// that is not a sender's (a handler's return): only an armed stop of this generation whose thread is stopped now is taken, and any other
/// is left to whoever made it.
fn resolve(key: u64) {
    use waitcore::sigpoke::{armed_stop, at_stop, take_stop, Resolve};
    let area = (key & ((1 << KEY_GEN_SHIFT) - 1) & !(PAGE as u64 - 1)) as *mut Area;
    // SAFETY: an area is never unmapped once it has a binding.
    let a = unsafe { &*area };
    let Some(word) = armed_stop(&a.stop, key >> KEY_GEN_SHIFT, KEY_GEN_BITS) else {
        return;
    };
    let handle = a.thread.load(Ordering::Acquire);
    let level = sys::object_signals(handle);
    if level.status != 0 {
        return;
    }
    if level.a1 as u32 & sg::STOPPED_AT_USER == 0 {
        // (an old report used up the arming: it reports when the sender's suspend has taken)
        sys::port_rearm(WATCH_PORT.load(Ordering::Acquire), key);
        return;
    }
    // (let go of first and read after: a sender that found the stop pending had posted before)
    if !take_stop(&a.stop, word) {
        return;
    }
    // SAFETY: the area's target lives while its thread does, and the thread is stopped until this resumes it.
    let t = unsafe { &*a.target };
    let resume = || {
        sys::thread_resume_flags(handle, rt::abi::suspend_flags::AT_USER);
    };
    let mut g: sigframe::General = [0; 32];
    let (at, len) = general_bytes(&mut g);
    if !read_state(handle, ts::GENERAL, at, len) {
        return resume();
    }
    // (between a stub's look at the poke word and its `ecall`: the signal that set the word since would be slept past)
    if let Some(exit) = rt::library::cancel_exit(g[31] as usize) {
        g[31] = exit as u64;
        write_state(handle, ts::GENERAL, g.as_ptr().cast(), len);
    }
    let other = t.held.load(Ordering::SeqCst)
        | t.table.load(Ordering::SeqCst)
        | u32::from(t.nparked.load(Ordering::SeqCst) as usize >= rt::tls::PARKED)
        | t.gone.load(Ordering::SeqCst);
    if at_stop(t.depth.load(Ordering::SeqCst), other) == Resolve::Resume {
        return resume();
    }
    a.deliver.fetch_add(1, Ordering::SeqCst);
    if ask().status != 0 {
        a.deliver.fetch_sub(1, Ordering::SeqCst);
        resume();
    }
}

/// Tell the signal thread that an area asks for something: nothing is made, so it is never refused for memory.
fn ask() -> rt::Ret {
    sys::object_signal(EVENT.load(Ordering::Acquire), 0, ASKED)
}

/// Do what the areas ask: a handler's return to finish, a stopped thread to deliver to.
fn asked() {
    loop {
        let table = crate::sig::table();
        let mut at = AREAS.load(Ordering::Acquire) as *mut Area;
        let mut found = None;
        while !at.is_null() {
            // SAFETY: a listed area is live under the table's lock.
            let a = unsafe { &*at };
            if a.wait.load(Ordering::Acquire) == WAITING {
                found = Some((at, 0));
                break;
            }
            let n = a.deliver.swap(0, Ordering::SeqCst);
            if n != 0 {
                found = Some((at, n));
                break;
            }
            at = a.next as *mut Area;
        }
        drop(table);
        match found {
            None => return,
            // (the area and its thread stay: the thread sleeps in its restorer)
            Some((area, 0)) => returning(area),
            // (each stop left for this thread holds a count of the target's: a delivery, and its resume, for each)
            Some((area, stops)) => {
                // SAFETY: the watchdog left the thread stopped for this one, so its block is alive.
                let target = unsafe { &*(*area).target };
                for _ in 0..stops {
                    crate::reactor::catch_up();
                    deliver(target);
                }
            }
        }
    }
}

/// The watchdog.
extern "C" fn watch(_arg: usize, _tid: usize) -> ! {
    crate::sig::me().library.store(1, Ordering::Relaxed);
    let port = WATCH_PORT.load(Ordering::Acquire);
    loop {
        let mut packets = [rt::PortPacket::default(); 4];
        let r = sys::port_wait_many(port, &mut packets, u64::MAX);
        if r.status != 0 {
            if r.status() == Some(rt::abi::status::Status::Interrupted) {
                continue;
            }
            die(SIGSEGV);
        }
        for p in &packets[..r.a1] {
            if p.kind == rt::abi::port_packet::USER && p.payload[0] == OP_REFUSE {
                refuse_me(false);
            } else if p.key == KEY_CRASH {
                // (a stop of the whole process, job control's, raises SUSPENDED too, and is over when this runs: a fault is not)
                let t = sys::object_signals(THREAD.load(Ordering::Acquire));
                if t.status == 0 && t.a1 as u32 & (sg::SUSPENDED | sg::TERMINATED) == 0 {
                    if !watch_the_signal_thread(port) {
                        die(SIGSEGV);
                    }
                    continue;
                }
                crashed();
            } else if p.key & KEY_STOP != 0 {
                resolve(p.key);
            }
        }
    }
}

/// The signal thread has stopped, which only a fault of its own does.
fn crashed() -> ! {
    let ch = CHANNEL.load(Ordering::Acquire);
    let tid = TID.load(Ordering::Acquire);
    loop {
        let mut m = [0u64; 5];
        let mut hs = [0u64; 2];
        let r = sys::channel_read(ch, m.as_mut_ptr().cast(), 40, hs.as_mut_ptr(), 2);
        if r.status != 0 {
            break;
        }
        for &h in &hs[..r.a2.min(2)] {
            // (the signal thread's exception is left unresolved: closing its handle would offer it on, and end the process as any fault does)
            if m[1] != tid {
                sys::handle_close(h);
            }
        }
        if m[1] == tid {
            // (its line needs a lock of the library's: whoever faulted may hold the table's, so this thread takes none that waits)
            let mut line = rt::Buf::<160>::new();
            let _ = writeln!(
                line,
                "libc: the signal thread faulted (kind {}, pc {:#x}, address {:#x}): the process ends",
                m[0], m[2], m[3]
            );
            // (never left: a thread that leaves an entry looks for signals, with the table's lock)
            crate::sig::me().depth.fetch_add(1, Ordering::Relaxed);
            crate::fd::try_stderr(line.as_bytes());
            sys::exit(fault::exit_code(m[0] as u32));
        }
    }
    die(SIGSEGV)
}

/// Bind a timer by `key`: told once that it is signalled, and again after [`rearm_timer`] while it is. So a periodic timer whose signal waits to
/// be taken wakes nobody at each period. False if there is no thread or no room.
pub(crate) fn watch_timer(timer: u64, key: u64) -> bool {
    let port = PORT.load(Ordering::Acquire);
    port != 0
        && sys::port_bind_flags(port, timer, sg::SIGNALED, key, rt::abi::port_flags::ONESHOT).status
            == 0
}

/// Listen for `key`'s timer again (a level binding: one that expired meanwhile is reported at once).
pub(crate) fn rearm_timer(key: u64) {
    sys::port_rearm(PORT.load(Ordering::Acquire), key);
}

/// Test hook (WN8): every class-R allocation the kernel makes for the calling thread fails from here on (a `fault-alloc` kernel; nothing on any
/// other), until some thread's `debug_stat` 201.
fn refuse_me(back: bool) {
    // (and no section at entry: a call is what it says it is, or it is refused, WN5)
    sys::debug_stat2(447, u64::from(!back));
    sys::debug_stat2(if back { 201 } else { 208 }, 1);
    REFUSING.store(1, Ordering::SeqCst);
    sys::futex_wake(REFUSING.as_ptr(), 1);
}

/// Test hook (WN8): [`refuse_me`] on the signal thread (`who` 0) or the watchdog (1), or take it back on the signal thread (2); returns once
/// that is done.
#[no_mangle]
pub extern "C" fn __os_test_refuse_library_thread(who: c_int) -> c_int {
    let port = if who == 1 { &WATCH_PORT } else { &PORT };
    REFUSING.store(0, Ordering::SeqCst);
    let q = sys::port_queue(
        port.load(Ordering::Acquire),
        0,
        [OP_REFUSE, u64::from(who == 2), 0, 0],
    );
    for _ in 0..100 {
        if q.status != 0 || REFUSING.load(Ordering::SeqCst) != 0 {
            return q.status;
        }
        sys::futex_wait(REFUSING.as_ptr(), 0, sys::clock_get() + 100);
    }
    -1
}

/// The signal thread.
extern "C" fn main(_arg: usize, _tid: usize) -> ! {
    // A thread of the library's, inside it for good: what it does for the program's signals takes the library's locks, and no handler
    // runs on it.
    crate::sig::me().depth.fetch_add(1, Ordering::Relaxed);
    crate::sig::me().library.store(1, Ordering::Relaxed);
    let port = PORT.load(Ordering::Acquire);
    loop {
        let mut packets = [rt::PortPacket::default(); 8];
        let r = sys::port_wait_many(port, &mut packets, u64::MAX);
        if r.status != 0 {
            match r.status() {
                Some(rt::abi::status::Status::Interrupted) => continue,
                _ => die(SIGSEGV),
            }
        }
        for p in &packets[..r.a1] {
            if p.kind == rt::abi::port_packet::USER {
                match p.payload[0] {
                    // SAFETY: the test hook asked for this thread to fault.
                    OP_CRASH => {
                        // (with the table's lock, where most of this thread's work is done)
                        let _table = (p.payload[1] != 0).then(crate::sig::table);
                        unsafe { core::arch::asm!("unimp") }
                    }
                    OP_REFUSE => refuse_me(p.payload[1] != 0),
                    _ => {}
                }
            } else if p.key & crate::ptimer::KEY_TIMER != 0 {
                crate::ptimer::reported(p.key);
            } else if p.key == KEY_STEP {
                // (the event stays signalled from the last step, so binding it says one that may be long past: only a new generation of
                // the clock page is a step, or the start of this thread would end a wait that nothing should)
                let now = crate::wallclock::params().generation;
                if STEPPED.swap(now, Ordering::Relaxed) != now {
                    crate::sig::stepped();
                }
            } else if p.key == KEY_EXC {
                faults();
            } else if p.key == KEY_CHAN {
                crate::reactor::drain();
            } else if p.key == KEY_ASK {
                asked();
            } else if p.key & PENDING_KEY != 0 {
                parked_now(p.key);
            } else {
                stopped(p.key as usize as *mut Area);
            }
            // (a mask this thread wrote may be news to the process server)
            crate::sig::tell_if_owed();
        }
    }
}

/// The thread of `t` is stopped in the program's own code with something for it: an asynchronous cancellation, or a handler to run.
fn deliver(t: &SignalState) {
    // (a fault it took before it stopped is in the channel already, and goes first: its registers are the fault's)
    faults();
    let handle = t.handle.load(Ordering::SeqCst);
    let resume = || {
        sys::thread_resume_flags(handle, rt::abi::suspend_flags::AT_USER);
    };
    let mut g: sigframe::General = [0; 32];
    let mut f: sigframe::Float = [0; 33];
    let v = scratch();
    let (at, len) = general_bytes(&mut g);
    let (fp, flen) = float_bytes(&mut f);
    if !read_state(handle, ts::GENERAL, at, len)
        || !read_state(handle, ts::FP, fp, flen)
        || !read_state(handle, ts::VECTOR, v.as_mut_ptr(), v.len())
    {
        return resume();
    }
    let mut table = crate::sig::table();
    let area = t.save.load(Ordering::Acquire) as *mut Area;
    // SAFETY: a thread's area is live while the thread is. (Busy: a frame is on its way, and the stub or the restorer looks again when it is
    // done.)
    if !area.is_null() && unsafe { (*area).busy.load(Ordering::Acquire) } != 0 {
        drop(table);
        return resume();
    }
    let due = crate::cancel::async_due(t.cancel.load(Ordering::SeqCst))
        && t.depth.load(Ordering::SeqCst) == 0;
    if due && t.calling.load(Ordering::SeqCst) == 0 {
        t.cancel.fetch_or(crate::cancel::DISABLED, Ordering::SeqCst);
        // (it never returns: what lies below its `sp` is left alone, and no more)
        g[1] = (g[1] - 1024) & !15;
        g[31] = crate::cancel::__os_cancel_now as *const () as u64;
        write_state(handle, ts::GENERAL, g.as_ptr().cast(), len);
        drop(table);
        return resume();
    }
    // (made before the signal is taken: refused, it stays pending)
    let area = if area.is_null() {
        let dup = sys::handle_duplicate(handle, rt::abi::rights::Rights::SAME.0);
        match (dup.status == 0).then(|| area_for(t, dup.a1 as u64)) {
            Some(Some((area, _))) => area,
            _ => {
                if dup.status == 0 {
                    sys::handle_close(dup.a1 as u64);
                }
                drop(table);
                return resume();
            }
        }
    } else {
        area
    };
    // (a cancellation that waits for calls which may be those of a handler that a jump nobody saw has left: the thread heals in
    // a frame of its own, and the return looks again)
    if due && crate::words::looks(t, g[1]) {
        let Some(mut regs) = push_heal(area, t, &g, &f, v) else {
            drop(table);
            return resume();
        };
        let (at, len) = general_bytes(&mut regs);
        if !write_state(handle, ts::GENERAL, at, len) {
            die(SIGSEGV);
        }
    } else if let Some((sig, from)) = table.due(t) {
        // (the instance is taken here as in `deliver_from`: a timer's count is read, and either may raise the signal again)
        let info = info_of(sig, &crate::sig::instance(&mut table, sig, from, t));
        let mark = mark_of(&table, sig);
        let Some(mut regs) = push(area, t, &mut table, &info, &g, &f, v, mark) else {
            die(SIGSEGV);
        };
        let (at, len) = general_bytes(&mut regs);
        if !write_state(handle, ts::GENERAL, at, len) {
            die(SIGSEGV);
        }
    }
    drop(table);
    resume();
}

/// The `siginfo` of a taken instance: at offset 16 the sender's `si_pid` (`si_uid` 0), at 24 `si_value` (`SIGCHLD`'s `si_status`).
pub(crate) fn info_of(sig: c_int, got: &crate::sig::Instance) -> sigframe::Info {
    sigframe::Info {
        signo: sig,
        errno: 0,
        code: got.code,
        value: u64::from(got.pid),
        sigval: got.value,
    }
}

/// What a handler's run makes of the call it interrupts (`SignalState::ran`).
fn mark_of(table: &crate::sig::Held<'_>, sig: c_int) -> u32 {
    if table.flags[sig as usize] & crate::sig::SA_RESTART != 0 {
        1
    } else {
        3
    }
}

/// The key of a [`Pending`] exception's binding: its page's address with this bit (an area's address has it clear, and [`KEY_EXC`] is below a page).
const PENDING_KEY: u64 = 2;

/// An exception whose thread has not parked yet: the message is sent from the fault's path, and the thread raises SUSPENDED, and lets its
/// registers be read, when it has reached its stop, which may be after. A page of its own: rare, and never at a `fork` (the only thread is in it).
#[repr(C)]
struct Pending {
    message: [u64; 5],
    thread: u64,
    exception: u64,
}

/// Every message the exception channel holds.
fn faults() {
    let ch = CHANNEL.load(Ordering::Acquire);
    if ch == 0 {
        return;
    }
    loop {
        // (asked first, which is never refused: a read may be refused before it looks at the queue, and only one with a message waiting says
        // anything. Nobody else takes from it)
        let level = sys::object_signals(ch);
        if level.status != 0 || level.a1 as u32 & sg::READABLE == 0 {
            return;
        }
        let mut m = [0u64; 5];
        let mut hs = [0u64; 2];
        let r = sys::channel_read(ch, m.as_mut_ptr().cast(), 40, hs.as_mut_ptr(), 2);
        if r.status != 0 {
            return unreadable(ch);
        }
        if r.a2 != 2 {
            continue;
        }
        let (thread, exception) = (hs[0], hs[1]);
        if parked(thread) {
            answer(&m, thread, exception);
        } else {
            wait_for_park(&m, thread, exception);
        }
    }
}

/// The message cannot be taken (its handles need memory, T417): no handler can be reached, so the fault ends the process by its signal, as Linux
/// does when it cannot set up a handler's frame. Nothing here needs memory: closing the channel drops the message, and with it the exception,
/// which goes on as one nobody took (a supervisor's channel, or the end of the process). No going round until memory returns.
fn unreadable(ch: u64) {
    // (best effort: the write itself can be refused, and no write that a program has is never refused)
    crate::fd::try_stderr(b"libc: a fault cannot be handed to its handler (no memory)\n");
    // (kept where a `fork` that copied the handle before this, and the memory after, still finds it: a copy left open would keep the message)
    RETIRED.store(ch, Ordering::SeqCst);
    CHANNEL.store(0, Ordering::SeqCst);
    sys::handle_close(ch);
}

/// Whether the thread of an exception has reached its stop.
fn parked(thread: u64) -> bool {
    let r = sys::object_signals(thread);
    r.status == 0 && r.a1 as u32 & sg::SUSPENDED != 0
}

fn answer(m: &[u64; 5], thread: u64, exception: u64) {
    let (how, kept) = fault_of(m, thread);
    // (a process that is ending discards its exceptions: nothing to do about a refusal. An exception's handle has no DUPLICATE, so a `fork` in the
    // handler this starts gets no copy of it)
    sys::exception_resume(exception, how);
    sys::handle_close(exception);
    if !kept {
        sys::handle_close(thread);
    }
}

/// Answer the exception when its thread has parked: the port says (the signal thread waits for no one thread). With no room for that, the
/// exception goes on as one nobody took.
fn wait_for_park(m: &[u64; 5], thread: u64, exception: u64) {
    if let Some(page) = crate::compat::my_process().and_then(|me| map(me, PAGE)) {
        let p = page as *mut Pending;
        // SAFETY: a new page of this thread's.
        unsafe {
            p.write(Pending {
                message: *m,
                thread,
                exception,
            });
        }
        let b = sys::port_bind_flags(
            PORT.load(Ordering::Acquire),
            thread,
            sg::SUSPENDED | sg::TERMINATED,
            page as u64 | PENDING_KEY,
            rt::abi::port_flags::ONESHOT,
        );
        if b.status == 0 {
            return;
        }
        if let Some(me) = crate::compat::my_process() {
            sys::process_unmap_range(me, page as u64, PAGE as u64);
        }
    }
    sys::exception_resume(exception, rt::abi::exception::NEXT);
    sys::handle_close(exception);
    sys::handle_close(thread);
}

/// The thread of a [`Pending`] exception has parked (or ended).
fn parked_now(key: u64) {
    sys::port_unbind(PORT.load(Ordering::Acquire), key);
    let page = key & !PENDING_KEY;
    // SAFETY: the page `wait_for_park` wrote, this thread's alone.
    let p = unsafe { (page as *const Pending).read() };
    if let Some(me) = crate::compat::my_process() {
        sys::process_unmap_range(me, page, PAGE as u64);
    }
    answer(&p.message, p.thread, p.exception);
}

fn read_state(thread: u64, kind: u64, to: *mut u8, len: usize) -> bool {
    sys::thread_read_state(thread, kind, to, len).status == 0
}

fn write_state(thread: u64, kind: u64, from: *const u8, len: usize) -> bool {
    sys::thread_write_state(thread, kind, from, len).status == 0
}

/// The vector scratch: the signal thread's own.
fn scratch<'a>() -> &'a mut [u8] {
    // SAFETY: mapped at `start` for this thread alone, `32 + 32 * vlenb` bytes of it; one borrow at a time (the callers do not nest).
    unsafe {
        core::slice::from_raw_parts_mut(
            SCRATCH.load(Ordering::Relaxed) as *mut u8,
            32 + 32 * vlenb(),
        )
    }
}

fn general_bytes(g: &mut sigframe::General) -> (*mut u8, usize) {
    (g.as_mut_ptr().cast(), core::mem::size_of_val(g))
}

fn float_bytes(f: &mut sigframe::Float) -> (*mut u8, usize) {
    (f.as_mut_ptr().cast(), core::mem::size_of_val(f))
}

/// What the exception `m` of `thread` gets: `RETRY` with the handler set up, or `NEXT` (the process ends as it always did). Second: the thread
/// handle was kept.
fn fault_of(m: &[u64; 5], thread: u64) -> (u64, bool) {
    use rt::abi::exception::{NEXT, RETRY};
    let no = (NEXT, false);
    let (kind, pc, address) = (m[0] as u32, m[2], m[3]);
    let mut g: sigframe::General = [0; 32];
    let (at, len) = general_bytes(&mut g);
    if !read_state(thread, ts::GENERAL, at, len) {
        return no;
    }
    // (x4 is tp)
    let Some(t) = rt::tls::of_tp(g[3] as usize) else {
        return no;
    };
    // SAFETY: the block of a thread that is stopped in its exception; it lives as long as the thread.
    let target: &SignalState = unsafe { &*core::ptr::addr_of!((*t.as_ptr()).signal) };
    if target.table.load(Ordering::Acquire) != 0 {
        return no;
    }
    let mut table = crate::sig::table();
    let area = target.save.load(Ordering::Acquire) as *mut Area;
    // SAFETY: a thread's area is live while the thread is.
    if !area.is_null() && unsafe { (*area).busy.load(Ordering::Acquire) } != 0 {
        // (the stub or the restorer faulted: the stack cannot hold the frame)
        die(SIGSEGV);
    }
    let (sig, code, value) = match kind {
        fault::PAGE_FAULT => (SIGSEGV, if mapped(address) { 2 } else { 1 }, address),
        fault::STACK_OVERFLOW | fault::ACCESS => (SIGSEGV, 2, address),
        fault::ILLEGAL => (4, 1, pc),
        fault::BREAKPOINT => (5, 1, pc),
        fault::MISALIGNED => (7, 1, address),
        fault::PAGER => (7, 2, address),
        _ => return no,
    };
    if table.handler[sig as usize] <= crate::sig::SIG_IGN
        || target.mask.load(Ordering::Relaxed) & (1 << (sig - 1)) != 0
    {
        return no;
    }
    let mut f: sigframe::Float = [0; 33];
    let v = scratch();
    let (at, len) = float_bytes(&mut f);
    if !read_state(thread, ts::FP, at, len)
        || !read_state(thread, ts::VECTOR, v.as_mut_ptr(), v.len())
    {
        return no;
    }
    let Some((area, kept)) = area_for(target, thread) else {
        return no;
    };
    let info = sigframe::Info {
        signo: sig,
        errno: 0,
        code,
        value,
        sigval: 0,
    };
    let Some(mut regs) = push(area, target, &mut table, &info, &g, &f, v, 0) else {
        die(SIGSEGV);
    };
    let (at, len) = general_bytes(&mut regs);
    if !write_state(thread, ts::GENERAL, at, len) {
        die(SIGSEGV);
    }
    (RETRY, kept)
}

/// Whether some mapping holds `address`.
fn mapped(address: u64) -> bool {
    let Some(me) = crate::compat::my_process() else {
        return false;
    };
    let mut rec = [0u64; 8];
    let r = sys::process_map_info_raw(me, address, rec.as_mut_ptr() as usize, 48);
    r.status == 0 && rec[1] != 0 && rec[0] <= address && address - rec[0] < rec[1]
}

/// The thread's area, with `thread` as its handle if it has none; second: `thread` was kept. Under the table's lock.
fn area_for(target: &SignalState, thread: u64) -> Option<(*mut Area, bool)> {
    let area = target.save.load(Ordering::Acquire) as *mut Area;
    if area.is_null() {
        return new_area(target, thread).map(|a| (a, true));
    }
    // SAFETY: a thread's area is live while the thread is.
    if unsafe { (*area).thread.load(Ordering::Acquire) } != 0 {
        return Some((area, false));
    }
    // SAFETY: as above.
    unsafe { (*area).thread.store(thread, Ordering::Release) };
    bind_stop(area);
    Some((area, true))
}

/// The binding that tells the signal thread the thread of `area` has stopped at its return, under the area's address. Made with the area and
/// armed again for each stop asked for (`port_rearm`), so that asking takes no memory (WN8). A report nobody asked for is ignored (`stopped`).
fn bind_stop(area: *mut Area) -> bool {
    // SAFETY: a live area.
    let thread = unsafe { (*area).thread.load(Ordering::Acquire) };
    thread != 0
        && sys::port_bind_flags(
            PORT.load(Ordering::Acquire),
            thread,
            sg::STOPPED_AT_USER,
            area as u64,
            rt::abi::port_flags::ONESHOT,
        )
        .status
            == 0
}

/// Map an area for `target` with `thread` as its handle, and list it. `None`: no memory (the handle stays the caller's). Under the table's lock.
fn new_area(target: &SignalState, thread: u64) -> Option<*mut Area> {
    let me = crate::compat::my_process()?;
    let len = (HEADER + sigframe::frame_size(vlenb())).next_multiple_of(PAGE);
    let free = FREE.load(Ordering::Relaxed) as *mut Area;
    let area = if free.is_null() {
        map(me, len)? as *mut Area
    } else {
        // SAFETY: an area of an ended thread, this call's alone under the table's lock.
        unsafe {
            FREE.store((*free).next, Ordering::Relaxed);
            (*free).prev = 0;
            (*free).busy.store(0, Ordering::Relaxed);
            (*free).wait.store(0, Ordering::Relaxed);
            (*free).deliver.store(0, Ordering::Relaxed);
            (*free).expect.store(0, Ordering::Relaxed);
        }
        free
    };
    let head = AREAS.load(Ordering::Relaxed);
    // SAFETY: a mapping of `len` bytes that is on no list; the list changes under the table's lock.
    unsafe {
        (*area).len = len;
        (*area).target = core::ptr::from_ref(target);
        (*area).next = head;
        (*area).thread.store(thread, Ordering::Relaxed);
        // (every page of the frame is there before a delivery writes it: a first use would take memory)
        for at in (PAGE..len).step_by(PAGE) {
            area.cast::<u8>().add(at).write_volatile(0);
        }
        if head != 0 {
            (*(head as *mut Area)).prev = area as usize;
        }
    }
    AREAS.store(area as usize, Ordering::Release);
    target.save.store(area as usize, Ordering::Release);
    bind_stop(area);
    bind_watch(area);
    Some(area)
}

/// Make, before it is needed, what a delivery to the thread of `t` needs, if the signal thread runs: its area, the area's own handle and binding.
/// Refused, the thread's first delivery makes them (and waits for the thread's next call if it cannot). Under the table's lock.
pub(crate) fn prepare(_table: &mut crate::sig::Held<'_>, t: &SignalState) {
    if !running() {
        return;
    }
    let area = t.save.load(Ordering::Acquire) as *mut Area;
    if !area.is_null() {
        // (a `fork` child's own area: the ports are new; a key that is bound already is no harm)
        bind_stop(area);
        bind_watch(area);
        return;
    }
    let handle = t.handle.load(Ordering::SeqCst);
    if handle == 0 {
        return;
    }
    let dup = sys::handle_duplicate(handle, rt::abi::rights::Rights::SAME.0);
    if dup.status == 0 && new_area(t, dup.a1 as u64).is_none() {
        sys::handle_close(dup.a1 as u64);
    }
}

const SS_DISABLE: i32 = 2;

/// Write the frame of `info.signo` into the area over the state `g`, `f`, `v`, change what the target's block says, and return the registers it is to
/// run the stub with. `None`: the alternate stack has no room for it. The caller holds the table's lock and `info.signo` is caught.
#[allow(clippy::too_many_arguments)]
fn push(
    area: *mut Area,
    target: &SignalState,
    table: &mut crate::sig::Held<'_>,
    info: &sigframe::Info,
    g: &sigframe::General,
    f: &sigframe::Float,
    v: &[u8],
    mark: u32,
) -> Option<sigframe::General> {
    let sig = info.signo;
    // (x2 is sp)
    let sp = g[1];
    let (ss, size) = (
        target.altstack_sp.load(Ordering::Relaxed) as u64,
        target.altstack_size.load(Ordering::Relaxed) as u64,
    );
    let on = size != 0 && sp > ss && sp - ss <= size;
    let switch = table.flags[sig as usize] & SA_ONSTACK != 0 && size != 0 && !on;
    let top = if switch { ss + size } else { sp };
    let bytes = sigframe::frame_size(vlenb()) as u64;
    let base = crate::words::clear_of_record(target, top, bytes + 16).checked_sub(bytes)? & !15;
    if (on || switch) && base < ss {
        return None;
    }
    let old = target.mask.load(Ordering::Relaxed);
    let mut blocked = old;
    let ready = table.take(
        sig,
        &mut blocked,
        crate::sig::SA_NODEFER,
        crate::sig::SA_RESETHAND,
    );
    let context = sigframe::Context {
        flags: 0,
        link: 0,
        stack_sp: ss,
        stack_flags: if size == 0 { SS_DISABLE } else { 0 },
        stack_size: size,
        // (in a wait under a mask of its own, the context says the mask the wait puts back)
        sigmask: if target.under_at.load(Ordering::Relaxed) != 0 {
            target.under_mask.load(Ordering::Relaxed)
        } else {
            old
        },
    };
    let regs = make_frame(
        area,
        target,
        (info, &context),
        (g, f, v),
        base,
        (ready.handler, mark, old),
    )?;
    if table.flags[sig as usize] & crate::sig::SA_RESETHAND != 0 {
        crate::sig::reset_by_delivery(target, sig);
    }
    target.mask.store(blocked, Ordering::SeqCst);
    crate::sig::recount_for(target);
    // (what the handler's mask newly blocks and was pending for the process goes to another thread)
    crate::sigsend::reroute(table, blocked & !old);
    // (a wait that a handler runs in ends, run by a frame or by the thread itself: `poll.rs`)
    target.handled.fetch_add(1, Ordering::Relaxed);
    Some(regs)
}

/// A handler that does nothing.
extern "C" fn nothing(_: c_int, _: *mut c_void, _: *mut c_void) {}

/// A frame on `g`'s stack that runs no handler of the program's: the thread fills in its record, which heals its words
/// (`words::finish`), and returns. `None`: no room.
fn push_heal(
    area: *mut Area,
    target: &SignalState,
    g: &sigframe::General,
    f: &sigframe::Float,
    v: &[u8],
) -> Option<sigframe::General> {
    let bytes = sigframe::frame_size(vlenb()) as u64;
    let base = crate::words::clear_of_record(target, g[1], bytes + 16).checked_sub(bytes)? & !15;
    let mask = target.mask.load(Ordering::Relaxed);
    let context = sigframe::Context {
        flags: 0,
        link: 0,
        stack_sp: target.altstack_sp.load(Ordering::Relaxed) as u64,
        stack_flags: 0,
        stack_size: target.altstack_size.load(Ordering::Relaxed) as u64,
        sigmask: if target.under_at.load(Ordering::Relaxed) != 0 {
            target.under_mask.load(Ordering::Relaxed)
        } else {
            mask
        },
    };
    let info = sigframe::Info {
        signo: 0,
        errno: 0,
        code: 0,
        value: 0,
        sigval: 0,
    };
    let handler = nothing as extern "C" fn(c_int, *mut c_void, *mut c_void) as usize;
    make_frame(
        area,
        target,
        (&info, &context),
        (g, f, v),
        base,
        (handler, 0, mask),
    )
}

/// Write the frame at `base` of `target`'s stack into its area over the state `g`, `f`, `v`, with its record, and return the
/// registers that run the stub with `handler`; `old` is the mask the thread has had.
fn make_frame(
    area: *mut Area,
    target: &SignalState,
    (info, context): (&sigframe::Info, &sigframe::Context),
    (g, f, v): (&sigframe::General, &sigframe::Float, &[u8]),
    base: u64,
    (handler, mark, old): (usize, u32, u64),
) -> Option<sigframe::General> {
    // (the record lies in the trailer, where the stub will copy it; the handler has not started until `arrive` says so)
    let at = base + sigframe::trailer_words_at(vlenb()) as u64;
    let mut now = crate::words::read(target);
    let trailer = crate::words::pushed(target, &mut now, at, (g[31], g[1]), mark, old);
    // SAFETY: the area is live, and the target is stopped: nothing else reads the frame.
    let frame = unsafe { frame_of(area) };
    let bytes = sigframe::frame_size(vlenb()) as u64;
    if !sigframe::write(frame, base, info, context, g, f, v, vlenb(), &trailer) {
        return None;
    }
    crate::words::write(target, &now);
    // SAFETY: as above.
    let busy = unsafe {
        (*area).busy.store(1, Ordering::Release);
        core::ptr::addr_of!((*area).busy)
    };
    let mut regs = *g;
    regs[1] = base; // sp
    regs[9] = info.signo as u64; // a0: the signal
    regs[10] = bytes; // a1: the frame's bytes
    regs[11] = frame.as_ptr() as u64; // a2: where they are
    regs[12] = handler as u64; // a3
    regs[13] = busy as u64; // a4
                            // (a walk of the handler's frames goes on into the interrupted code's: `rt::trace`)
    rt::trace::SIGNAL_REGS.store(sigframe::UC + sigframe::UC_REGS, Ordering::Relaxed);
    rt::trace::SIGNAL_RETURN.store(__os_sigreturn as *const () as usize, Ordering::Relaxed);
    regs[31] = __os_sigstub as *const () as u64; // pc
    Some(regs)
}

/// The restorer of `area`'s thread has queued: stop it where it is in user code (it sleeps), and write its state when it has stopped.
fn returning(area: *mut Area) {
    // SAFETY: the area of a thread that is in its restorer, which is live.
    let a = unsafe { &*area };
    let thread = a.thread.load(Ordering::Acquire);
    // (handle 0 would be this thread. Refused, the target would sleep in its restorer for ever; a process that is ending ends either way)
    if thread == 0 || sys::thread_suspend_flags(thread, rt::abi::suspend_flags::AT_USER).status != 0
    {
        die(SIGSEGV);
    }
    // (after the suspend: the thread wakes from its wait and stops before it runs a line of user code)
    a.wait.store(0, Ordering::Release);
    sys::futex_wake(a.wait.as_ptr(), 1);
    a.expect.store(1, Ordering::Relaxed);
    // (the binding made with the area: arming it takes no memory; one that is not there is made now)
    if sys::port_rearm(PORT.load(Ordering::Acquire), area as u64).status != 0 && !bind_stop(area) {
        die(SIGSEGV);
    }
}

/// The target has stopped in its restorer: put the state of its frame back, and if a signal is pending that the restored mask lets in, deliver it
/// before the thread runs.
fn stopped(area: *mut Area) {
    let mut table = crate::sig::table();
    // (a report nobody asked for, of a stop a sender made, may name the area of a thread that has ended since: the list says)
    let mut at = AREAS.load(Ordering::Acquire) as *mut Area;
    while !at.is_null() && at != area {
        // SAFETY: a listed area is live under the table's lock.
        at = unsafe { (*at).next as *mut Area };
    }
    if at.is_null() {
        return;
    }
    // SAFETY: listed, under the table's lock.
    let a = unsafe { &*area };
    if a.expect.swap(0, Ordering::Relaxed) == 0 {
        return;
    }
    // (the report may be of an earlier stop, queued before this return was asked for: only the level says the thread is at its return now. If
    // not, the binding armed again reports when it is)
    let r = sys::object_signals(a.thread.load(Ordering::Acquire));
    if r.status != 0 || r.a1 as u32 & sg::STOPPED_AT_USER == 0 {
        a.expect.store(1, Ordering::Relaxed);
        if sys::port_rearm(PORT.load(Ordering::Acquire), area as u64).status != 0
            && !bind_stop(area)
        {
            die(SIGSEGV);
        }
        return;
    }
    // SAFETY: the area's target lives while the thread does, and the thread is stopped.
    let target = unsafe { &*a.target };
    let thread = a.thread.load(Ordering::Acquire);
    let mut g: sigframe::General = [0; 32];
    let mut f: sigframe::Float = [0; 33];
    let v = scratch();
    // SAFETY: the restorer filled the frame and sleeps.
    let frame = unsafe { frame_of(area) };
    let Some((context, trailer)) = sigframe::read(frame, &mut g, &mut f, v, vlenb()) else {
        die(SIGSEGV);
    };
    let blockable = !((1u64 << (crate::sig::SIGKILL - 1)) | (1u64 << (crate::sig::SIGSTOP - 1)));
    let handlers = target.mask.load(Ordering::Relaxed);
    target
        .mask
        .store(context.sigmask & blockable, Ordering::SeqCst);
    // (the restorer, or the thread as it left a handler for another `pc`, has worked the words out: `words.rs`)
    let Some(words) = crate::words::of_direct(&trailer) else {
        die(SIGSEGV);
    };
    crate::words::write(target, &words);
    // (counted with the words put back: what its calls still have masked)
    crate::sig::recount_for(target);
    // (checked as `sigaltstack` checks it; a bad one is ignored, as on Linux)
    crate::sig::set_alternate(
        target,
        context.stack_sp as usize,
        context.stack_size as usize,
        context.stack_flags,
    );
    a.busy.store(0, Ordering::Release);
    // (the frame's mask is back: what it lets in may have been given up on while the handler ran)
    crate::sigsend::list(&mut table, target);
    // (and what it blocks again, pending for the process, goes to another thread)
    crate::sigsend::reroute(&mut table, context.sigmask & blockable & !handlers);
    // (an asynchronous cancellation that found the thread in the restorer is acted on now)
    if crate::cancel::async_due(target.cancel.load(Ordering::SeqCst))
        && target.depth.load(Ordering::SeqCst) == 0
        && target.calling.load(Ordering::SeqCst) == 0
    {
        target
            .cancel
            .fetch_or(crate::cancel::DISABLED, Ordering::SeqCst);
        g[1] = (g[1] - 1024) & !15;
        g[31] = crate::cancel::__os_cancel_now as *const () as u64;
    } else {
        // (a cancellation not acted on here, a server call of which is under the frame: the handler may have used up the poke that
        // was to end that call's sleep)
        let c = target.cancel.load(Ordering::SeqCst);
        if c & (crate::cancel::ASKED | crate::cancel::DISABLED) == crate::cancel::ASKED
            && c & (crate::cancel::POINT | crate::cancel::ASYNC) != 0
        {
            target.poke.store(1, Ordering::SeqCst);
        }
        if let Some((sig, from)) = table.due(target) {
            let info = info_of(sig, &crate::sig::instance(&mut table, sig, from, target));
            let mark = mark_of(&table, sig);
            let Some(regs) = push(area, target, &mut table, &info, &g, &f, v, mark) else {
                die(SIGSEGV);
            };
            g = regs;
        }
    }
    let (fp, flen) = float_bytes(&mut f);
    let (gp, glen) = general_bytes(&mut g);
    if !write_state(thread, ts::FP, fp, flen)
        || !write_state(thread, ts::VECTOR, v.as_ptr(), v.len())
        || !write_state(thread, ts::GENERAL, gp, glen)
    {
        // (a pc that is no user address, say)
        die(SIGSEGV);
    }
    sys::thread_resume_flags(thread, rt::abi::suspend_flags::AT_USER);
}

/// The thread of `t` ends (the calling one, or one that never ran): its area is kept for another thread, never unmapped. Under the table's
/// lock, and nothing here can be refused.
pub(crate) fn drop_area(_table: &mut crate::sig::Held<'_>, t: &SignalState) {
    let area = t.save.swap(0, Ordering::AcqRel) as *mut Area;
    if area.is_null() {
        return;
    }
    let port = PORT.load(Ordering::Acquire);
    if port != 0 {
        sys::port_unbind(port, area as u64);
    }
    let watch = WATCH_PORT.load(Ordering::Acquire);
    if watch != 0 {
        sys::port_unbind(watch, stop_key(area));
    }
    // SAFETY: the thread's area, on the list.
    let (next, prev, thread) = unsafe {
        // (a report already taken by the watchdog names a generation that is over from here)
        waitcore::sigpoke::retire_stop(&(*area).stop);
        (
            (*area).next,
            (*area).prev,
            (*area).thread.swap(0, Ordering::AcqRel),
        )
    };
    // SAFETY: the neighbours are live areas; the list changes under the table's lock.
    unsafe {
        if prev == 0 {
            AREAS.store(next, Ordering::Release);
        } else {
            (*(prev as *mut Area)).next = next;
        }
        if next != 0 {
            (*(next as *mut Area)).prev = prev;
        }
    }
    if thread != 0 {
        sys::handle_close(thread);
    }
    // SAFETY: off the list, this call's alone under the table's lock.
    unsafe { (*area).next = FREE.load(Ordering::Relaxed) };
    FREE.store(area as usize, Ordering::Relaxed);
}

// ---- the stub and the restorer ----

extern "C" {
    fn __os_sigstub();
    fn __os_sigreturn();
}

// The stub: `a0` the signal, `a1` the frame's bytes, `a2` the frame, `a3` the handler, `a4` the area's busy word, `sp` the frame's place. It copies
// from the top down, so that a guard page is met in order, lets the area go and calls the handler with the arguments of `SA_SIGINFO`. The handler
// returns to the restorer with `sp` at the frame again.
core::arch::global_asm!(
    ".globl __os_sigstub",
    "__os_sigstub:",
    "  add t0, sp, a1",
    "  add t1, a2, a1",
    "1:",
    "  addi t0, t0, -8",
    "  addi t1, t1, -8",
    "  ld t2, 0(t1)",
    "  sd t2, 0(t0)",
    "  bne t0, sp, 1b",
    "  fence rw, w",
    "  sw zero, 0(a4)",
    // (what was sent while the frame was on its way: the area is free for it now)
    "  mv s1, a0",
    "  mv s2, a3",
    "  call {arrive}",
    "  mv a0, s1",
    "  mv a3, s2",
    "  mv a1, sp",
    "  addi a2, sp, 128",
    "  la ra, __os_sigreturn",
    "  jr a3",
    ".globl __os_sigreturn",
    "__os_sigreturn:",
    "  mv a0, sp",
    "  call {restore}",
    "  unimp",
    restore = sym restore,
    arrive = sym arrive,
);

/// A frame's handler is about to run: deliver what was sent while the frame was on its way. A signal found now is one of the code the
/// frame interrupted: its record says the handler has not started (`words.rs`).
extern "C" fn arrive() {
    crate::testhooks::trap_gap(1);
    let me = crate::sig::me();
    let top = me.top.load(Ordering::SeqCst);
    crate::words::finish(me, top, true);
    crate::words::kept_under(top);
    crate::sig::flush();
    crate::words::started(crate::sig::me());
    // (a stop that found the depth raised for that write has left what it brought pending)
    crate::sig::flush();
    crate::testhooks::trap_gap(2);
}

/// The handler returned: give the frame back to the area, ask the signal thread for the state, and sleep until it has taken the thread away. No heap
/// and, where the thread held a library lock when it faulted, no lock: it may have faulted anywhere.
extern "C" fn restore(frame: *const u8) -> ! {
    let area = crate::sig::me().save.load(Ordering::Acquire) as *mut Area;
    if area.is_null() {
        die(SIGSEGV);
    }
    // SAFETY: the calling thread's area.
    let a = unsafe { &*area };
    // (what the handler left by a jump nobody saw is below its frame, and goes first)
    let chain = crate::words::healed_at(frame as u64);
    // (inside the library from here: no stop delivers into the restorer. The state put back has the depth of the interrupted code)
    crate::sig::me().depth.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the frame is on this thread's stack, whole, where the stub put it (`uc_sigmask` as the handler left it).
    let mut mask = unsafe {
        frame
            .add(sigframe::UC + sigframe::UC_SIGMASK)
            .cast::<u64>()
            .read_unaligned()
    } & !((1u64 << (crate::sig::SIGKILL - 1)) | (1u64 << (crate::sig::SIGSTOP - 1)));
    // SAFETY: as above, the whole frame.
    let whole = unsafe { core::slice::from_raw_parts(frame, sigframe::frame_size(vlenb())) };
    // (what the words are to be, worked out here: the calls that the context leaves are marked, and their locks let go. A frame
    // that says them already is a changed `pc`'s that the thread made itself)
    let mut words = None;
    if let Some((trailer, pc, sp)) = sigframe::left_at(whole, vlenb()) {
        if crate::words::of_direct(&trailer).is_none() {
            if !crate::words::same(&trailer, pc, sp) {
                // (a wait for a child that a jump leaves behind)
                crate::spawn::abandon_waits();
            }
            // (the thread goes on in a wait under a mask of its own with that wait's mask: what the context says is put back as
            // the wait ends)
            let (now, then) = crate::words::returns(&trailer, pc, sp, mask);
            mask = then;
            crate::file::leave_holds(now.under.holds as usize, &chain);
            crate::words::kept_under(now.top);
            // (what the server is told is counted with what the calls still have masked)
            crate::sig::me()
                .masked_was
                .store(now.under.masked, Ordering::SeqCst);
            words = Some(crate::words::direct(&now));
        }
    }
    crate::sig::frame_returns(mask);
    crate::testhooks::trap_gap(5);
    a.busy.store(1, Ordering::Release);
    // SAFETY: the frame is on this thread's stack, where the stub put it (a handler that moved it gets the fault, with the area busy); the area holds
    // as many bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(
            frame,
            area.cast::<u8>().add(HEADER),
            sigframe::frame_size(vlenb()),
        );
        if let Some(words) = words {
            let copy = core::slice::from_raw_parts_mut(
                area.cast::<u8>().add(HEADER),
                sigframe::frame_size(vlenb()),
            );
            sigframe::set_trailer(copy, vlenb(), &words);
            copy[sigframe::UC + sigframe::UC_SIGMASK..][..8].copy_from_slice(&mask.to_le_bytes());
        }
    }
    a.wait.store(WAITING, Ordering::Release);
    // (`object_signal` makes nothing: a handler's return is never refused for memory, WN8)
    if ask().status != 0 {
        die(SIGSEGV);
    }
    loop {
        // (the signal thread stops the thread as this returns and writes over all its registers: there is no way on from here)
        sys::futex_wait(a.wait.as_ptr(), WAITING, u64::MAX);
    }
}

// ---- fork ----

/// In a `fork` child, before it makes a handle of its own: close the copies of the parent's (the same values).
pub(crate) fn fork_child_close() {
    for h in [
        &THREAD,
        &WATCH,
        &NOTE_THREAD,
        &CHANNEL,
        &RETIRED,
        &PORT,
        &WATCH_PORT,
        &EVENT,
    ] {
        let h = h.swap(0, Ordering::AcqRel);
        if h != 0 {
            sys::handle_close(h);
        }
    }
    // (the child's own threads say whether it uses real time)
    REALTIME.store(false, Ordering::SeqCst);
    let mut at = AREAS.load(Ordering::Acquire) as *mut Area;
    while !at.is_null() {
        // SAFETY: the areas are copies of the parent's, mapped here.
        let a = unsafe { &*at };
        let h = a.thread.swap(0, Ordering::AcqRel);
        if h != 0 {
            sys::handle_close(h);
        }
        at = a.next as *mut Area;
    }
}

/// Test hook (T417): the next `fork` child finds every allocation of the kernel's for it refused when it makes what it needs for signals (a
/// `fault-alloc` kernel; nothing on any other). With 2 it also takes its first thread's handle as refused, which no refusal of memory makes of
/// a table with a free slot. With 4 the child is stopped (`process_suspend`, as every stop is) before it starts;
/// with 8 it ends there, and its parent looks only when the news of that has been heard. With 16 or 32 it is ended before it has run
/// ([`end_an_unstarted_child`]).
static CHILD_REFUSED: AtomicU32 = AtomicU32::new(0);

#[no_mangle]
pub extern "C" fn __os_test_refuse_fork_child(on: c_int) {
    CHILD_REFUSED.store(on as u32, Ordering::SeqCst);
}

/// Test hook (T417), in the parent of a `fork` that failed with the child refused: hold it here until the child has ended, if it will
/// while the parent does nothing for it, and until the news of that has had time to arrive (it must not: the child waits to be killed).
pub(crate) fn hold_for_a_refused_child(child: u64) {
    if CHILD_REFUSED.load(Ordering::SeqCst) & 3 == 0 {
        return;
    }
    if sys::object_wait(child, sg::TERMINATED, sys::clock_get() + 500).status == 0 {
        crate::thread::sleep(1);
    }
}

/// Test hook (T417), in the parent of a `fork`, before it waits to hear of the child.
pub(crate) fn hold_for_a_dead_child(child: u64) {
    if CHILD_REFUSED.load(Ordering::SeqCst) & 8 != 0
        && sys::object_wait(child, sg::TERMINATED, sys::clock_get() + 5000).status == 0
    {
        crate::thread::sleep(1);
    }
}

/// Test hook (OD493), in the parent of a `fork`: the child is ended, as `SIGKILL` ends it, with 16 as soon as it has its PID (and the parent
/// goes on once the news of that has had time to arrive), with 32 just before it would start.
pub(crate) fn end_an_unstarted_child(child: u64, at: u32) {
    if CHILD_REFUSED.load(Ordering::SeqCst) & at == 0 {
        return;
    }
    sys::process_kill(child, crate::sig::SIGNALED_BASE - crate::sig::SIGKILL);
    if at == 16 && sys::object_wait(child, sg::TERMINATED, sys::clock_get() + 5000).status == 0 {
        crate::thread::sleep(1);
    }
}

/// Test hook (T417), in the parent before the child starts: a child that is stopped runs nothing until it is continued.
pub(crate) fn stop_an_unstarted_child(child: u64) {
    if CHILD_REFUSED.load(Ordering::SeqCst) & 4 != 0 {
        sys::process_suspend(child);
    }
}

/// In a `fork` child, its heap and thread list made its own: drop the parent's thread's memory but the calling thread's area, and start a thread of
/// the child's own if one is needed now (a live frame to return from, or a handler that is caught). False if one is needed and cannot be had.
pub(crate) fn fork_child(caught_fault: bool, caught_any: bool) -> bool {
    let me = crate::sig::me();
    let own = me.save.load(Ordering::Acquire);
    let Some(process) = crate::compat::my_process() else {
        return false;
    };
    let mut at = AREAS.swap(0, Ordering::AcqRel);
    while at != 0 {
        // SAFETY: as in `fork_child_close`.
        let (next, len) = unsafe { ((*(at as *mut Area)).next, (*(at as *mut Area)).len) };
        if at != own {
            sys::process_unmap_range(process, at as u64, len as u64);
        }
        at = next;
    }
    let mem = MEM.swap(0, Ordering::AcqRel);
    if mem != 0 {
        sys::process_unmap_range(process, mem as u64, MEM_LEN.load(Ordering::Relaxed) as u64);
    }
    let note = NOTE_MEM.swap(0, Ordering::AcqRel);
    if note != 0 {
        sys::process_unmap_range(process, note as u64, (PAGE + STACK) as u64);
    }
    for block in [&BLOCK, &WATCH_BLOCK, &NOTE_BLOCK] {
        let t = block.swap(0, Ordering::AcqRel) as *mut Tcb;
        if !t.is_null() {
            // SAFETY: the block of a thread of the parent's, which no thread here uses.
            unsafe { rt::tls::free_lost_thread(t) };
        }
    }
    let live = me.top.load(Ordering::Relaxed) != 0;
    // (the test's refusals start here, at the first handle the child makes for signals)
    let mode = CHILD_REFUSED.load(Ordering::SeqCst);
    if mode & 8 != 0 {
        sys::exit(7);
    }
    let refused = mode & 3;
    if refused != 0 {
        sys::debug_stat2(447, 1);
        sys::debug_stat2(208, 1);
    }
    if own != 0 {
        let area = own as *mut Area;
        // SAFETY: the calling thread's area, copied.
        unsafe {
            (*area).next = 0;
            (*area).prev = 0;
            (*area).target = core::ptr::from_ref(me);
            (*area).deliver.store(0, Ordering::Relaxed);
            (*area).expect.store(0, Ordering::Relaxed);
            waitcore::sigpoke::retire_stop(&(*area).stop);
        }
        AREAS.store(own, Ordering::Release);
        let h = sys::thread_self();
        if h.status == 0 && refused != 2 {
            // SAFETY: as above.
            unsafe { (*area).thread.store(h.a1 as u64, Ordering::Release) };
        } else if live {
            return false; // (a handler of this thread could never return)
        }
    }
    if live || caught_fault || caught_any {
        return need(caught_fault).is_ok();
    }
    true
}

// ---- what `ctest faults` asks ----

/// Whether the signal thread is running.
#[no_mangle]
pub extern "C" fn __os_sig_thread_running() -> c_int {
    c_int::from(running())
}

/// Make the signal thread fault, with the action table's lock held if `locked`.
#[no_mangle]
pub extern "C" fn __os_sig_thread_crash(locked: c_int) -> c_int {
    let locked = u64::from(locked != 0);
    sys::port_queue(PORT.load(Ordering::Acquire), 0, [OP_CRASH, locked, 0, 0]).status
}

/// How many threads have an area.
#[no_mangle]
pub extern "C" fn __os_sig_areas() -> c_int {
    let _table = crate::sig::table();
    let (mut n, mut at) = (0, AREAS.load(Ordering::Acquire));
    while at != 0 {
        n += 1;
        // SAFETY: a live area of the list, which changes under the table's lock.
        at = unsafe { (*(at as *const Area)).next };
    }
    n
}

/// Whether a handler's record is on the chain of the thread `t` (its block alone is read: its stack may be a pager's that never
/// answers).
///
/// # Safety
/// `t` is a thread that has not ended.
#[no_mangle]
pub unsafe extern "C" fn __os_thread_frames(t: usize) -> c_int {
    // SAFETY: the caller's.
    let signal = unsafe { &(*(t as *const Tcb)).signal };
    c_int::from(signal.top.load(Ordering::Acquire) != 0)
}

/// Memory whose pager never answers: any touch of it waits for ever.
#[no_mangle]
pub extern "C" fn __os_silent_pager(bytes: usize) -> *mut c_void {
    let Some(me) = crate::compat::my_process() else {
        return core::ptr::null_mut();
    };
    let p = sys::pager_create();
    if p.status != 0 {
        errno::set(12);
        return core::ptr::null_mut();
    }
    // (the pager's handles are kept: a closed one would fail the reader instead of leaving it waiting)
    let v = sys::pager_create_vmo(p.a1 as u64, 1, bytes as u64, 0);
    if v.status != 0 {
        errno::set(12);
        return core::ptr::null_mut();
    }
    let r = sys::process_map(
        me,
        v.a1 as u64,
        0,
        0,
        bytes as u64,
        3 | rt::abi::map_flags::ANYWHERE | rt::abi::map_flags::MAY_WAIT,
    );
    if r.status != 0 {
        errno::set(12);
        return core::ptr::null_mut();
    }
    r.a1 as *mut c_void
}
