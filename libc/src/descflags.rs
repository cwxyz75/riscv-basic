//! The flags of an open description that every process holding it shares (DSC3, OD401, OD428): `O_NONBLOCK` and `SHUT_RD`. The protocol is
//! `waitcore::shared`'s (checked under loom); this is the machine under it.
//!
//! A [`Shared`] is one word: the flags while only this process has the description, and the **description event** once it has crossed to another process
//! (`fork`, a started program's bundle). The event's user bits are the flags (`USER_0` `O_NONBLOCK`, `USER_1` `SHUT_RD`), so that `fcntl(F_SETFL)` and
//! `shutdown` are an `object_signal`, `F_GETFL` an `object_signals`, and a sleeper binds the bit it needs. The kernel counts the holders of the event, nothing
//! is mapped, and a process that is killed leaks nothing.
//!
//! **The fast path stays free.** A read or write asks for a flag only after the kernel answered `SHOULD_WAIT`, when it has to choose between `EAGAIN` and a
//! sleep. A [`Gate`] is what the call took of the word at its start (a load, no system call): the flags themselves while the description is local, the event
//! while it is shared; the flag is read from it, with one `object_signals`, at that moment only.
//!
//! **Locks.** None: the word is a compare-and-swap, the event the kernel's.

use core::sync::atomic::{AtomicU64, Ordering};
use rt::abi::signals::USER_MASK;
use rt::sys;
use waitcore::shared::{self, decode, Cell, Word};

pub use waitcore::shared::{NONBLOCK, SHUT_RD};

/// The event's bit that says an AF_UNIX datagram socket was bound or connected after a thread began to wait for it to have something to read (above the flags' bits).
pub const AUX_BOUND: u32 = 1 << 26;

/// The event's bit for a flag.
const fn bit(flag: u32) -> u32 {
    // (`NONBLOCK` is `USER_0`, `SHUT_RD` is `USER_1`)
    flag << 24
}

const fn flags_of(signals: u32) -> u32 {
    (signals & USER_MASK) >> 24 & shared::ALL
}

struct Machine<'a, R: Fn()> {
    word: &'a AtomicU64,
    ring: R,
}

impl<R: Fn()> Cell for Machine<'_, R> {
    fn load(&self) -> u64 {
        self.word.load(Ordering::SeqCst)
    }
    fn cas(&self, old: u64, new: u64) -> bool {
        self.word
            .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
    fn make(&self, flags: u32) -> Option<u64> {
        let e = sys::event_create();
        if e.status != 0 {
            return None;
        }
        let ev = e.a1 as u64;
        if flags != 0 {
            sys::object_signal(ev, 0, bit(flags));
        }
        Some(ev)
    }
    fn put(&self, ev: u64, flags: u32) {
        sys::object_signal(ev, bit(shared::ALL), bit(flags));
    }
    fn signal(&self, ev: u64, flag: u32, on: bool) {
        if on {
            sys::object_signal(ev, 0, bit(flag));
        } else {
            sys::object_signal(ev, bit(flag), 0);
        }
    }
    fn read(&self, ev: u64) -> u32 {
        flags_of(sys::object_signals(ev).a1 as u32)
    }
    fn close(&self, ev: u64) {
        sys::handle_close(ev);
    }
    fn ring(&self) {
        (self.ring)()
    }
}

/// Is `ev` an event we may signal, and not one of the record's other objects (an eventfd's own counter event uses the same bits for other things)?
fn is_flag_event(ev: u64, others: &[u64]) -> bool {
    use rt::abi::{info::kind, rights::Rights};
    let Ok(b) = sys::handle_basic(ev) else {
        return false;
    };
    b.kind == kind::EVENT
        && b.rights & Rights::SIGNAL.0 as u64 != 0
        && !others
            .iter()
            .any(|&h| sys::handle_basic(h).is_ok_and(|o| o.koid == b.koid))
}

/// The flags of one description.
pub struct Shared(AtomicU64, AtomicU64);

impl Shared {
    pub const fn new(flags: u32) -> Shared {
        Shared(
            AtomicU64::new(shared::local(flags & shared::ALL)),
            AtomicU64::new(0),
        )
    }

