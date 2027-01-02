//! The process's timers (SGN5; USER-VIEW-SPEC, "Timers"): `alarm`, `setitimer`, `timer_create` and the CPU-time limit each are **one kernel timer**,
//! bound by a key to the signal thread's port (EDGE), which marks the signal pending when it expires. The expirations are taken when the signal is
//! taken (by a handler, a `sigwait` or a `signalfd`), so that what gathered meanwhile is its overrun, and the next expiry after that raises the
//! object's signal again. CPU-time timers are kernel CPU clocks' (`timer_set_cpu`). A timer on `CLOCK_REALTIME` with an absolute time, and a
//! timerfd armed so, is armed on the monotonic clock and **turned again at each step** of the wall clock.
//!
//! The table is part of the signal table's state (its lock: `sig::table`), so `fork` finds it still. A `fork` child has no timer; `exec` hands the
//! time left on `alarm` to the program.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use clockmodel::page::{reconvert, Params};
use rt::abi::signals as sg;
use rt::sys;

use crate::errno;
use crate::fd::{Entry, Passing};
use crate::fdkinds::Special;
use crate::thread::Timespec;
use crate::wallclock;

/// The bit of a port key that says it is a timer's (no address has it).
pub(crate) const KEY_TIMER: u64 = 1 << 63;

const NS: u64 = 1_000_000_000;
const SIGALRM: c_int = 14;
const SIGXCPU: c_int = 24;
const SIGVTALRM: c_int = 26;
const SIGPROF: c_int = 27;
const EINVAL: c_int = 22;
const EAGAIN: c_int = 11;
const ENOTSUP: c_int = 95;
const DELAYTIMER_MAX: u64 = i32::MAX as u64;

const CLOCK_REALTIME: c_int = 0;
const CLOCK_MONOTONIC: c_int = 1;
const CLOCK_PROCESS_CPUTIME_ID: c_int = 2;
const CLOCK_THREAD_CPUTIME_ID: c_int = 3;
const CLOCK_BOOTTIME: c_int = 7;
pub(crate) const TIMER_ABSTIME: c_int = 1;

const SIGEV_SIGNAL: c_int = 0;
const SIGEV_NONE: c_int = 1;
const SIGEV_THREAD: c_int = 2;
const SIGEV_THREAD_ID: c_int = 4;

/// The timers that are no `timer_t`: `setitimer`'s three and the CPU limit's two. The ids of `timer_create` start after them.
const ITIMER_REAL: u64 = 1;
const ITIMER_VIRTUAL: u64 = 2;
const ITIMER_PROF: u64 = 3;
const CPU_SOFT: u64 = 4;
const CPU_HARD: u64 = 5;
const FIRST_ID: u64 = 16;

#[derive(Clone, Copy)]
enum Clock {
    /// The monotonic clock, and the wall clock for a time that is not absolute.
    Mono,
    Real,
    ProcessCpu,
    /// A thread's, by a handle to it (the table's own).
    ThreadCpu(u64),
}

#[derive(Clone, Copy)]
enum Notify {
    Signal(c_int),
    ThreadId(c_int, u64),
    /// `SIGEV_THREAD`: the function, the new thread's stack size (0: the default), and its base priority and round-robin bit: the attribute
    /// object's where it asks for its own, else those of the thread that made the timer.
    Thread(extern "C" fn(usize), u64, (u8, bool)),
    /// `SIGEV_NONE`.
    Quiet,
    /// The hard CPU limit: the process is killed.
    Kill,
}

struct Timer {
    id: u64,
    handle: u64,
    clock: Clock,
    notify: Notify,
    value: usize,
    /// The clock page an absolute wall-clock time was turned under (`None`: nothing for a step to do).
    real: Option<Params>,
    overrun: c_int,
    /// Set with a time (a one-shot that has fired stays so).
    armed: bool,
    /// Its signal is pending and its expirations not yet taken.
    waiting: bool,
    /// The arrival's number of that (`sig::sent_now`): a real-time signal's instances are taken in order of arrival.
    since: u64,
    /// Expirations of a waiting timer that a step of the clock had to take before it armed the timer again.
    carry: u64,
    /// `SIGEV_THREAD`: an expiry whose thread the notifier has not made yet.
    due: bool,
}

/// What the taking of a timer's signal tells `siginfo_t` and `signalfd_siginfo`.
#[derive(Clone, Copy)]
pub(crate) struct Taken {
    pub(crate) value: usize,
    pub(crate) overrun: c_int,
}

/// A timerfd armed with an absolute wall-clock time, or one to be told of a step (`TFD_TIMER_CANCEL_ON_SET`). One process turns it: the one
/// that armed it, through its `exec`s ([`walls_take`], [`fd_adopt`]).
#[derive(Clone, Copy)]
pub(crate) struct Fd {
    pub(crate) handle: u64,
    /// The next expiry on the monotonic clock is read from the timer; this is the page it was turned under.
    pub(crate) under: Params,
    /// The period, to arm it again after a cancel.
    pub(crate) period: u64,
    pub(crate) cancel_on_set: bool,
    pub(crate) cancelled: bool,
    /// Cancelled: its next expiry on the monotonic clock, to arm it with after the read (`None`: it had none left).
    pub(crate) next: Option<u64>,
    /// An `exec` under way has handed it on: no step turns it here. The calls on the descriptor still find it, so that one that arms or
    /// closes it meanwhile replaces or drops it, and there is nothing to give back.
    pub(crate) handed: bool,
}

pub(crate) struct Timers {
    list: Vec<Timer>,
    fds: Vec<Fd>,
    next: u64,
}

impl Timers {
    pub(crate) const fn new() -> Timers {
        Timers {
            list: Vec::new(),
            fds: Vec::new(),
            next: FIRST_ID,
        }
    }

    pub(crate) fn count(&self) -> usize {
        self.list.len()
    }

    /// The thread the `i`th timer's signal waits on, if it is `sig` sent to one thread and not yet taken.
    pub(crate) fn waiting_on_thread(&self, i: usize, sig: c_int) -> Option<u64> {
        self.list.get(i).and_then(|t| match t.notify {
            Notify::ThreadId(s, tid) if s == sig && t.waiting => Some(tid),
            _ => None,
        })
    }

    fn at(&mut self, id: u64) -> Option<&mut Timer> {
        self.list.iter_mut().find(|t| t.id == id)
    }
}

