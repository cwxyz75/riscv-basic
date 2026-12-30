//! The process's one port (LSC5, OD280, OD377): the machine under [`waitcore`]. The signal channel and every child's process handle are
//! bound to it once; a waiting thread binds its own objects to it for the time of the wait. It is made when first needed and lives as
//! long as the process; a `fork` child makes its own.
//!
//! **Locks.** `OPENING` (making the port, once) and `STATE` (the waiters, and the recording of what is taken from the port: one per
//! process, as the port is). A signal check takes `STATE` only when the port or a stopped child has something to tell; a call that
//! is about to sleep takes it to register, to look after each wake and to leave. Nothing that blocks is done under it. The order is `STATE`, then `spawn`'s `CHILDREN`, then
//! `sig`'s `VFORK_SAVED`, then `sig`'s `TABLE` (each may be taken with those before it held, none with one after it). Nothing that
//! holds `CHILDREN` or `TABLE` calls into this module.

use crate::sync::Mutex;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use rt::abi::port_flags;
use rt::abi::signals as sg;
use rt::abi::status::Status;
use rt::sys;
use waitcore::{Bound, Outcome, State, BATCH};

/// The port and the event behind its kick (0: not made).
static PORT: AtomicU64 = AtomicU64::new(0);
static KICK: AtomicU64 = AtomicU64::new(0);
static OPENING: Mutex<()> = Mutex::new(());
static STATE: Mutex<State<usize>> = Mutex::new(State::new());
const KICKED: u32 = 1 << 24; // (a user bit of the event)
/// `waitcore`'s count of changes and its flag of a take under way: words of their own, read with no lock.
static CHANGES: AtomicU64 = AtomicU64::new(0);
static TAKING: AtomicBool = AtomicBool::new(false);
/// How often the waiters' lock has been taken: a test's evidence that a wait took none.
static TAKES: AtomicU64 = AtomicU64::new(0);

#[no_mangle]
pub extern "C" fn __os_sleep_list_takes() -> u64 {
    TAKES.load(Ordering::Relaxed)
}

struct Libc {
    port: u64,
    /// A sleep of this wait ended for `thread_interrupt`.
    hit: core::cell::Cell<bool>,
}

impl Libc {
    fn new(port: u64) -> Self {
        Libc {
            port,
            hit: core::cell::Cell::new(false),
        }
    }

    fn slept(&self, r: rt::Ret) {
        self.hit.set(r.status() == Some(Status::Interrupted));
    }
}

/// Make the port, if it is not there: false when the process may not or cannot have one.
fn open() -> Option<Libc> {
    let port = PORT.load(Ordering::Acquire);
    if port != 0 {
        return Some(Libc::new(port));
    }
    let _g = OPENING.lock();
    let port = PORT.load(Ordering::Acquire);
    if port != 0 {
        return Some(Libc::new(port));
    }
    let p = sys::port_create();
    if p.status != 0 {
        return None;
    }
    let port = p.a1 as u64;
    let e = sys::event_create();
    if e.status != 0 {
        sys::handle_close(port);
        return None;
    }
    let kick = e.a1 as u64;
    let chan = crate::sig::channel();
    let bound = sys::port_bind(port, kick, KICKED, waitcore::KEY_KICK).status == 0
        && (chan == 0
            || sys::port_bind(port, chan, sg::READABLE, waitcore::KEY_SIGNALS).status == 0);
    if !bound {
        sys::handle_close(kick);
        sys::handle_close(port);
        return None;
    }
    KICK.store(kick, Ordering::Relaxed);
    PORT.store(port, Ordering::Release);
    Some(Libc::new(port))
}

/// The port, if it is made.
fn made() -> Option<Libc> {
    let port = PORT.load(Ordering::Acquire);
    (port != 0).then(|| Libc::new(port))
}

impl waitcore::Env for Libc {
    /// The address of the word a parked thread sleeps on, on its own stack for as long as its wait is in the state's list.
    type Waker = usize;

