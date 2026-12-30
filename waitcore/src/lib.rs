//! The pure part of the C library's waiting (LSC5, OD280, OD377): **one port per process**, to which the things every wait must hear
//! of (the signal channel, the children) are bound once, and which every waiting thread of the process shares.
//!
//! A thread waits for objects of its own by binding them to that port under keys of its own ([`item_key`]), one-shot, for the time of
//! the wait. A port cannot be bound to a port, so this is the only way to wait for a thread's own objects and the process's at once.
//! A wait for objects of its own is told of a change only when there is a signal to act on ([`Env::urgent`]): the rest is not its
//! business, and a child's end does not wake every blocked reader. A wait for no object is a wait for changes and is told of all.
//!
//! Whoever takes a packet from the port takes it **under the lock** and records what it says: a waiter's object is ready, or a child
//! or the signal channel has something ([`Env::source`], which counts as a *change*).
//!
//! **Who sleeps where.** One waiter, the *leader*, sleeps on the port (its READABLE signal); the others are parked, each on a word of
//! its own. A packet the leader is woken for may be another's: that one is unparked. A packet another thread took may be the leader's,
//! or change something: the leader is *kicked* ([`Env::kick`], a level on the same port), so it cannot sleep past what was recorded
//! for it between its look and its sleep. A leader that leaves passes the port to a waiter that stays.
//!
//! **The lock** ([`Env::locked`]) guards [`State`]. Nothing that blocks is called with it held: [`Env::take`] is a poll, and both
//! sleeps ([`Env::wait_port`], [`Env::park`]) are outside it.
//!
//! **A check takes no lock when there is nothing to take** ([`check`]). It looks at the port and then at a flag that whoever takes
//! from the port holds up from before the take until what it took is recorded. A packet that was there before the check is either
//! still on the port, or its taker had raised the flag first and the check sees the flag, or sees it lowered and then what was
//! recorded. The count of changes is a word of its own ([`Env::changes`]), read with no lock too.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod bindset;
pub mod choose;
pub mod evcount;
pub mod shared;
pub mod sigfd;
pub mod sigpoke;
pub mod stops;

use alloc::vec::Vec;

/// A key's two top bits say what it is.
const KIND_SHIFT: u32 = 62;
const KIND_ITEM: u64 = 0;
/// A child's end (the low bits are the child's number).
pub const KIND_CHILD_END: u64 = 1;
/// A child's stop.
pub const KIND_CHILD_STOP: u64 = 2;
/// Set in the child's number for a stop that a port of the caller's own heard of ([`hear`]), not the shared one
/// ([`stops::Stops`] tells the two apart).
pub const STOP_HEARD: u64 = 1 << 61;
const KIND_SPECIAL: u64 = 3;
/// The kick: a level on the port that keeps it readable until the leader has looked.
pub const KEY_KICK: u64 = KIND_SPECIAL << KIND_SHIFT;
/// The signal channel.
pub const KEY_SIGNALS: u64 = KEY_KICK | 1;
/// The bits of an item's key that say which of the wait's objects it is.
const INDEX_BITS: u32 = 24;
/// The packets one [`Env::take`] gives at most.
pub const BATCH: usize = 16;

/// The key of kind `kind` for child number `n`.
pub const fn child_key(kind: u64, n: u64) -> u64 {
    kind << KIND_SHIFT | n
}

/// What a key is: its kind and the rest.
pub const fn split_key(key: u64) -> (u64, u64) {
    (key >> KIND_SHIFT, key & ((1 << KIND_SHIFT) - 1))
}

/// The key of the `i`th object of the wait numbered `serial`.
pub const fn item_key(serial: u64, i: usize) -> u64 {
    KIND_ITEM << KIND_SHIFT | serial << INDEX_BITS | i as u64
}

struct Waiter<W> {
    serial: u64,
    waker: W,
    ready: Option<usize>,
    /// Waits for no object: every change is its business.
    any: bool,
}