/// The signals some timer waits to have taken: what a delivery looks at before it takes the table's lock.
static WAITING: AtomicU64 = AtomicU64::new(0);
/// How many timerfds the table holds (`Timers::fds`): a timerfd's read and close look before they take the table's lock.
static TRACKED: AtomicUsize = AtomicUsize::new(0);
/// The word the notifier thread of `SIGEV_THREAD` sleeps on.
static NOTIFY: AtomicU32 = AtomicU32::new(0);
/// Held by the notifier while it works (it may hold the heap's or a thread start's lock then), and by `fork` over the copy. **Lock order: before
/// the table's lock, the heap's and a thread start's; taken by these two alone.**
static NOTIFYING: crate::sync::Mutex<()> = crate::sync::Mutex::new(());

/// `fork`: the notifier is between two of its pieces of work for as long as the guard is held.
pub(crate) fn quiet_notifier() -> crate::sync::MutexGuard<'static, ()> {
    NOTIFYING.lock()
}
/// The CPU limit, seconds (`u64::MAX`: none).
static CPU_LIMIT: [AtomicU64; 2] = [AtomicU64::new(u64::MAX), AtomicU64::new(u64::MAX)];

fn bit(sig: c_int) -> u64 {
    1u64 << (sig - 1)
}

/// The CPU time, in ns, of the clock.
fn cpu_now(clock: Clock) -> u64 {
    match clock {
        Clock::ProcessCpu => {
            sys::process_cpu_ns(crate::compat::my_process().unwrap_or(0)).a1 as u64
        }
        Clock::ThreadCpu(h) => sys::thread_cpu_ns(h).a1 as u64,
        _ => sys::clock_ns(),
    }
}

fn signal_of(n: Notify) -> Option<c_int> {
    match n {
        Notify::Signal(s) | Notify::ThreadId(s, _) => Some(s),
        _ => None,
    }
}

// ---- one timer ----

/// A new timer with `id`, its object bound to the signal thread's port (not armed). The errno of a refusal.
fn make(id: u64, clock: Clock, notify: Notify, value: usize) -> Result<Timer, c_int> {
    // (the port must exist before the table's lock is taken; a `vfork` child makes none)
    crate::sigthread::need(false).map_err(|_| EAGAIN)?;
    make_on_port(id, clock, notify, value)
}

/// [`make`] once the signal thread's port is there. Its calls do not wait, so a caller may hold the table's lock.
fn make_on_port(id: u64, clock: Clock, notify: Notify, value: usize) -> Result<Timer, c_int> {
    let r = sys::timer_create();
    if r.status != 0 {
        return Err(EAGAIN);
    }
    let handle = r.a1 as u64;
    if !matches!(notify, Notify::Quiet) && !crate::sigthread::watch_timer(handle, key(id)) {
        sys::handle_close(handle);
        return Err(EAGAIN);
    }
    Ok(Timer {
        id,
        handle,
        clock,
        notify,
        value,
        real: None,
        overrun: 0,
        armed: false,
        waiting: false,
        since: 0,
        carry: 0,
        due: false,
    })
}

fn key(id: u64) -> u64 {
    KEY_TIMER | id
}

/// `(time left, interval)` in ns; a timer that is not armed has none left.
fn left(t: &Timer) -> (u64, u64) {
    let Ok(r) = sys::timer_record(t.handle) else {
        return (0, 0);
    };
    if r.armed == 0 {
        return (0, r.period);
    }
    let now = cpu_now(t.clock);
    let mut next = r.deadline;
    if next <= now && r.period != 0 {
        next = next.saturating_add(((now - next) / r.period + 1).saturating_mul(r.period));
    }
    (next.saturating_sub(now).max(1), r.period)
}

/// Arm (`value` 0: disarm) with a time that is absolute on the timer's clock if `abs`. False if the kernel refused.
fn arm(t: &mut Timer, abs: bool, value: u64, period: u64) -> bool {
    let done = set(t, abs, value, period);
    // (after the set, which lowers the signal of the setting before)
    crate::sigthread::rearm_timer(key(t.id));
    done
}

fn set(t: &mut Timer, abs: bool, value: u64, period: u64) -> bool {
    t.waiting = false;
    t.carry = 0;
    t.due = false;
    t.overrun = 0;
    t.armed = value != 0;
    if t.armed {
        TO_ASK.store(true, Ordering::SeqCst);
    }
    t.real = None;
    if value == 0 {
        return sys::timer_cancel(t.handle).status == 0;
    }
    let at = |base: u64| {
        if abs {
            value
        } else {
            base.saturating_add(value).min(u64::MAX - 1)
        }
    };
    match t.clock {
        Clock::Mono => sys::timer_set(t.handle, at(sys::clock_ns()).max(1), period, 0).status == 0,
        Clock::Real => {
            let deadline = if abs {
                let p = wallclock::params();
                t.real = Some(p);
                p.mono_of(value)
            } else {
                at(sys::clock_ns())
            };
            sys::timer_set(t.handle, deadline.max(1), period, 0).status == 0
        }
        Clock::ProcessCpu => {
            let Some(me) = crate::compat::my_process() else {
                return false;
            };
            sys::timer_set_cpu(t.handle, 2, me, at(cpu_now(t.clock)).max(1), period).status == 0
        }
        Clock::ThreadCpu(h) => {
            sys::timer_set_cpu(t.handle, 1, h, at(cpu_now(t.clock)).max(1), period).status == 0
        }
    }
}

fn close(t: &Timer) {
    sys::handle_close(t.handle);
    if let Clock::ThreadCpu(h) = t.clock {
        sys::handle_close(h);
    }
}

// ---- the signal thread's side ----

extern "C" fn notify_thread(arg: *mut c_void) -> *mut c_void {
    // SAFETY: the box `spawn_notify` made for this thread.
    let call = unsafe { alloc::boxed::Box::from_raw(arg.cast::<(extern "C" fn(usize), usize)>()) };
    (call.0)(call.1);
    core::ptr::null_mut()
}

/// Run `f(value)` on a thread made for it (detached, every signal blocked: the notifier's mask, which it inherits).
fn spawn_notify(f: extern "C" fn(usize), value: usize, stack: u64, sched: (u8, bool)) -> bool {
    let arg = alloc::boxed::Box::into_raw(alloc::boxed::Box::new((f, value)));
    if !crate::thread::start_detached(notify_thread, arg.cast(), stack, sched) {
        // (no room for a thread: this expiry's notification is lost, as on Linux)
        // SAFETY: no thread took the box.
        drop(unsafe { alloc::boxed::Box::from_raw(arg) });
        return false;
    }
    true
}