    /// The flags of a description another process shares, from its event (`ev`, which is ours: the handle is closed with this): the description's flags are the
    /// event's from now on. False, and `ev` is still the caller's, if it is not an object whose signals can be read or the description is shared already.
    /// Only for a description nobody else uses yet (one just made from a bundle).
    pub fn take_event(&self, ev: u64, others: &[u64]) -> bool {
        if ev == 0 || ev >> 63 != 0 || !is_flag_event(ev, others) {
            return false;
        }
        let w = self.0.load(Ordering::SeqCst);
        matches!(decode(w), Word::Local(_))
            && self
                .0
                .compare_exchange(w, shared::shared(ev), Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
    }

    fn machine<'a, R: Fn()>(&'a self, ring: R) -> Machine<'a, R> {
        Machine {
            word: &self.0,
            ring,
        }
    }

    /// The flags now (an `object_signals` when shared).
    pub fn flags(&self) -> u32 {
        shared::flags(&self.machine(|| {}))
    }

    pub fn get(&self, flag: u32) -> bool {
        self.flags() & flag != 0
    }

    pub fn set(&self, flag: u32, on: bool) {
        shared::set(&self.machine(|| {}), flag, on);
    }

    /// Make the flags the description event's, if they are not yet, and ring `ring` (the description's watchers) when this call did: `Err(ENOMEM)` for want of
    /// room for an event.
    pub fn share(&self, ring: impl Fn()) -> Result<(), core::ffi::c_int> {
        shared::share(&self.machine(ring))
            .map(|_| ())
            .map_err(|_| 12)
    }

    /// The description event, if it is shared.
    pub fn event(&self) -> Option<u64> {
        match decode(self.0.load(Ordering::SeqCst)) {
            Word::Shared(ev) => Some(ev),
            Word::Local(_) => None,
        }
    }

    /// What a call takes at its start, for the flags it may need later.
    pub fn gate(&self) -> Gate {
        let timeouts = self.1.load(Ordering::Relaxed);
        match decode(self.0.load(Ordering::SeqCst)) {
            Word::Local(f) => Gate {
                ev: 0,
                local: f,
                dontwait: false,
                timeouts,
            },
            Word::Shared(ev) => Gate {
                ev,
                local: 0,
                dontwait: false,
                timeouts,
            },
        }
    }

    /// Raise an extra bit of the description event (`aux`, a user bit above the flags), if the description is shared: for a sleeper of another thread or process that waits for
    /// the description to change (an AF_UNIX datagram socket that was bound while another thread waited in `recv`). Nothing is done while the description is local: such a sleeper
    /// makes it shared before it waits and looks again after.
    pub fn set_aux(&self, aux: u32) {
        if let Word::Shared(ev) = decode(self.0.load(Ordering::SeqCst)) {
            sys::object_signal(ev, 0, aux);
        }
    }

    /// `SO_RCVTIMEO` and `SO_SNDTIMEO` of the description, in milliseconds (0: none), for the stream reads and writes that wait. They are this process's own: a
    /// description another process holds has its own copy of them, as the options of a descriptor that crossed `fork` are copies.
    pub fn set_timeouts(&self, rcv_ms: u64, snd_ms: u64) {
        let w = (rcv_ms.min(u64::from(u32::MAX)) << 32) | snd_ms.min(u64::from(u32::MAX));
        self.1.store(w, Ordering::Relaxed);
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(ev) = self.event() {
            sys::handle_close(ev);
        }
    }
}

/// The flags as a call saw them at its start (see the module's documentation). It holds no description, so a handler that `longjmp`s out of a sleep leaves
/// nothing open.
#[derive(Clone, Copy)]
pub struct Gate {
    ev: u64,
    local: u32,
    /// The call itself says not to wait (`MSG_DONTWAIT`).
    dontwait: bool,
    /// `SO_RCVTIMEO` (high half) and `SO_SNDTIMEO` (low half) in milliseconds.
    timeouts: u64,
}

impl Gate {
    /// With `MSG_DONTWAIT`: not waiting, whatever the flags say.
    pub const fn dontwait(mut self, on: bool) -> Gate {
        self.dontwait |= on;
        self
    }

    /// The deadline of a read that waits (the clock's value past which it gives up), `u64::MAX` for none.
    pub fn rcv_deadline(&self) -> u64 {
        Self::deadline(self.timeouts >> 32)
    }

    /// The deadline of a write that waits.
    pub fn snd_deadline(&self) -> u64 {
        Self::deadline(self.timeouts & u64::from(u32::MAX))
    }

    fn deadline(ms: u64) -> u64 {
        if ms == 0 {
            u64::MAX
        } else {
            sys::clock_get().saturating_add(ms)
        }
    }

    /// The flags: one `object_signals` when shared. Asked only when the call has met `SHOULD_WAIT`. `O_NONBLOCK` is up for a call that must not wait.
    pub fn flags(&self) -> u32 {
        let f = if self.ev == 0 {
            self.local
        } else {
            flags_of(sys::object_signals(self.ev).a1 as u32)
        };
        f | if self.dontwait { NONBLOCK } else { 0 }
    }

    /// The flags if they are in the word (the description is local): free. None when the event holds them, which costs an `object_signals`.
    pub fn local_flags(&self) -> Option<u32> {
        (self.ev == 0).then_some(self.local | if self.dontwait { NONBLOCK } else { 0 })
    }

    /// The binding that ends a sleep when `aux` ([`Shared::set_aux`]) is raised: the event and the bit, if the description is shared.
    pub fn aux_binding(&self, aux: u32) -> Option<(u64, u32)> {
        (self.ev != 0).then_some((self.ev, aux))
    }

    /// The binding that ends a read's sleep when `SHUT_RD` is made: the event and the signal, if the description is shared.
    pub fn shut_rd_binding(&self) -> Option<(u64, u32)> {
        (self.ev != 0).then_some((self.ev, bit(SHUT_RD)))
    }
}
