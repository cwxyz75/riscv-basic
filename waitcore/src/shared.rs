//! The flags of an open description that every process holding it shares (DSC3, OD428): `O_NONBLOCK` and `SHUT_RD`. Pure; `libc/src/descflags.rs` supplies the
//! machine and `tests/shared_loom.rs` checks it.
//!
//! **One word.** A description has a word that holds either its flags, while only one process has it (low bit 1, the flags above it), or the handle of its
//! **description event** (low bit 0, the handle above it), whose user bits are the flags. Setting a flag and sharing are both a compare-and-swap on the word,
//! so neither can miss the other:
//!
//! * a setter that finds the word local changes it by compare-and-swap; one that finds it shared signals the event;
//! * [`share`] makes an event holding the flags it read and swaps the handle in. If the swap fails because a flag changed, it puts the new flags in its event
//!   (nobody has seen it yet) and tries again; if another thread shared first, it closes its own and keeps theirs.
//!
//! **The ring.** A thread asleep for a flag since before the share is bound to nothing of the event. [`share`] therefore rings the description's local watchers
//! once the handle is in the word, so that the sleeper wakes, reads the word, binds the event and sleeps again. A sleeper registers (so that the ring reaches it)
//! **before** it reads the word: one that read the word before the share was registered before the ring, and one that registered after reads a shared word.

/// `O_NONBLOCK`.
pub const NONBLOCK: u32 = 1;
/// `SHUT_RD`: the read half is shut.
pub const SHUT_RD: u32 = 2;
/// `SHUT_WR`: the write half is shut (an AF_UNIX message socket's, D31: a stream's is the kernel's, whoever holds it).
pub const SHUT_WR: u32 = 4;
/// Every flag there is.
pub const ALL: u32 = NONBLOCK | SHUT_RD | SHUT_WR;

/// What the word says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Word {
    /// Only this process has the description: its flags.
    Local(u32),
    /// The description event's handle.
    Shared(u64),
}

/// The word that holds `flags`.
pub const fn local(flags: u32) -> u64 {
    (flags as u64) << 1 | 1
}

/// The word that holds the event `ev` (not 0; a handle that does not fit in 63 bits is not one).
pub const fn shared(ev: u64) -> u64 {
    ev << 1
}

pub const fn decode(w: u64) -> Word {
    if w & 1 == 1 {
        Word::Local(((w >> 1) as u32) & ALL)
    } else {
        Word::Shared(w >> 1)
    }
}

/// The word, the events and the watchers. Every access is sequentially consistent.
pub trait Cell {
    fn load(&self) -> u64;
    /// Change `old` to `new`; false if the word was not `old`.
    fn cas(&self, old: u64, new: u64) -> bool;
    /// Make an event whose flags are `flags` (and no other): its handle, or `None` for want of room.
    fn make(&self, flags: u32) -> Option<u64>;
    /// Set the event's flags to exactly `flags`. Only for an event nobody has seen.
    fn put(&self, ev: u64, flags: u32);
    /// Raise or lower one flag of the event.
    fn signal(&self, ev: u64, flag: u32, on: bool);
    /// The event's flags.
    fn read(&self, ev: u64) -> u32;
    fn close(&self, ev: u64);
    /// Wake the local sleepers that watch the description, so that they look at the word again.
    fn ring(&self);
}

/// No room for an event.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NoRoom;

/// The flags now.
pub fn flags<C: Cell + ?Sized>(c: &C) -> u32 {
    match decode(c.load()) {
        Word::Local(f) => f,
        Word::Shared(ev) => c.read(ev) & ALL,
    }
}

/// Raise or lower `flag`.
pub fn set<C: Cell + ?Sized>(c: &C, flag: u32, on: bool) {
    loop {
        let w = c.load();
        match decode(w) {
            Word::Local(f) => {
                let n = if on { f | flag } else { f & !flag };
                if n == f || c.cas(w, local(n)) {
                    return;
                }
            }
            Word::Shared(ev) => {
                c.signal(ev, flag, on);
                return;
            }
        }
    }
}

/// Make the description's flags the event's, if they are not yet: `Ok(true)` if this call did it (and rang the watchers), `Ok(false)` if the word was
/// already an event or another thread made it so first, `Err` for want of room for an event.
pub fn share<C: Cell + ?Sized>(c: &C) -> Result<bool, NoRoom> {
    let mut w = c.load();
    let Word::Local(mut f) = decode(w) else {
        return Ok(false);
    };
    let ev = c.make(f).ok_or(NoRoom)?;
    loop {
        if c.cas(w, shared(ev)) {
            c.ring();
            return Ok(true);
        }
        w = c.load();
        match decode(w) {
            // (another thread shared first: its event is the description's)
            Word::Shared(_) => {
                c.close(ev);
                return Ok(false);
            }
            // (a flag changed since: the event, which nobody has seen, takes the new flags)
            Word::Local(n) => {
                if n != f {
                    c.put(ev, n);
                    f = n;
                }
            }
        }
    }
}