/// The thread that makes the `SIGEV_THREAD` ones, a library thread as the signal thread is: that one only marks the timer and wakes it, and so takes
/// no lock of the heap or of a thread's start, which a thread that faulted may hold.
extern "C" fn notifier(_arg: usize, _tid: usize) -> ! {
    loop {
        // (read before the look: a mark made after it changes the word, and the sleep returns)
        let seen = NOTIFY.load(Ordering::SeqCst);
        let entry = crate::sig::enter();
        let quiet = NOTIFYING.lock();
        let next = crate::sig::table()
            .timers()
            .list
            .iter_mut()
            .find_map(|t| match t.notify {
                Notify::Thread(f, stack, sched) if core::mem::take(&mut t.due) => {
                    Some((f, t.value, stack, sched))
                }
                _ => None,
            });
        match next {
            Some((f, value, stack, sched)) => {
                if !spawn_notify(f, value, stack, sched) && crate::thread::none_live() {
                    // (the program's last thread ended while this one was being made: nobody else is left to end the process)
                    drop(quiet);
                    drop(entry);
                    crate::stdlib::exit(0);
                }
            }
            None => {
                drop(quiet);
                drop(entry);
                sys::futex_wait(NOTIFY.as_ptr(), seen, u64::MAX);
            }
        }
    }
}

/// Mark that `id`'s signal is pending with its expirations to be taken (the table's lock is held).
fn wait_to_be_taken(timers: &mut Timers, id: u64, sig: c_int) {
    if let Some(t) = timers.at(id) {
        if !t.waiting {
            t.since = crate::sig::sent_now();
        }
        t.waiting = true;
        WAITING.fetch_or(bit(sig), Ordering::SeqCst);
    }
}

/// The reports of a timer the signal thread has had: what a test reads to say that a blocked periodic signal costs no wake at each period.
static REPORTS: AtomicU64 = AtomicU64::new(0);

#[no_mangle]
pub extern "C" fn __os_timer_reports() -> u64 {
    REPORTS.load(Ordering::Relaxed)
}

/// Some timer may have a signal that is due and not pending: set as one is armed or its signal taken, cleared by a look that finds none to ask, both
/// under the table's lock. Clear, a look costs one load.
static TO_ASK: AtomicBool = AtomicBool::new(false);

/// What a test hook makes the signal thread wait before it hears a report, in milliseconds.
static HOLD_MS: AtomicU64 = AtomicU64::new(0);

/// The signal thread's next reports are heard late by `ms` each (0: at once).
#[no_mangle]
pub extern "C" fn __os_timer_hold(ms: u64) {
    HOLD_MS.store(ms, Ordering::SeqCst);
}

/// A report on the signal thread's port.
pub(crate) fn reported(key: u64) {
    REPORTS.fetch_add(1, Ordering::Relaxed);
    let ms = HOLD_MS.load(Ordering::SeqCst);
    if ms != 0 {
        let until = sys::clock_get() + ms;
        let never = AtomicU32::new(0);
        while sys::clock_get() < until {
            sys::futex_wait(never.as_ptr(), 0, until);
        }
    }
    fired(key);
}

/// An expired timer's signal is pending from its expiry, whether or not the signal thread has had its turn: called by what asks which signals are
/// pending (an unblocking, `sigpending`, a wait, a change of disposition), which would otherwise miss one that is due. One record call for each armed
/// timer that raises a signal and is not pending already.
pub(crate) fn catch_up() {
    if !TO_ASK.load(Ordering::SeqCst) || crate::spawn::in_vfork_child() {
        return;
    }
    // (one at a time: `fired` takes the lock itself, and may let go of it to interrupt a thread)
    let mut after = 0;
    loop {
        let (id, due) = {
            let mut h = crate::sig::table();
            let next = h
                .timers()
                .list
                .iter()
                .filter(|t| t.id > after && t.armed && !t.waiting && signal_of(t.notify).is_some())
                .min_by_key(|t| t.id);
            let Some(t) = next else {
                if after == 0 {
                    TO_ASK.store(false, Ordering::SeqCst);
                }
                return;
            };
            let due = sys::timer_record(t.handle).is_ok_and(|r| r.expirations != 0);
            (t.id, due)
        };
        after = id;
        if due {
            fired(key(id));
        }
    }
}

/// The signal thread was told that the timer of `key` has expirations. The signal is made pending under the same hold of the lock as the mark that it
/// waits to be taken, so no taking falls between.
fn fired(key: u64) {
    let id = key & !KEY_TIMER;
    let mut h = crate::sig::table();
    let Some(t) = h.timers().at(id) else {
        return;
    };
    let (handle, clock, notify) = (t.handle, t.clock, t.notify);
    let Ok(r) = sys::timer_record(handle) else {
        return;
    };
    // (a report of a setting that is gone: there is nothing to take)
    if r.expirations == 0 {
        crate::sigthread::rearm_timer(key);
        return;
    }
    // (the kernel fires the timers on a thread that ends, whatever their time; POSIX's are simply gone. A real expiry is never before its time)
    if let Clock::ThreadCpu(th) = clock {
        let cpu = sys::thread_cpu_ns(th);
        if cpu.status != 0 || (cpu.a1 as u64) < r.deadline {
            sys::timer_take(handle);
            crate::sigthread::rearm_timer(key);
            return;
        }
    }
    match notify {
        Notify::Signal(s) => {
            wait_to_be_taken(h.timers(), id, s);
            crate::sig::post_held(&mut h, s);
            drop(h);
            crate::reactor::changed();
        }
        Notify::ThreadId(s, tid) => {
            if crate::sigsend::by_tid(&mut h, tid).is_some() {
                wait_to_be_taken(h.timers(), id, s);
                crate::sig::send_timer_held(h, s, tid);
            }
            // (else the thread has ended: its signal is nobody's, and the binding stays disarmed so a periodic one wakes nobody)
        }
        Notify::Thread(..) => {
            let n = sys::timer_take(handle).a1 as u64;
            crate::sigthread::rearm_timer(key);
            if let Some(t) = h.timers().at(id) {
                // (the notifier has not made the last one's thread: these are that call's overrun too)
                let over = if t.due {
                    (t.overrun as u64).saturating_add(n)
                } else {
                    n.saturating_sub(1)
                };
                t.overrun = over.min(DELAYTIMER_MAX) as c_int;
                t.due = true;
            }
            drop(h);
            NOTIFY.fetch_add(1, Ordering::SeqCst);
            sys::futex_wake(NOTIFY.as_ptr(), u32::MAX);
        }
        Notify::Quiet => {}
        Notify::Kill => {
            drop(h);
            crate::sig::terminate(9);
        }
    }
}

