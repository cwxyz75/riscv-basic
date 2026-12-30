//! Getting a signal to a thread that runs (SGN4): the live threads and the choice among them, and the sending side.
//!
//! A sender marks the signal, sets the target's **poke** word (`waitcore::sigpoke`) and interrupts it. A thread in a library wait sees the word
//! before it sleeps (`libsys`'s cancellable stubs) and delivers on its way; a thread that runs the program's code is asked to stop at its return to
//! user mode, and the signal thread's watchdog (`sigthread.rs`) resolves the stop. **No walk over the threads**: a process signal goes to the first
//! thread if it can take it, else to one of those listed as having it unblocked ([`waitcore::choose`]).
//!
//! Everything here is called with the signal table's lock held ([`crate::sig::Held`]), which is also what keeps a target alive: a thread takes
//! itself off the list under it before it ends.

use core::ffi::c_int;
use core::sync::atomic::Ordering;

use falloc::FMap;
use rt::abi::signals as sg;
use rt::sys;
use rt::tls::SignalState;
use waitcore::choose::Choose;
use waitcore::sigpoke;

use crate::sig::{Held, SIG_DFL, SIG_IGN};

const ENOMEM: c_int = 12;

/// The live threads, under the signal table's lock. A thread is named by the address of its [`SignalState`].
pub(crate) struct Threads {
    /// For each signal, the threads (but the first) that had it unblocked.
    choose: Choose,
    /// By kernel thread id (`tgkill`): the first thread and every thread `pthread_create` made.
    tids: FMap<u64, usize>,
    /// The threads asleep in a blocking read of a signalfd: (the set, the thread) and how many reads deep (a handler may read the set the
    /// read it interrupted reads), and the same pairs the other way round, so that a thread that ends finds its own.
    readers: FMap<(usize, usize), u32>,
    reading: FMap<(usize, usize), ()>,
}

impl Threads {
    /// The threads of `tids`, as the addresses of their states.
    pub(crate) fn states(&self) -> impl Iterator<Item = usize> + '_ {
        self.tids.values().copied()
    }

    pub(crate) const fn new() -> Threads {
        Threads {
            choose: Choose::new(),
            tids: FMap::new(),
            readers: FMap::new(),
            reading: FMap::new(),
        }
    }
}

fn bit(sig: c_int) -> u64 {
    1u64 << (sig - 1)
}

/// # Safety
/// `at` names the state of a thread that is alive: one on the list, under the table's lock, or the calling thread's.
unsafe fn state<'a>(at: usize) -> &'a SignalState {
    // SAFETY: the caller's.
    unsafe { &*(at as *const SignalState) }
}

fn name(t: &SignalState) -> usize {
    core::ptr::from_ref(t) as usize
}

/// List `t` for the signals it does not block and is not listed for. The first thread is never listed (it is looked at first).
pub(crate) fn list(h: &mut Held<'_>, t: &SignalState) {
    if crate::sig::is_initial(t) || t.gone.load(Ordering::SeqCst) != 0 {
        return;
    }
    let listed = t.listed.load(Ordering::SeqCst);
    let more = !t.mask.load(Ordering::SeqCst) & !listed;
    if more != 0 {
        t.listed.store(listed | more, Ordering::SeqCst);
        h.threads().choose.list(name(t), more);
    }
}

/// The calling thread's mask went from `old` to what it is now: list it for what it unblocked, and give what it newly blocks and was pending for
/// the process to another thread. No lock is taken when there is neither.
pub(crate) fn masks_changed(old: u64) {
    let me = crate::sig::me();
    if rt::tls::current().is_none() || crate::spawn::in_vfork_child() {
        return;
    }
    let now = me.mask.load(Ordering::SeqCst);
    let unlisted = !crate::sig::is_initial(me) && !now & !me.listed.load(Ordering::SeqCst) != 0;
    let dropped = now & !old & crate::sig::process_pending();
    if !unlisted && dropped == 0 {
        return;
    }
    let mut h = crate::sig::table();
    list(&mut h, me);
    reroute(&mut h, dropped);
}