/// What the lock guards.
pub struct State<W> {
    waiters: Vec<Waiter<W>>,
    /// The waiter that sleeps on the port.
    leader: Option<u64>,
    next: u64,
    kicked: bool,
}

impl<W> State<W> {
    pub const fn new() -> Self {
        State {
            waiters: Vec::new(),
            leader: None,
            next: 1,
            kicked: false,
        }
    }
}

impl<W> Default for State<W> {
    fn default() -> Self {
        Self::new()
    }
}

/// How binding an object to the port went.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bound {
    Ok,
    /// The object cannot be bound (its handle is gone, say): the wait goes on without it.
    Gone,
    /// No room for the binding.
    NoRoom,
}

/// How a wait ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// The `i`th object had one of its signals.
    Ready(usize),
    /// Something was recorded since the count the caller gave: look again.
    Changed,
    Timeout,
    /// An object could not be bound for want of room; nothing was waited for.
    NoRoom,
}

/// The machine under the waiting.
pub trait Env {
    /// What a parked thread is woken by.
    type Waker: Copy;
    /// Run `f` on the state, under its lock.
    fn locked<R>(&self, f: impl FnOnce(&mut State<Self::Waker>) -> R) -> R;
    /// Bind `object` to the port under `key`, one-shot.
    fn bind(&self, key: u64, object: u64, mask: u32) -> Bound;
    /// Bind a stream socket end to the port under `key`, one-shot, with the **binding's own byte count** `need` (D32: the count in the low 32 bits, [`CAPPED`] to cap it at the end's
    /// mark): its READABLE is "at least that many queued, or the stream has ended, or the peer can add no more". The count is the binding's, so it dies with it: nothing of the end is written.
    fn bind_bytes(&self, key: u64, object: u64, mask: u32, need: u64) -> Bound;
    /// Bind it edge-triggered: a packet for every time a signal of `mask` comes up, for as long as the binding stays.
    fn bind_edge(&self, key: u64, object: u64, mask: u32) -> Bound;
    fn unbind(&self, key: u64);
    /// Take what is ready on the port, without blocking: how many keys were written. Locked.
    fn take(&self, keys: &mut [u64; BATCH]) -> usize;
    /// A packet of the signal channel or of a child: record it. True if a waiter may care. Locked.
    fn source(&self, key: u64) -> bool;
    /// Is there a signal a waiting call must run or act on? Locked.
    fn urgent(&self) -> bool;
    /// The count of changes recorded (a child's, a signal's): a wait made since an older count does not sleep. No lock.
    fn changes(&self) -> u64;
    /// Count one more. Locked.
    fn add_change(&self);
    /// Is there anything on the port? No lock.
    fn port_ready(&self) -> bool;
    /// Raise or lower the flag that says something is being taken from the port and recorded. Locked.
    fn set_taking(&self, on: bool);
    /// The flag. No lock.
    fn taking(&self) -> bool;
    /// Raise or lower the kick. Locked.
    fn kick(&self, on: bool);
    /// Sleep until the port is readable or `deadline` passes. May return early.
    fn wait_port(&self, deadline: u64);
    /// Make `w` sleep at its next [`Env::park`] unless it is unparked from now on. Locked.
    fn prepare_park(&self, w: Self::Waker);
    /// Sleep until unparked or `deadline` passes. May return early.
    fn park(&self, w: Self::Waker, deadline: u64);
    /// Whether a signal's interrupt ended the last [`Env::wait_port`] or [`Env::park`] (asked once after each).
    fn interrupted(&self) -> bool {
        false
    }
    /// Locked.
    fn unpark(&self, w: Self::Waker);
    fn expired(&self, deadline: u64) -> bool;
}

/// Take and record what is on the port: a signal check. A poll, never a sleep, and no lock when there is nothing to take. What
/// was on the port when it was called is recorded when it returns.
pub fn check<E: Env>(env: &E) {
    // (the port first and the flag second: see the module's documentation)
    if !env.port_ready() && !env.taking() {
        return;
    }
    env.locked(|s| pump(env, s, None));
}