/// The wall clock has stepped: arm again what was armed for a wall-clock time, and cancel what asked to be told.
pub(crate) fn stepped() {
    let mut h = crate::sig::table();
    // (read under the lock an arming takes: none is turned back to an older clock)
    let new = wallclock::params();
    let timers = h.timers();
    for t in &mut timers.list {
        let Some(old) = t.real else {
            continue;
        };
        t.real = Some(new);
        // (arming lowers the count, and a signal that is pending has it still to tell)
        if t.waiting {
            t.carry = t.carry.saturating_add(sys::timer_take(t.handle).a1 as u64);
        }
        rearm(t.handle, &old, &new);
    }
    for f in &mut timers.fds {
        turn(f, &new);
    }
}

/// A timerfd under the clock as it is `new`: nothing for one already turned to it.
fn turn(f: &mut Fd, new: &Params) {
    if f.handed {
        return;
    }
    let old = core::mem::replace(&mut f.under, *new);
    if old.generation == new.generation {
        return;
    }
    if f.cancel_on_set {
        f.next = if f.cancelled {
            f.next.map(|n| reconvert(n, &old, new))
        } else {
            sys::timer_record(f.handle)
                .ok()
                .filter(|r| r.armed != 0)
                .map(|r| reconvert(r.deadline, &old, new))
        };
        f.cancelled = true;
        // (readable now: the read says ECANCELED)
        sys::timer_set(f.handle, 1, 0, rt::abi::timer::SLACK_KEEP);
    } else {
        rearm(f.handle, &old, new);
    }
}

/// An armed timer's next expiry (for a periodic one, the first not yet taken), turned again: one that is past under the new clock fires at once,
/// with the periods the step passed over counted.
fn rearm(handle: u64, old: &Params, new: &Params) {
    let Ok(r) = sys::timer_record(handle) else {
        return;
    };
    if r.armed == 0 {
        return;
    }
    sys::timer_set(
        handle,
        reconvert(r.deadline, old, new).max(1),
        r.period,
        rt::abi::timer::SLACK_KEEP,
    );
}

// ---- the taking of a signal ----

/// A timer waits for the taking of `sig`.
pub(crate) fn any_waiting(sig: c_int) -> bool {
    WAITING.load(Ordering::SeqCst) & bit(sig) != 0
}

/// `sig` has been taken from a pending set (by a handler, a wait or a `signalfd`, or dropped): take the expirations of the timers that raised it
/// there, the process's set (`from`: `None`) or a thread's alone (its id). The first one's value, for `siginfo_t`. The caller holds the table's lock,
/// the same hold as the taking: an expiry that comes after pends the signal again, with its own timer's mark.
pub(crate) fn taken_in(timers: &mut Timers, sig: c_int, from: Option<u64>) -> Option<Taken> {
    if WAITING.load(Ordering::SeqCst) & bit(sig) == 0 {
        return None;
    }
    let mut taken = None;
    let mut others = false;
    for t in &mut timers.list {
        if !t.waiting || signal_of(t.notify) != Some(sig) {
            continue;
        }
        if thread_of(t.notify) != from {
            others = true;
            continue;
        }
        let this = take_expirations(t);
        taken = taken.or(this);
    }
    if !others {
        WAITING.fetch_and(!bit(sig), Ordering::SeqCst);
    }
    taken
}

/// The oldest timer waiting for the taking of `sig` from the process's set (`from`: `None`) or a thread's: its arrival and id.
pub(crate) fn oldest_waiting(timers: &Timers, sig: c_int, from: Option<u64>) -> Option<(u64, u64)> {
    if !any_waiting(sig) {
        return None;
    }
    timers
        .list
        .iter()
        .filter(|t| t.waiting && signal_of(t.notify) == Some(sig) && thread_of(t.notify) == from)
        .map(|t| (t.since, t.id))
        .min()
}

/// Take the expirations of the timer `id` alone: each timer's expiry of a real-time signal is an instance of its own.
pub(crate) fn take_one_timer(timers: &mut Timers, sig: c_int, id: u64) -> Option<Taken> {
    let taken = timers.at(id).and_then(take_expirations);
    if !timers
        .list
        .iter()
        .any(|t| t.waiting && signal_of(t.notify) == Some(sig))
    {
        WAITING.fetch_and(!bit(sig), Ordering::SeqCst);
    }
    taken
}

fn thread_of(notify: Notify) -> Option<u64> {
    match notify {
        Notify::ThreadId(_, tid) => Some(tid),
        _ => None,
    }
}

/// The signal of `t` is taken: its expirations, and what they tell.
fn take_expirations(t: &mut Timer) -> Option<Taken> {
    t.waiting = false;
    TO_ASK.store(true, Ordering::SeqCst);
    let n = (sys::timer_take(t.handle).a1 as u64).saturating_add(core::mem::take(&mut t.carry));
    // (after the taking: the next expiry raises the signal again)
    crate::sigthread::rearm_timer(key(t.id));
    if n == 0 {
        return None;
    }
    t.overrun = (n - 1).min(DELAYTIMER_MAX) as c_int;
    // (`alarm` and `setitimer` have no value to tell)
    (t.id >= FIRST_ID).then_some(Taken {
        value: t.value,
        overrun: t.overrun,
    })
}

// ---- alarm, setitimer and the CPU limit ----

fn itimer_of(which: c_int) -> Option<(u64, Clock, c_int)> {
    Some(match which {
        0 => (ITIMER_REAL, Clock::Mono, SIGALRM),
        // (the kernel counts a thread's CPU time whole: the virtual timer is the profiling one with its own signal)
        1 => (ITIMER_VIRTUAL, Clock::ProcessCpu, SIGVTALRM),
        2 => (ITIMER_PROF, Clock::ProcessCpu, SIGPROF),
        _ => return None,
    })
}

/// Make the built-in timer `id`, once. (A timer is kept for the life of the process.)
fn need_builtin(id: u64, clock: Clock, notify: Notify) -> Result<(), c_int> {
    if crate::sig::table().timers().at(id).is_some() {
        return Ok(());
    }
    crate::sigthread::need(false).map_err(|_| EAGAIN)?;
    let mut h = crate::sig::table();
    let timers = h.timers();
    // (another thread may have made it meanwhile; made under the lock, so two never bind the one key)
    if timers.at(id).is_some() {
        return Ok(());
    }
    timers.list.try_reserve(1).map_err(|_| EAGAIN)?;
    timers.list.push(make_on_port(id, clock, notify, 0)?);
    Ok(())
}