/// [`route`] each signal of `set` that is pending for the process.
pub(crate) fn reroute(h: &mut Held<'_>, set: u64) {
    let mut left = set & h.pending;
    while left != 0 {
        route(h, left.trailing_zeros() as c_int + 1);
        left &= left - 1;
    }
}

/// Record the first thread: its handle (made at the first asking, by that thread) and its id.
pub(crate) fn first_thread() {
    let me = crate::sig::me();
    if !crate::sig::is_initial(me)
        || me.handle.load(Ordering::SeqCst) != 0
        || crate::spawn::in_vfork_child()
    {
        return;
    }
    let r = sys::thread_self();
    if r.status != 0 {
        return; // (no room: signals reach this thread at its calls, as before)
    }
    let tid = crate::thread::my_tid();
    let mut h = crate::sig::table();
    let _ = h.threads().tids.try_insert(tid, name(me));
    me.handle.store(r.a1 as u64, Ordering::SeqCst);
    crate::sigthread::prepare(&mut h, me);
}

/// A thread `pthread_create` made, before it first runs: its state, `handle` (which is this module's from now) and id. `ENOMEM`: there is no room
/// (the handle stays the caller's).
pub(crate) fn register(t: &SignalState, handle: u64, tid: u64) -> Result<(), c_int> {
    let mut h = crate::sig::table();
    let threads = h.threads();
    threads.choose.register(name(t)).map_err(|_| ENOMEM)?;
    if threads.tids.try_insert(tid, name(t)).is_err() {
        threads.choose.unregister(name(t), 0);
        return Err(ENOMEM);
    }
    t.handle.store(handle, Ordering::SeqCst);
    // (what a delivery to it needs is made now, so that none needs memory: WN8)
    crate::sigthread::prepare(&mut h, t);
    list(&mut h, t);
    drop(h);
    if crate::sig::recount(t) {
        crate::pids::publish();
    }
    Ok(())
}

/// The thread `t` (the calling one, as it ends; or one that never ran) takes no more signals.
pub(crate) fn unregister(t: &SignalState, tid: u64) {
    let mut h = crate::sig::table();
    t.gone.store(1, Ordering::SeqCst);
    let listed = t.listed.swap(0, Ordering::SeqCst);
    let at = name(t);
    crate::sig::drop_queued(&mut h, t);
    let threads = h.threads();
    // (the first thread was never registered for the lists, nor one whose registration was refused: neither gives up room it did not take)
    if !crate::sig::is_initial(t) && threads.tids.get(&tid) == Some(&at) {
        threads.choose.unregister(at, listed);
    }
    if threads.tids.get(&tid) == Some(&at) {
        threads.tids.remove(&tid);
    }
    // (a `longjmp` out of a signalfd read leaves its entry: this thread's alone are looked at)
    while let Some(set) = threads
        .reading
        .range((at, 0)..=(at, usize::MAX))
        .next()
        .map(|(k, _)| k.1)
    {
        threads.reading.remove(&(at, set));
        threads.readers.remove(&(set, at));
    }
    // A stop asked for and not yet resolved (no other can be asked: the lock is held): taken back first, while the watchdog still
    // resolves it, so that a thread that parks on the way here is resumed by one of the two; then the word and the binding.
    // (the handle stays in the block until then: the watchdog reads it there)
    let handle = t.handle.load(Ordering::SeqCst);
    if t.stop.load(Ordering::SeqCst) == sigpoke::PENDING {
        sys::thread_resume_flags(handle, rt::abi::suspend_flags::AT_USER);
        if sigpoke::release_stop(&t.stop) {
            crate::sigthread::unbind_stop(t);
        }
    }
    crate::sigthread::drop_area(&mut h, t);
    t.handle.store(0, Ordering::SeqCst);
    if handle != 0 {
        sys::handle_close(handle);
    }
    // (what was routed here goes to another thread)
    reroute(&mut h, u64::MAX);
    drop(h);
    if crate::sig::recount(t) {
        crate::pids::publish();
    }
}

/// In a `fork` child: the first thread is the only one, and its handle is the parent's.
pub(crate) fn fork_child(h: &mut Held<'_>) {
    *h.threads() = Threads::new();
    let me = crate::sig::me();
    let old = me.handle.swap(0, Ordering::SeqCst);
    if old != 0 {
        sys::handle_close(old);
    }
    me.listed.store(0, Ordering::SeqCst);
    me.stop.store(sigpoke::IDLE, Ordering::SeqCst);
}