/// Bind a child's process handle: its stops under `stop` (edge-triggered: every one of them), then its end under `end`. In that order: the end may be heard of by
/// another thread as soon as it is bound, and whoever hears it closes the handle. False (nothing left bound) if either could not be.
pub fn watch<E: Env>(env: &E, object: u64, end: (u64, u32), stop: (u64, u32)) -> bool {
    if env.bind_edge(stop.0, object, stop.1) != Bound::Ok {
        return false;
    }
    if env.bind(end.0, object, end.1) != Bound::Ok {
        env.unbind(stop.0);
        return false;
    }
    true
}

/// A source's event that a port of the caller's own heard of (a thread waiting on one, EPL1): record it and tell the others, as if it
/// had come through the shared port.
pub fn hear<E: Env>(env: &E, key: u64) {
    env.locked(|s| {
        env.set_taking(true);
        let change = env.source(key);
        if change {
            record_change(env, s, None);
        }
        env.set_taking(false);
    });
}

/// A change that did not come through the port (a child that was over before it began).
pub fn changed<E: Env>(env: &E) {
    env.locked(|s| record_change(env, s, None));
}

fn wake<E: Env>(env: &E, leader: Option<u64>, kicked: &mut bool, w: &Waiter<E::Waker>) {
    if leader != Some(w.serial) {
        env.unpark(w.waker);
    } else if !*kicked {
        *kicked = true;
        env.kick(true);
    }
}

fn record_change<E: Env>(env: &E, s: &mut State<E::Waker>, me: Option<u64>) {
    env.add_change();
    let urgent = env.urgent();
    for w in s
        .waiters
        .iter()
        .filter(|w| Some(w.serial) != me && (w.any || urgent))
    {
        wake(env, s.leader, &mut s.kicked, w);
    }
}

/// Take everything that is ready and record it. `me` is the waiter that is looking, which needs no waking.
fn pump<E: Env>(env: &E, s: &mut State<E::Waker>, me: Option<u64>) {
    let mut keys = [0u64; BATCH];
    let mut change = false;
    env.set_taking(true);
    loop {
        let n = env.take(&mut keys).min(BATCH);
        for &key in &keys[..n] {
            let (kind, rest) = split_key(key);
            if kind == KIND_ITEM {
                let serial = rest >> INDEX_BITS;
                // (a wait that has ended since: nothing to tell)
                let Some(w) = s.waiters.iter_mut().find(|w| w.serial == serial) else {
                    continue;
                };
                if w.ready.is_none() {
                    w.ready = Some((rest & ((1 << INDEX_BITS) - 1)) as usize);
                    if me != Some(serial) {
                        wake(env, s.leader, &mut s.kicked, w);
                    }
                }
            } else if key != KEY_KICK {
                change |= env.source(key);
            }
        }
        // (a level is given once a take, so a take that is not full has everything)
        if n < BATCH {
            break;
        }
    }
    if change {
        record_change(env, s, me);
    }
    env.set_taking(false);
}

/// Take waiter `serial` off the list; if it led, the port goes to a waiter that stays.
fn leave<E: Env>(env: &E, s: &mut State<E::Waker>, serial: u64) {
    s.waiters.retain(|w| w.serial != serial);
    if s.leader == Some(serial) {
        s.leader = s.waiters.first().map(|w| w.serial);
        if let Some(w) = s.waiters.first() {
            env.unpark(w.waker);
        } else if s.kicked {
            // (nobody is left to look: a kick left up would have every check take the lock)
            s.kicked = false;
            env.kick(false);
        }
    }
}