/// `alarm`'s timer, made when `SIGALRM` gets a handler: `alarm` cannot say that it failed, and `sigaction` can.
pub(crate) fn need_alarm() -> Result<(), c_int> {
    if crate::spawn::in_vfork_child() {
        return Ok(());
    }
    need_builtin(ITIMER_REAL, Clock::Mono, Notify::Signal(SIGALRM))
}

/// Set the built-in timer `id` to `value` and `period` (ns, relative unless `abs`): what it had. A timer is made at its first use and kept.
fn set_builtin(
    id: u64,
    clock: Clock,
    notify: Notify,
    abs: bool,
    value: u64,
    period: u64,
) -> Result<(u64, u64), c_int> {
    if value != 0 {
        need_builtin(id, clock, notify)?;
    }
    let mut h = crate::sig::table();
    let timers = h.timers();
    let Some(t) = timers.at(id) else {
        return if value == 0 { Ok((0, 0)) } else { Err(EAGAIN) };
    };
    let was = left(t);
    if !arm(t, abs, value, if value == 0 { 0 } else { period }) {
        return Err(EAGAIN);
    }
    Ok(was)
}

fn builtin_left(id: u64) -> (u64, u64) {
    let mut h = crate::sig::table();
    h.timers().at(id).map_or((0, 0), |t| left(t))
}

#[no_mangle]
pub extern "C" fn alarm(seconds: u32) -> u32 {
    let _entry = crate::sig::enter();
    let was = set_builtin(
        ITIMER_REAL,
        Clock::Mono,
        Notify::Signal(SIGALRM),
        false,
        u64::from(seconds) * NS,
        0,
    )
    // (`alarm` has no failure to return: with no room for its timer, and no handler that had it made, `errno` alone says so)
    .map_or_else(
        |e| {
            errno::set(e);
            0
        },
        |w| w.0,
    );
    was.div_ceil(NS).min(u64::from(u32::MAX)) as u32
}

/// What `exec` hands the program it starts: `alarm`'s (`setitimer(ITIMER_REAL)`) next expiry on the monotonic clock and its interval. The timer is
/// disarmed here, before the start, so it cannot expire both in this process and in the program; [`alarm_inherit`] arms it again if the start fails.
pub(crate) fn alarm_take() -> Option<(u64, u64)> {
    let mut h = crate::sig::table();
    let t = h.timers().at(ITIMER_REAL)?;
    let r = sys::timer_record(t.handle).ok()?;
    // (one that expired and was not yet told of is passed on: its past time fires at once in the program)
    if r.armed == 0 && (t.waiting || r.expirations == 0) {
        return None;
    }
    let mut next = r.deadline;
    // (one whose signal is pending already is passed on as it is: the program's timer starts at the next)
    let now = sys::clock_ns();
    if t.waiting && r.period != 0 && next <= now {
        next = next.saturating_add(((now - next) / r.period + 1).saturating_mul(r.period));
    }
    sys::timer_cancel(t.handle);
    Some((next.max(1), r.period))
}

/// The program started by `exec` takes it over (start-up): `deadline` on the monotonic clock, which is the machine's.
pub(crate) fn alarm_inherit(deadline: u64, period: u64) {
    let _ = set_builtin(
        ITIMER_REAL,
        Clock::Mono,
        Notify::Signal(SIGALRM),
        true,
        deadline,
        period,
    );
}