/// Tell the thread `t` to look: the word, then the interrupt. With `run` (a handler or an asynchronous cancellation is to run wherever it is) it is
/// also asked to stop at its return to user code.
pub(crate) fn kick(t: &SignalState, run: bool) {
    if name(t) == name(crate::sig::me()) {
        return;
    }
    let handle = t.handle.load(Ordering::SeqCst);
    if handle == 0 {
        return;
    }
    sys::thread_interrupt(handle);
    if run {
        crate::sigthread::stop(t, handle);
    }
}

/// Send the thread `t` the process's signal `sig`: mark, poke, interrupt, stop.
fn send_process(h: &mut Held<'_>, t: &SignalState, sig: c_int) {
    crate::sig::poke_for(h, t, bit(sig));
    kick(t, h.handler[sig as usize] > SIG_IGN);
}

/// A thread that does not block `sig`, if there is one: the first thread if it can, else one of those listed as having it unblocked.
pub(crate) fn open_thread<'a>(h: &mut Held<'_>, sig: c_int) -> Option<&'a SignalState> {
    let first = crate::sig::initial();
    let open = |t: &SignalState| {
        t.gone.load(Ordering::SeqCst) == 0 && t.mask.load(Ordering::SeqCst) & bit(sig) == 0
    };
    match first {
        Some(t) if open(t) => Some(t),
        _ => h
            .threads()
            .choose
            .pick(sig as u32, |at| {
                // SAFETY: a thread on a list is alive under the lock.
                let t = unsafe { state(at) };
                if open(t) {
                    return true;
                }
                // (unmarked first, the mask read again after: a thread that unblocks meanwhile finds itself unlisted and lists itself,
                // or is seen here and kept)
                t.listed.fetch_and(!bit(sig), Ordering::SeqCst);
                let ok = open(t);
                if ok {
                    t.listed.fetch_or(bit(sig), Ordering::SeqCst);
                }
                ok
            })
            // SAFETY: as above.
            .map(|at| unsafe { state(at) }),
    }
}

/// `sig` is pending for the process: give it to a thread that can take it. With none it stays pending, and the call that unblocks it takes it (or
/// `sigwait`, which the change bell wakes).
pub(crate) fn route(h: &mut Held<'_>, sig: c_int) {
    if h.pending & bit(sig) == 0 || rt::tls::current().is_none() || crate::spawn::in_vfork_child() {
        return;
    }
    let Some(t) = open_thread(h, sig) else {
        return;
    };
    let mine = name(t) == name(crate::sig::me());
    match h.handler[sig as usize] {
        SIG_IGN => {}
        // (a default that ends the process ends it wherever the chosen thread is; the calling thread's own goes on to `deliver`)
        SIG_DFL => {
            use cfmt::sigtab::Action;
            match cfmt::sigtab::default_action(sig) {
                Action::Terminate | Action::Abort if !mine => crate::sig::terminate(sig),
                Action::Terminate | Action::Abort | Action::Stop => send_process(h, t, sig),
                Action::Ignore | Action::Continue => {}
            }
        }
        _ => send_process(h, t, sig),
    }
}

/// `sig` (0: nothing) for the thread `t` alone, from `pthread_kill` and `tgkill`. True: the default action stops the process, which the caller
/// does with no lock held. A timer's (`timer`) is made pending even if it is ignored: its taking arms the timer's report again, and the thread's
/// next entry to the library takes it and drops it.
pub(crate) fn send_thread(h: &mut Held<'_>, t: &SignalState, sig: c_int, timer: bool) -> bool {
    if sig == 0 || t.gone.load(Ordering::SeqCst) != 0 {
        return false;
    }
    let blocked = t.mask.load(Ordering::SeqCst) & bit(sig) != 0;
    let mut ignored = false;
    if !blocked {
        use cfmt::sigtab::Action;
        match h.handler[sig as usize] {
            SIG_IGN if timer => ignored = true,
            SIG_IGN => return false,
            SIG_DFL => match cfmt::sigtab::default_action(sig) {
                Action::Terminate | Action::Abort => crate::sig::terminate(sig),
                Action::Stop => return true,
                Action::Ignore | Action::Continue if timer => ignored = true,
                Action::Ignore | Action::Continue => return false,
            },
            _ => {}
        }
    }
    crate::sig::send_to_thread(t, sig);
    if !ignored {
        kick(t, !blocked);
    }
    false
}