/// Wait until one of `items` (object, signal mask) is ready, something is recorded after the count `seen`, or `deadline` passes.
/// `waker` is this thread's, for as long as the call lasts.
///
/// The lock is taken to register and once after each sleep (the last of those also leaves): twice for a wait that is woken once.
/// The caller has just looked ([`check`]) and the port is a level, so there is no look before the first sleep.
pub fn wait<E: Env>(
    env: &E,
    waker: E::Waker,
    items: &[(u64, u32)],
    deadline: u64,
    seen: u64,
) -> Outcome {
    wait_bytes(env, waker, items, &[], deadline, seen)
}

/// The flag in a count of [`wait_bytes`] that caps it at the end's low-water mark: the count `n` is then `min(n, mark)` as the kernel judges it (`abi::wait_flags::CAPPED`).
pub const CAPPED: u64 = 1 << 32;

/// [`wait`], where item `i` waits for READABLE as **`bytes[i]` queued bytes** (D32; 0 or past the end of `bytes`: the object's own READABLE). The count is the wait's: it is
/// carried by the binding made for it, so nothing of the object is changed, and nothing is left behind by a thread that is killed or leaves by `siglongjmp` in the wait.
pub fn wait_bytes<E: Env>(
    env: &E,
    waker: E::Waker,
    items: &[(u64, u32)],
    bytes: &[u64],
    deadline: u64,
    seen: u64,
) -> Outcome {
    let any = items.is_empty();
    let news = |env: &E| env.changes() != seen && (any || env.urgent());
    let start = env.locked(|s| {
        if news(env) {
            return None;
        }
        let serial = s.next;
        s.next += 1;
        s.waiters.push(Waiter {
            serial,
            waker,
            ready: None,
            any,
        });
        let leads = *s.leader.get_or_insert(serial) == serial;
        // (before the objects are bound: nothing can be recorded for them that does not unpark from here on)
        if !leads {
            env.prepare_park(waker);
        }
        Some((serial, leads))
    });
    let Some((serial, mut leads)) = start else {
        return Outcome::Changed;
    };
    let mut bound = 0;
    let mut out = None;
    for (i, &(object, mask)) in items.iter().enumerate() {
        let r = match bytes.get(i).copied().unwrap_or(0) {
            0 => env.bind(item_key(serial, i), object, mask),
            n => env.bind_bytes(item_key(serial, i), object, mask, n),
        };
        match r {
            Bound::Ok | Bound::Gone => bound = i + 1,
            Bound::NoRoom => {
                env.locked(|s| leave(env, s, serial));
                out = Some(Outcome::NoRoom);
                break;
            }
        }
    }
    // (a deadline that has passed is a poll: look without sleeping)
    let mut sleep = !env.expired(deadline);
    let out = out.unwrap_or_else(|| loop {
        if sleep {
            if leads {
                env.wait_port(deadline);
            } else {
                env.park(waker, deadline);
            }
        }
        // (a signal's interrupt ended the sleep: the caller looks at its signals, and waits again if it is to)
        let interrupted = sleep && env.interrupted();
        sleep = true;
        let done = env.locked(|s| {
            leads = *s.leader.get_or_insert(serial) == serial;
            // (lowered before the look: what is recorded from here on raises it again)
            if leads && s.kicked {
                s.kicked = false;
                env.kick(false);
            }
            pump(env, s, Some(serial));
            let ready = s
                .waiters
                .iter()
                .find(|w| w.serial == serial)
                .and_then(|w| w.ready);
            let done = if let Some(i) = ready {
                Some(Outcome::Ready(i))
            } else if news(env) || interrupted {
                Some(Outcome::Changed)
            } else if env.expired(deadline) {
                Some(Outcome::Timeout)
            } else {
                None
            };
            if done.is_some() {
                leave(env, s, serial);
            } else if !leads {
                env.prepare_park(waker);
            }
            done
        });
        if let Some(o) = done {
            break o;
        }
    });
    // (a packet of one of these still on the port names a waiter that is gone, and is dropped by whoever takes it)
    for i in 0..bound {
        env.unbind(item_key(serial, i));
    }
    out
}