/// `exec` has started the program: this process's timers are over (POSIX).
pub(crate) fn release_for_exec() {
    let mut h = crate::sig::table();
    for t in &mut h.timers().list {
        arm(t, false, 0, 0);
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timeval {
    sec: i64,
    usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Itimerval {
    interval: Timeval,
    value: Timeval,
}

fn tv_ns(t: &Timeval) -> Option<u64> {
    let s = u64::try_from(t.sec).ok()?;
    let u = u64::try_from(t.usec).ok().filter(|&u| u < 1_000_000)?;
    Some(s.saturating_mul(NS).saturating_add(u * 1000))
}

fn ns_tv(ns: u64) -> Timeval {
    let us = ns.div_ceil(1000);
    Timeval {
        sec: (us / 1_000_000) as i64,
        usec: (us % 1_000_000) as i64,
    }
}

fn pair_tv((value, period): (u64, u64)) -> Itimerval {
    Itimerval {
        interval: ns_tv(period),
        value: ns_tv(value),
    }
}

fn fail(e: c_int) -> c_int {
    errno::set(e);
    -1
}

#[no_mangle]
pub unsafe extern "C" fn setitimer(
    which: c_int,
    new: *const Itimerval,
    old: *mut Itimerval,
) -> c_int {
    let _entry = crate::sig::enter();
    let Some((id, clock, sig)) = itimer_of(which) else {
        return fail(EINVAL);
    };
    let was = if new.is_null() {
        builtin_left(id)
    } else {
        // SAFETY: the caller's `itimerval`.
        let n = unsafe { *new };
        let (Some(value), Some(period)) = (tv_ns(&n.value), tv_ns(&n.interval)) else {
            return fail(EINVAL);
        };
        match set_builtin(id, clock, Notify::Signal(sig), false, value, period) {
            Ok(w) => w,
            Err(e) => return fail(e),
        }
    };
    if !old.is_null() {
        // SAFETY: the caller's `itimerval`.
        unsafe { *old = pair_tv(was) };
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn getitimer(which: c_int, cur: *mut Itimerval) -> c_int {
    let _entry = crate::sig::enter();
    let Some((id, ..)) = itimer_of(which) else {
        return fail(EINVAL);
    };
    let v = builtin_left(id);
    // SAFETY: the caller's `itimerval`.
    unsafe { *cur = pair_tv(v) };
    0
}

/// `RLIMIT_CPU`: the soft and hard limits in seconds (`u64::MAX`: none).
pub(crate) fn cpu_limits() -> (u64, u64) {
    (
        CPU_LIMIT[0].load(Ordering::Relaxed),
        CPU_LIMIT[1].load(Ordering::Relaxed),
    )
}

/// `setrlimit(RLIMIT_CPU)`: `SIGXCPU` at the soft limit and every second after it, and the process killed at the hard one. The hard one only goes
/// down.
pub(crate) fn set_cpu_limits(soft: u64, hard: u64) -> Result<(), c_int> {
    if soft > hard {
        return Err(EINVAL);
    }
    if hard > CPU_LIMIT[1].load(Ordering::Relaxed) {
        return Err(1);
    }
    CPU_LIMIT[0].store(soft, Ordering::Relaxed);
    CPU_LIMIT[1].store(hard, Ordering::Relaxed);
    arm_cpu_limits()
}

fn arm_cpu_limits() -> Result<(), c_int> {
    let (soft, hard) = cpu_limits();
    // (a limit of no seconds is due at once)
    let at = |s: u64| {
        if s == u64::MAX {
            0
        } else {
            s.saturating_mul(NS).max(1)
        }
    };
    set_builtin(
        CPU_SOFT,
        Clock::ProcessCpu,
        Notify::Signal(SIGXCPU),
        true,
        at(soft),
        NS,
    )?;
    set_builtin(CPU_HARD, Clock::ProcessCpu, Notify::Kill, true, at(hard), 0)?;
    Ok(())
}

// ---- timer_create and its family ----

#[repr(C)]
pub struct SigEvent {
    value: usize,
    signo: c_int,
    notify: c_int,
    /// `sigev_notify_thread_id`, or the function (its first 4 bytes, read as the id only for `SIGEV_THREAD_ID`).
    un: [usize; 6],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Itimerspec {
    interval: [i64; 2],
    value: [i64; 2],
}

pub(crate) fn ns_of(t: [i64; 2]) -> Option<u64> {
    let s = u64::try_from(t[0]).ok()?;
    let n = u64::try_from(t[1]).ok().filter(|&n| n < NS)?;
    Some(s.saturating_mul(NS).saturating_add(n))
}

fn spec((value, period): (u64, u64)) -> Itimerspec {
    let t = |ns: u64| [(ns / NS) as i64, (ns % NS) as i64];
    Itimerspec {
        interval: t(period),
        value: t(value),
    }
}

#[no_mangle]
pub unsafe extern "C" fn timer_create(
    clockid: c_int,
    event: *const SigEvent,
    out: *mut u64,
) -> c_int {
    let _entry = crate::sig::enter();
    // SAFETY: the caller's `sigevent` (null: SIGALRM, with the timer's id for its value).
    let ev = (!event.is_null()).then(|| unsafe { &*event });
    let notify = match ev {
        None => Notify::Signal(SIGALRM),
        Some(e) => match e.notify {
            SIGEV_NONE => Notify::Quiet,
            SIGEV_SIGNAL | SIGEV_THREAD_ID if !(1..=64).contains(&e.signo) => return fail(EINVAL),
            SIGEV_SIGNAL => Notify::Signal(e.signo),
            SIGEV_THREAD_ID => Notify::ThreadId(e.signo, e.un[0] as u32 as u64),
            SIGEV_THREAD => {
                if e.un[0] == 0 {
                    return fail(EINVAL);
                }
                // SAFETY: a function the program named, of one `union sigval`.
                let f: extern "C" fn(usize) = unsafe { core::mem::transmute(e.un[0]) };
                let attr = e.un[1] as *const crate::thread::Attr;
                // SAFETY: the caller's attribute object, or null.
                let stack = unsafe { crate::thread::stack_size_of(attr) };
                // SAFETY: as above.
                let explicit = unsafe { crate::thread::explicit_sched_of(attr) };
                match crate::sched::for_a_thread(explicit) {
                    Ok(sched) => Notify::Thread(f, stack, sched),
                    Err(e) => return fail(e),
                }
            }
            _ => return fail(EINVAL),
        },
    };
    let clock = match clockid {
        CLOCK_REALTIME => Clock::Real,
        CLOCK_MONOTONIC | CLOCK_BOOTTIME => Clock::Mono,
        CLOCK_PROCESS_CPUTIME_ID => Clock::ProcessCpu,
        CLOCK_THREAD_CPUTIME_ID => {
            let h = sys::thread_self();
            if h.status != 0 {
                return fail(EAGAIN);
            }
            Clock::ThreadCpu(h.a1 as u64)
        }
        _ => return fail(EINVAL),
    };
    let id = {
        let mut h = crate::sig::table();
        let t = h.timers();
        t.next += 1;
        t.next
    };
    let value = ev.map_or(id as usize, |e| e.value);
    // (the notifier creates threads at times of its own: the streams are locked from here, on the program's thread)
    if matches!(notify, Notify::Thread(..)) {
        crate::thread::set_threaded(true);
    }
    let made = if matches!(notify, Notify::Thread(..))
        && crate::sigthread::need_notifier(notifier).is_err()
    {
        Err(EAGAIN)
    } else {
        make(id, clock, notify, value)
    };
    let t = match made {
        Ok(t) => t,
        Err(e) => {
            if let Clock::ThreadCpu(h) = clock {
                sys::handle_close(h);
            }
            return fail(e);
        }
    };
    {
        let mut h = crate::sig::table();
        // (every thread of the process is on the map once `make` has run)
        let stranger = matches!(t.notify, Notify::ThreadId(_, tid) if crate::sigsend::by_tid(&mut h, tid).is_none());
        let timers = h.timers();
        if stranger || timers.list.try_reserve(1).is_err() {
            drop(h);
            close(&t);
            return fail(if stranger { EINVAL } else { EAGAIN });
        }
        timers.list.push(t);
    }
    // (the program's memory is written with no lock held)
    // SAFETY: the caller's `timer_t`.
    unsafe { *out = id };
    0
}

#[no_mangle]
pub extern "C" fn timer_delete(id: u64) -> c_int {
    let _entry = crate::sig::enter();
    let gone = {
        let mut h = crate::sig::table();
        let timers = h.timers();
        match timers
            .list
            .iter()
            .position(|t| t.id == id && id >= FIRST_ID)
        {
            Some(i) => Some(timers.list.swap_remove(i)),
            None => None,
        }
    };
    match gone {
        Some(t) => {
            close(&t);
            0
        }
        None => fail(EINVAL),
    }
}

/// `f` of the `timer_create`d timer `id`.
fn with_timer<R>(id: u64, f: impl FnOnce(&mut Timer) -> R) -> Option<R> {
    let mut h = crate::sig::table();
    h.timers().at(id).filter(|_| id >= FIRST_ID).map(f)
}

#[no_mangle]
pub unsafe extern "C" fn timer_settime(
    id: u64,
    flags: c_int,
    new: *const Itimerspec,
    old: *mut Itimerspec,
) -> c_int {
    let _entry = crate::sig::enter();
    // SAFETY: the caller's `itimerspec`.
    let n = unsafe { *new };
    let value = ns_of(n.value);
    // (the interval of a disarming is not looked at)
    let period = if value == Some(0) {
        Some(0)
    } else {
        ns_of(n.interval)
    };
    let (Some(value), Some(period)) = (value, period) else {
        return fail(EINVAL);
    };
    let r = with_timer(id, |t| {
        let was = left(t);
        arm(t, flags & TIMER_ABSTIME != 0, value, period).then_some(was)
    });
    match r {
        Some(Some(was)) => {
            if !old.is_null() {
                // SAFETY: the caller's `itimerspec`.
                unsafe { *old = spec(was) };
            }
            0
        }
        Some(None) => fail(EINVAL),
        None => fail(EINVAL),
    }
}

#[no_mangle]
pub unsafe extern "C" fn timer_gettime(id: u64, cur: *mut Itimerspec) -> c_int {
    let _entry = crate::sig::enter();
    match with_timer(id, |t| left(t)) {
        Some(v) => {
            // SAFETY: the caller's `itimerspec`.
            unsafe { *cur = spec(v) };
            0
        }
        None => fail(EINVAL),
    }
}

#[no_mangle]
pub extern "C" fn timer_getoverrun(id: u64) -> c_int {
    let _entry = crate::sig::enter();
    match with_timer(id, |t| t.overrun) {
        Some(n) => n,
        None => fail(EINVAL),
    }
}

// ---- timerfd ----

/// `timerfd_settime`: with `Some((wall, period, cancel_on_set))`, an absolute wall-clock time, the timer is armed here (under the lock a step's
/// turning takes, so no step falls between) and remembered; with `None` it is forgotten, and the caller arms or disarms it. The status of the arming.
pub(crate) fn fd_arm(handle: u64, real: Option<(u64, u64, bool)>) -> Result<(), c_int> {
    if real.is_some() {
        // (the signal thread hears the step)
        crate::sigthread::need(false).map_err(|_| EAGAIN)?;
    }
    if real.is_none() && TRACKED.load(Ordering::SeqCst) == 0 {
        return Ok(());
    }
    let mut h = crate::sig::table();
    let fds = &mut h.timers().fds;
    fds.retain(|f| f.handle != handle);
    TRACKED.store(fds.len(), Ordering::SeqCst);
    let Some((wall, period, cancel_on_set)) = real else {
        return Ok(());
    };
    if fds.try_reserve(1).is_err() {
        return Err(12);
    }
    let under = wallclock::params();
    let due = under.mono_of(wall).max(1);
    if sys::timer_set(handle, due, period, rt::abi::timer::SLACK_KEEP).status != 0 {
        return Err(12);
    }
    fds.push(Fd {
        handle,
        under,
        period,
        cancel_on_set,
        cancelled: false,
        next: None,
        handed: false,
    });
    TRACKED.store(fds.len(), Ordering::SeqCst);
    Ok(())
}

/// The descriptor is closed.
pub(crate) fn fd_closed(handle: u64) {
    if TRACKED.load(Ordering::SeqCst) == 0 {
        return;
    }
    let mut h = crate::sig::table();
    let fds = &mut h.timers().fds;
    fds.retain(|f| f.handle != handle);
    TRACKED.store(fds.len(), Ordering::SeqCst);
}

/// A timerfd a step has cancelled and no read has told yet: what is left of it and its period, as they were asked for.
pub(crate) fn fd_left(handle: u64) -> Option<(u64, u64)> {
    if TRACKED.load(Ordering::SeqCst) == 0 {
        return None;
    }
    let mut h = crate::sig::table();
    let f = h
        .timers()
        .fds
        .iter()
        .find(|f| f.handle == handle && f.cancelled)?;
    Some(f.next.map_or((0, 0), |n| {
        (n.saturating_sub(sys::clock_ns()).max(1), f.period)
    }))
}

/// A read of the timerfd: whether a step has cancelled it since (the read is then `ECANCELED`, and the timer is armed as it was asked again).
pub(crate) fn fd_cancelled(handle: u64) -> bool {
    if TRACKED.load(Ordering::SeqCst) == 0 {
        return false;
    }
    let mut h = crate::sig::table();
    let Some(f) = h.timers().fds.iter_mut().find(|f| f.handle == handle) else {
        return false;
    };
    if !core::mem::take(&mut f.cancelled) {
        return false;
    }
    let next = f.next.take();
    sys::timer_cancel(handle);
    sys::timer_take(handle);
    // (one whose time the step passed expires at once, as Linux's; one that had expired stays so)
    if let Some(next) = next {
        sys::timer_set(handle, next.max(1), f.period, rt::abi::timer::SLACK_KEEP);
    }
    true
}

/// What `exec` takes of the timerfd `handle` for the program it starts: this process turns it no more, so that no step turns it twice.
/// [`fd_back`] has it turned here again if the start fails.
fn fd_take(handle: u64) -> Option<Fd> {
    if TRACKED.load(Ordering::SeqCst) == 0 {
        return None;
    }
    let mut h = crate::sig::table();
    let f = h
        .timers()
        .fds
        .iter_mut()
        .find(|f| f.handle == handle && !f.handed)?;
    let taken = *f;
    f.handed = true;
    Some(taken)
}

/// The start failed. A record still marked is as it was taken (but for a read's taking of a cancel), and a step since is acted on now; one
/// that a thread has armed or closed meanwhile is not marked.
fn fd_back(handle: u64) {
    let mut h = crate::sig::table();
    let new = wallclock::params();
    if let Some(f) = h
        .timers()
        .fds
        .iter_mut()
        .find(|f| f.handle == handle && f.handed)
    {
        f.handed = false;
        turn(f, &new);
    }
}

/// The wall-clock timerfds that an `exec` under way hands on. Dropped, the start having failed, they are this process's again.
#[derive(Default)]
pub(crate) struct Walls(Vec<(Arc<Special>, u64)>);

impl Walls {
    /// The program has them.
    pub(crate) fn gone(&mut self) {
        self.0.clear();
    }
}

impl Drop for Walls {
    fn drop(&mut self) {
        // (the description is held until its record is this process's again, so its handle is the same timer's)
        for (_held, handle) in self.0.drain(..) {
            fd_back(handle);
        }
    }
}

/// [`fd_take`] for each timerfd that crosses in `p`, which is told of them.
pub(crate) fn walls_take(p: &mut Passing) -> Result<Walls, c_int> {
    let mut held = Walls::default();
    for (number, e) in &p.entries {
        let (Entry::Special(sp), Ok(number)) = (e, u32::try_from(*number)) else {
            continue;
        };
        let Some(handle) = crate::fdkinds::timer_handle(sp) else {
            continue;
        };
        if number >= fdbundle::MAX_NUMBER {
            continue;
        }
        if held.0.try_reserve(1).is_err() || p.walls.try_reserve(1).is_err() {
            return Err(12);
        }
        // (a description at a second number has been taken)
        if let Some(f) = fd_take(handle) {
            held.0.push((sp.clone(), handle));
            p.walls.push((number, f));
        }
    }
    Ok(held)
}

/// This process turns `f` from now on (the program an `exec` started, at its start-up). A step since its reading is acted on here: the signal
/// thread tells of those that follow.
pub(crate) fn fd_adopt(mut f: Fd) {
    // (refused for room, as `alarm` at a start: the steps before now are acted on, and no later one is until a step heard by a thread
    // started since)
    let _ = crate::sigthread::need(false);
    let mut h = crate::sig::table();
    turn(&mut f, &wallclock::params());
    let fds = &mut h.timers().fds;
    if fds.try_reserve(1).is_ok() {
        fds.push(f);
    }
    TRACKED.store(fds.len(), Ordering::SeqCst);
}

// ---- fork ----

/// In a `fork` child (the table's lock held): no timer is its own. The handles it was given to the parent's are closed; a timerfd's stays with
/// its descriptor, which is shared.
pub(crate) fn fork_child(t: &mut Timers) {
    for x in t.list.drain(..) {
        close(&x);
    }
    t.fds.clear();
    TRACKED.store(0, Ordering::SeqCst);
    // SAFETY: the calling thread is the copy of the one that holds it over the `fork` (its guard is the parent's and is never dropped here).
    unsafe { NOTIFYING.force_unlock() };
    WAITING.store(0, Ordering::SeqCst);
}

/// In a `fork` child, its signal thread's turn: a CPU limit is inherited (and the child's CPU time starts at nothing).
pub(crate) fn fork_child_limits() {
    if crate::sig::has_handler(SIGALRM) {
        let _ = need_alarm();
    }
    if cpu_limits().1 != u64::MAX || cpu_limits().0 != u64::MAX {
        let _ = arm_cpu_limits();
    }
}

// ---- clocks ----

/// The clock's time in ns, or `None` for a clock there is not.
pub(crate) fn clock_now(clock: c_int) -> Option<u64> {
    Some(match clock {
        CLOCK_REALTIME | 5 => wallclock::real_ns(), // (5: REALTIME_COARSE)
        CLOCK_MONOTONIC | CLOCK_BOOTTIME | 4 | 6 => sys::clock_ns(), // (4: MONOTONIC_RAW, 6: MONOTONIC_COARSE)
        CLOCK_PROCESS_CPUTIME_ID => cpu_now(Clock::ProcessCpu),
        CLOCK_THREAD_CPUTIME_ID => sys::thread_cpu_ns(0).a1 as u64,
        _ => return None,
    })
}

#[no_mangle]
pub unsafe extern "C" fn clock_getres(clock: c_int, res: *mut Timespec) -> c_int {
    if !(0..=7).contains(&clock) {
        return fail(EINVAL);
    }
    if !res.is_null() {
        // SAFETY: the caller's `timespec`.
        unsafe {
            (*res).tv_sec = 0;
            (*res).tv_nsec = 1;
        }
    }
    0
}

/// The clock of another process's CPU time is not had (no handle to it); the caller's own is.
#[no_mangle]
pub unsafe extern "C" fn clock_getcpuclockid(pid: c_int, clock: *mut c_int) -> c_int {
    if pid != 0 && pid != crate::sig::getpid() {
        // (the error is the answer, not `errno`: ESRCH for no such process, EPERM for one that is not the caller)
        return if pid > 0 && crate::spawn::kill(pid, 0) == 0 {
            1
        } else {
            3
        };
    }
    // SAFETY: the caller's `clockid_t`.
    unsafe { *clock = CLOCK_PROCESS_CPUTIME_ID };
    0
}

/// `clock_nanosleep`: the error number is the answer (POSIX), not `errno`.
#[no_mangle]
pub unsafe extern "C" fn clock_nanosleep(
    clock: c_int,
    flags: c_int,
    req: *const Timespec,
    rem: *mut Timespec,
) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    // SAFETY: the caller's `timespec`.
    let (sec, nsec) = unsafe { ((*req).tv_sec, (*req).tv_nsec) };
    if clock == CLOCK_THREAD_CPUTIME_ID {
        return EINVAL;
    }
    // (the raw and coarse clocks are not slept on, as on Linux)
    if matches!(clock, 4..=6) {
        return ENOTSUP;
    }
    let Some(now) = clock_now(clock) else {
        return EINVAL;
    };
    if !(0..NS as i64).contains(&nsec) {
        return EINVAL;
    }
    let abs = flags & TIMER_ABSTIME != 0;
    let asked = if sec < 0 {
        if abs {
            0
        } else {
            return EINVAL;
        }
    } else {
        (sec as u64).saturating_mul(NS).saturating_add(nsec as u64)
    };
    let ms = |ns: u64| ns.div_ceil(1_000_000);
    let wait = if clock == CLOCK_PROCESS_CPUTIME_ID {
        return cpu_sleep(if abs {
            asked
        } else {
            now.saturating_add(asked)
        });
    } else if clock == CLOCK_REALTIME && abs {
        ms(asked).max(1) | wallclock::REAL
    } else if abs {
        ms(asked)
    } else if asked == 0 {
        0
    } else {
        // (+1: `clock_get` floors, so the sleep is never short)
        sys::clock_get() + ms(asked) + 1
    };
    let ended = match crate::sig::wait_any(&[], wait, false) {
        crate::sig::Wait::Interrupted => 4, // EINTR
        crate::sig::Wait::NoRoom => 12,
        _ => return 0,
    };
    if !abs && !rem.is_null() {
        let left = wait.saturating_sub(sys::clock_get());
        // SAFETY: the caller's `timespec`.
        unsafe {
            (*rem).tv_sec = (left / 1000) as i64;
            (*rem).tv_nsec = ((left % 1000) * 1_000_000) as _;
        }
    }
    ended
}

/// Sleep until the process's CPU time is `until` ns: a CPU clock's timer is waited for, so it takes other threads running to end.
fn cpu_sleep(until: u64) -> c_int {
    let Some(me) = crate::compat::my_process() else {
        return ENOTSUP;
    };
    let r = sys::timer_create();
    if r.status != 0 {
        return EAGAIN;
    }
    let h = r.a1 as u64;
    let set = sys::timer_set_cpu(h, 2, me, until.max(1), 0).status == 0;
    let w = set.then(|| crate::sig::wait_any(&[(h, sg::SIGNALED)], u64::MAX, false));
    sys::handle_close(h);
    match w {
        Some(crate::sig::Wait::Interrupted) => 4,
        Some(crate::sig::Wait::NoRoom) => 12,
        None => EAGAIN,
        _ => 0,
    }
}