/// The signals of `bits` are no longer pending for any thread.
pub(crate) fn clear_pending(h: &mut Held<'_>, bits: u64) {
    for &at in h.threads().tids.values() {
        // SAFETY: a thread on the map is alive under the lock.
        unsafe { state(at) }
            .pending
            .fetch_and(!bits, Ordering::SeqCst);
    }
}

/// Interrupt every thread but this one: each looks again.
pub(crate) fn rouse(h: &mut Held<'_>) {
    let me = name(crate::sig::me());
    for &at in h.threads().tids.values().filter(|&&at| at != me) {
        // SAFETY: a thread on the map is alive under the lock.
        let t = unsafe { state(at) };
        t.poke.swap(1, Ordering::SeqCst);
        let handle = t.handle.load(Ordering::SeqCst);
        if handle != 0 {
            sys::thread_interrupt(handle);
        }
    }
}

/// Interrupt every thread asleep until a wall-clock time (`SignalState::realwait`): its sleep ends, and it looks at the clock again.
pub(crate) fn interrupt_sleepers(h: &mut Held<'_>) {
    for &at in h.threads().tids.values() {
        // SAFETY: a thread on the map is alive under the lock.
        let t = unsafe { state(at) };
        if t.realwait.load(Ordering::SeqCst) != 0 {
            t.poke.swap(1, Ordering::SeqCst);
            let handle = t.handle.load(Ordering::SeqCst);
            if handle != 0 {
                sys::thread_interrupt(handle);
            }
        }
    }
}

/// The state of the thread with kernel id `tid`.
pub(crate) fn by_tid<'a>(h: &mut Held<'_>, tid: u64) -> Option<&'a SignalState> {
    // SAFETY: a thread on the map is alive under the lock.
    h.threads().tids.get(&tid).map(|&at| unsafe { state(at) })
}

/// The kernel id of the thread whose state is `t` (0, which no thread has, if it is not on the map).
pub(crate) fn tid_of(h: &mut Held<'_>, t: &SignalState) -> u64 {
    let at = name(t);
    h.threads()
        .tids
        .iter()
        .find_map(|(&tid, &a)| (a == at).then_some(tid))
        .unwrap_or(0)
}

/// A blocking read of the signalfd set at `set` begins (`on`) or ends on the calling thread. False: no room.
pub(crate) fn reading(set: usize, on: bool) -> bool {
    let at = name(crate::sig::me());
    let mut h = crate::sig::table();
    let threads = h.threads();
    if let Some(deep) = threads.readers.get_mut(&(set, at)) {
        if on {
            *deep += 1;
            return true;
        }
        *deep -= 1;
        if *deep == 0 {
            threads.readers.remove(&(set, at));
            threads.reading.remove(&(at, set));
        }
        return true;
    }
    if !on {
        return true;
    }
    if threads.reading.try_insert((at, set), ()).is_err() {
        return false;
    }
    if threads.readers.try_insert((set, at), 1).is_err() {
        threads.reading.remove(&(at, set));
        return false;
    }
    true
}

/// The mask of the set at `set` changed: its readers look again (a signal sent to one of them alone may be in the mask now).
pub(crate) fn mask_of_set_changed(h: &mut Held<'_>, set: usize) {
    let mut from = (set, 0);
    while let Some(key) = h
        .threads()
        .readers
        .range(from..=(set, usize::MAX))
        .next()
        .map(|(k, _)| *k)
    {
        // SAFETY: a registered reader is alive under the lock (it takes itself off before it ends).
        let t = unsafe { state(key.1) };
        t.poke.swap(1, Ordering::SeqCst);
        kick(t, false);
        from = (set, key.1 + 1);
    }
}

/// `STOPPED_AT_USER`, for the signal thread's bindings.
pub(crate) const STOPPED: u32 = sg::STOPPED_AT_USER;