    fn locked<R>(&self, f: impl FnOnce(&mut State<usize>) -> R) -> R {
        let mut state = STATE.lock();
        // (counted under the lock, which already orders the writers)
        TAKES.store(TAKES.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
        f(&mut state)
    }

    fn bind(&self, key: u64, object: u64, mask: u32) -> Bound {
        let r = sys::port_bind_flags(self.port, object, mask, key, port_flags::ONESHOT);
        match r.status() {
            Some(Status::Ok) => Bound::Ok,
            Some(Status::NoMemory | Status::Quota) => Bound::NoRoom,
            _ => Bound::Gone,
        }
    }

    fn bind_bytes(&self, key: u64, object: u64, mask: u32, need: u64) -> Bound {
        let cap = if need & waitcore::CAPPED != 0 {
            port_flags::CAPPED
        } else {
            0
        };
        let r = sys::port_bind_bytes(
            self.port,
            object,
            mask,
            key,
            port_flags::ONESHOT | cap,
            need as u32,
        );
        match r.status() {
            Some(Status::Ok) => Bound::Ok,
            Some(Status::NoMemory | Status::Quota) => Bound::NoRoom,
            _ => Bound::Gone,
        }
    }

    fn bind_edge(&self, key: u64, object: u64, mask: u32) -> Bound {
        let r = sys::port_bind_flags(self.port, object, mask, key, port_flags::EDGE);
        match r.status() {
            Some(Status::Ok) => Bound::Ok,
            Some(Status::NoMemory | Status::Quota) => Bound::NoRoom,
            _ => Bound::Gone,
        }
    }

    fn unbind(&self, key: u64) {
        sys::port_unbind(self.port, key);
    }

    fn take(&self, keys: &mut [u64; BATCH]) -> usize {
        let mut packets = [rt::PortPacket::default(); BATCH];
        let r = sys::port_wait_many(self.port, &mut packets, 0);
        if r.status != 0 {
            return 0;
        }
        for (k, p) in keys.iter_mut().zip(&packets[..r.a1]) {
            *k = p.key;
        }
        r.a1
    }

    fn source(&self, key: u64) -> bool {
        if key == waitcore::KEY_SIGNALS {
            return crate::sig::drain_channel();
        }
        let (kind, child) = waitcore::split_key(key);
        crate::spawn::child_event(kind, child)
    }

    fn urgent(&self) -> bool {
        crate::sig::urgent()
    }

    fn changes(&self) -> u64 {
        CHANGES.load(Ordering::SeqCst)
    }

    fn add_change(&self) {
        CHANGES.fetch_add(1, Ordering::SeqCst);
    }

    fn port_ready(&self) -> bool {
        let r = sys::object_signals(self.port);
        r.status != 0 || r.a1 as u32 & sg::READABLE != 0
    }

    fn set_taking(&self, on: bool) {
        TAKING.store(on, Ordering::SeqCst);
    }

    fn taking(&self) -> bool {
        TAKING.load(Ordering::SeqCst)
    }

    fn kick(&self, on: bool) {
        let (clear, set) = if on { (0, KICKED) } else { (KICKED, 0) };
        sys::object_signal(KICK.load(Ordering::Relaxed), clear, set);
    }

    fn wait_port(&self, deadline: u64) {
        // (through the stub: a signal or a cancellation posted since the thread looked is not slept past, whatever took the interrupt)
        self.slept(sys::object_wait_c(
            crate::sig::poke(),
            self.port,
            sg::READABLE,
            deadline,
        ));
    }

    fn interrupted(&self) -> bool {
        self.hit.take()
    }

    fn prepare_park(&self, w: usize) {
        word(w).store(0, Ordering::Release);
    }

    fn park(&self, w: usize, deadline: u64) {
        self.slept(sys::futex_wait_c(
            crate::sig::poke(),
            word(w).as_ptr(),
            0,
            deadline,
            0,
            0,
        ));
    }

    fn unpark(&self, w: usize) {
        word(w).store(1, Ordering::Release);
        sys::futex_wake(word(w).as_ptr(), 1);
    }

    fn expired(&self, deadline: u64) -> bool {
        deadline != u64::MAX && sys::clock_get() >= deadline
    }
}

fn word<'a>(w: usize) -> &'a AtomicU32 {
    // SAFETY: `w` is the address of the word `wait` below keeps on its stack until `waitcore::wait` has taken its waiter off the
    // list; the word is used by that thread, and by others only under the state's lock while the waiter is on the list.
    unsafe { &*(w as *const AtomicU32) }
}

/// Has nothing but `items` any way to end a wait? One thing to wait for, no other thread, no signal channel and no port (so no
/// child that runs: one is bound to the port when it is taken): then there is nothing to hear beside it, the wait is on the object alone and no port is made (a `fork` child that only
/// reads a pipe costs its job no objects).
pub fn nothing_else(items: &[(u64, u32)]) -> bool {
    items.len() == 1
        && PORT.load(Ordering::Acquire) == 0
        && crate::sig::channel() == 0
        && crate::thread::single_threaded()
}

/// The count of changes recorded so far (read before looking at what a change would alter, then given to [`wait`]).
pub fn changes() -> u64 {
    CHANGES.load(Ordering::SeqCst)
}

/// A signal check: take what is on the port, a poll. Before there is a port the signal channel is read itself.
pub fn check() {
    match made() {
        Some(env) => waitcore::check(&env),
        None => {
            crate::sig::drain_channel();
        }
    }
}

/// The signal channel was heard of by a port of the caller's own (a set's, `poll.rs`).
pub fn hear_signals() {
    match made() {
        Some(env) => waitcore::hear(&env, waitcore::KEY_SIGNALS),
        None => {
            crate::sig::drain_channel();
        }
    }
}

/// So was child `child` (`kind` is `waitcore::KIND_CHILD_*`).
pub fn hear_child(kind: u64, child: u64) {
    match made() {
        Some(env) => waitcore::hear(&env, waitcore::child_key(kind, child)),
        None => {
            crate::spawn::child_event(kind, child);
        }
    }
}

/// The event that says what a set's port binds has changed (a child was started, an alarm was set): each set of a process with
/// threads binds it, edge-triggered. 0: not made.
static BELL_EVENT: AtomicU64 = AtomicU64::new(0);
pub const BELL: u32 = 1 << 24; // (a user bit of the event)

/// The bell, made at the first asking (no lock: two that ask at once keep one).
pub fn bell() -> Option<u64> {
    let h = BELL_EVENT.load(Ordering::SeqCst);
    if h != 0 {
        return Some(h);
    }
    let e = sys::event_create();
    if e.status != 0 {
        return None;
    }
    match BELL_EVENT.compare_exchange(0, e.a1 as u64, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => Some(e.a1 as u64),
        Err(theirs) => {
            sys::handle_close(e.a1 as u64);
            Some(theirs)
        }
    }
}

/// Ring it: after the change is stored (`SeqCst`, as the bell's maker reads it after), so that a sleeper either sees the change
/// or is woken.
pub fn ring() {
    let h = BELL_EVENT.load(Ordering::SeqCst);
    if h != 0 {
        // (an edge binding hears every `object_signal`, whether the bit was up or not)
        sys::object_signal(h, 0, BELL);
    }
}

/// Tell the waiters of a change that did not come through the port.
///
/// With no port yet there is no one parked on it, but a thread that is about to open it has read the count: the count is bumped all the same, so that its
/// wait sees the change and does not park on it (a `raise` before the first wait of a program must not be lost, NR13).
pub fn changed() {
    if let Some(env) = made() {
        waitcore::changed(&env);
    } else {
        CHANGES.fetch_add(1, Ordering::SeqCst);
    }
}

/// Wait on the port for one of `items`, a change after `seen`, or `deadline`; item `i` waits for READABLE as `bytes[i]` queued bytes (`waitcore::wait_bytes`; D32; no entry or 0: the
/// end's own READABLE). `None`: there is no port to wait on.
pub fn wait_bytes(
    items: &[(u64, u32)],
    bytes: &[u64],
    deadline: u64,
    seen: u64,
) -> Option<Outcome> {
    let env = open()?;
    let parked = AtomicU32::new(0);
    Some(waitcore::wait_bytes(
        &env,
        parked.as_ptr() as usize,
        items,
        bytes,
        deadline,
        seen,
    ))
}

/// Bind a child's process handle: its end, and its stops and its going on (RESUMED, NR13), under the child's number. False when there is no port or no room.
pub fn watch_child(h: u64, child: u64) -> bool {
    let Some(env) = open() else {
        return false;
    };
    let end = waitcore::child_key(waitcore::KIND_CHILD_END, child);
    let stop = waitcore::child_key(waitcore::KIND_CHILD_STOP, child);
    waitcore::watch(
        &env,
        h,
        (end, sg::TERMINATED),
        (stop, sg::STOPPED | sg::RESUMED),
    )
}

/// In a `fork` child: the copied handles to the parent's port are closed (the port and its bindings are the parent's); it makes its own.
pub fn fork_child() {
    let port = PORT.swap(0, Ordering::AcqRel);
    if port != 0 {
        sys::handle_close(port);
        sys::handle_close(KICK.swap(0, Ordering::Relaxed));
    }
    let bell = BELL_EVENT.swap(0, Ordering::SeqCst);
    if bell != 0 {
        sys::handle_close(bell);
    }
    *STATE.lock() = State::new();
    TAKING.store(false, Ordering::SeqCst);
}

/// The system calls the process has made since the first time this was asked (LSC5's acceptance check counts those of a read).
#[no_mangle]
pub extern "C" fn __os_syscall_count() -> u64 {
    rt::count_syscalls()
}
