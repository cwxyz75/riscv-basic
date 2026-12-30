//! SGN8: the real-time signals (34 to 64) queue for each target, in order of number and then of arrival, each with its value and its
//! sender; a standard signal keeps one bit and the first `siginfo`.
//!
//! **A queued signal is memory of the sender's, not of the server's.** The records of one sender for one target and signal are in a
//! [`Stash`] the sender paid for (in `pidd`: a channel the sender made, both ends handed over, so the kernel charges each queued message
//! to the sender's job and refuses at its limit). The table keeps of a stash only what does not grow with what is in it: whose it is,
//! how many records it holds and the number of the oldest. So the memory the server spends is bounded by what senders have paid for,
//! and there is no fixed count.
//!
//! **Order.** Every record gets the next of one count of arrivals. The stashes of a target and signal are kept in the order of their
//! oldest record, and a batch is taken from the first only as far as the next one's oldest.
//!
//! **A record leaves at the acknowledgement**, not when it is written: what is written is read from the stash and stays, so a message
//! that is asked for again ([`Table::fetch`]) is the same one, and the charge returns when the target has the signal.
//!
//! **Discarding** (the target ends, or ignores the signal) is done in slices by [`Table::step`]; the queue of targets to do has room made
//! for it when a target first gets a stash, so that an end allocates nothing.

use core::ops::Bound;

use falloc::{FDeque, FMap, FSet};

use crate::{bit, Act, Disposition, Error, Pid, State, Table};

/// The first real-time signal (the two below it, 32 and 33, are the library's).
pub const RT_FIRST: u32 = 34;
/// The last signal.
pub const RT_LAST: u32 = 64;
/// The most records one message carries.
pub const BATCH: u32 = 32;
/// The bits of the real-time signals.
pub(crate) const RT_COUNT: usize = (RT_LAST - RT_FIRST + 1) as usize;
pub const RT_BITS: u64 = !((1 << (RT_FIRST - 1)) - 1);

pub const SI_USER: i32 = 0;
pub const SI_QUEUE: i32 = -1;

/// One queued signal as it is held: the arrival's number, `si_code` and the value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Record {
    pub seq: u64,
    pub code: i32,
    pub value: u64,
}

/// The queue of one sender's records for one target and signal. Dropping it discards them.
pub trait Stash {
    /// Add one at the back: `false` if whoever pays for it cannot (nothing was added).
    fn push(&mut self, r: Record) -> bool;
    /// The records from the front, at most `max` of them, taking none.
    fn read(&self, max: u32, f: &mut dyn FnMut(Record));
    /// The first `n` are done with.
    fn pop(&mut self, n: u32);
    /// The names of what is held of this stash, for [`Table::holds_end`] (none: zeros).
    fn koids(&self) -> [u64; 2] {
        [0, 0]
    }
}

/// A table that queues nothing.
pub enum NoStash {}

impl Stash for NoStash {
    fn push(&mut self, _r: Record) -> bool {
        match *self {}
    }
    fn read(&self, _max: u32, _f: &mut dyn FnMut(Record)) {
        match *self {}
    }
    fn pop(&mut self, _n: u32) {
        match *self {}
    }
}

/// What `siginfo` says of a signal: who sent it (0: nobody a PID names), how (`si_code`) and the value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Siginfo {
    pub sender: Pid,
    pub code: i32,
    pub value: u64,
}

/// What a `sigqueue` came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    /// Nothing was queued: the target does not keep it (or the signal is a standard one), and this is what it came to.
    Told(Disposition, Act),
    /// It is in the target's queue.
    Queued,
    /// The sender has no stash for this target and signal yet: it is to send one.
    NeedStash,
    /// The sender cannot pay for one more (EAGAIN).
    Limit,
}

struct Held<Q> {
    q: Q,
    /// The target's [`serial`](Table::serial), the signal, and the sender.
    target: u64,
    sig: u8,
    sender: Pid,
    sender_serial: u64,
    count: u32,
    /// [`Stash::koids`].
    ends: [u64; 2],
    /// The number of the oldest record.
    head: u64,
    /// How many of the front ones are written and not acknowledged.
    inflight: u32,
}

pub(crate) struct Queues<Q> {
    stashes: FMap<u64, Held<Q>>,
    /// `(target, signal, head, stash)`: the stashes of a target and signal in the order of their oldest records.
    order: FSet<(u64, u8, u64, u64)>,
    by_sender: FMap<(u64, u8, u64), u64>,
    next_id: u64,
    next_seq: u64,
    /// The targets whose stashes (all of them, if it is gone) or ignored ones are to be discarded.
    purge: FDeque<(u64, Pid)>,
    /// The targets that have had a stash and are not done with: the room `purge` needs.
    armed: usize,
    /// The koids of the ends of the stashes held ([`Stash::koids`]).
    ends: FSet<u64>,
}

impl<Q> Queues<Q> {
    pub(crate) fn new() -> Queues<Q> {
        Queues {
            stashes: FMap::new(),
            order: FSet::new(),
            by_sender: FMap::new(),
            next_id: 1,
            next_seq: 1,
            purge: FDeque::new(),
            armed: 0,
            ends: FSet::new(),
        }
    }

    /// A target to discard for, into room that was made.
    pub(crate) fn push_purge(&mut self, item: (u64, Pid)) -> bool {
        self.purge.push_back_reserved(item).is_ok()
    }

    pub(crate) fn busy(&self) -> bool {
        !self.purge.is_empty()
    }

    /// The oldest stash of `target` and `sig`, and the oldest record's number of the one after it (`MAX`: there is no other).
    fn first(&self, target: u64, sig: u32) -> Option<(u64, u64)> {
        let s = sig as u8;
        let mut range = self.order.range((
            Bound::Included((target, s, 0, 0)),
            Bound::Included((target, s, u64::MAX, u64::MAX)),
        ));
        let &(_, _, _, id) = range.next()?;
        Some((id, range.next().map_or(u64::MAX, |x| x.2)))
    }

    fn remove(&mut self, id: u64) {
        if let Some(h) = self.stashes.remove(&id) {
            self.order.remove(&(h.target, h.sig, h.head, id));
            self.by_sender.remove(&(h.target, h.sig, h.sender_serial));
            for k in h.ends {
                self.ends.remove(&k);
            }
        }
    }
}

impl<Q: Stash> Queues<Q> {
    /// The first `n` records of stash `id` are done with; a stash with none left goes.
    fn take(&mut self, id: u64, n: u32) {
        let Some(h) = self.stashes.get_mut(&id) else {
            return;
        };
        let n = n.min(h.count);
        h.q.pop(n);
        h.count -= n;
        h.inflight = 0;
        let mut head = None;
        if h.count > 0 {
            h.q.read(1, &mut |r| head = Some(r.seq));
        }
        let (old, new) = ((h.target, h.sig, h.head, id), head);
        match new {
            Some(seq) => {
                h.head = seq;
                let key = (h.target, h.sig, seq, id);
                self.order.remove(&old);
                // (room: one was just taken out)
                let _ = self.order.insert_reserved(key);
            }
            // (empty, or the sender has damaged its own queue)
            None => self.remove(id),
        }
    }
}

impl<T, Q: Stash> Table<T, Q> {
    /// `caller` queues `sig` with `code` and `value` for `target` (`sigqueue`, and `kill` of one process with a real-time signal). A
    /// stash is taken from `stash` if the sender has none for this target and signal.
    pub fn sigqueue(
        &mut self,
        caller: Pid,
        target: Pid,
        sig: u32,
        code: i32,
        value: u64,
        stash: &mut Option<Q>,
    ) -> Result<Sent, Error> {
        if sig > RT_LAST || code != SI_USER && code != SI_QUEUE {
            return Err(Error::BadArgument);
        }
        if !self.sees(caller, target) {
            return Err(Error::NoProcess);
        }
        let to = target;
        let info = Siginfo {
            sender: caller,
            code,
            value,
        };
        let e = self.entry(to).ok_or(Error::NoProcess)?;
        let b = if sig == 0 { 0 } else { bit(sig) };
        let ignored = e.ignored & b != 0 && e.blocked & b == 0;
        let kept = !ignored && (e.state == State::Reserved || (e.caught | e.blocked) & b != 0);
        if sig < RT_FIRST || !kept || matches!(e.state, State::Exited(_)) || to == crate::INIT {
            let (d, act) = self.signal_as(caller, to, sig, info)?;
            return Ok(Sent::Told(d, act));
        }
        let (serial, sender_serial) = (e.serial, self.serial(caller));
        let key = (serial, sig as u8, sender_serial);
        if let Some(&id) = self.queues.by_sender.get(&key) {
            let seq = self.queues.next_seq;
            let h = self.queues.stashes.get_mut(&id).ok_or(Error::NoProcess)?;
            if !h.q.push(Record { seq, code, value }) {
                return Ok(Sent::Limit);
            }
            h.count = h.count.saturating_add(1);
            self.queues.next_seq += 1;
        } else {
            if stash.is_none() {
                return Ok(Sent::NeedStash);
            }
            // every allocation, before anything is changed
            let armed = self.entry(to).is_some_and(|e| e.has_queue);
            self.queues.stashes.reserve(1)?;
            self.queues.order.reserve(1)?;
            self.queues.by_sender.reserve(1)?;
            self.queues.ends.reserve(2)?;
            if !armed {
                let room = self.queues.armed + 1 - self.queues.purge.len();
                self.queues.purge.try_reserve(room)?;
            }
            let Some(mut q) = stash.take() else {
                return Ok(Sent::NeedStash);
            };
            let seq = self.queues.next_seq;
            if !q.push(Record { seq, code, value }) {
                return Ok(Sent::Limit);
            }
            self.queues.next_seq += 1;
            let id = self.queues.next_id;
            self.queues.next_id += 1;
            let ends = q.koids();
            for k in ends {
                let _ = self.queues.ends.insert_reserved(k);
            }
            let _ = self.queues.stashes.insert_reserved(
                id,
                Held {
                    q,
                    target: serial,
                    sig: sig as u8,
                    sender: caller,
                    sender_serial,
                    count: 1,
                    ends,
                    head: seq,
                    inflight: 0,
                },
            );
            let _ = self
                .queues
                .order
                .insert_reserved((serial, sig as u8, seq, id));
            let _ = self.queues.by_sender.insert_reserved(key, id);
            if !armed {
                self.queues.armed += 1;
                if let Some(e) = self.entry_mut(to) {
                    e.has_queue = true;
                }
            }
        }
        if let Some(e) = self.entry_mut(to) {
            e.queued_sigs |= b;
            e.pending |= b;
        }
        self.mark_ready(to);
        Ok(Sent::Queued)
    }

    /// The batch to write for `sig` of the target `serial`: how many of the oldest stash's records come before any other sender's.
    pub(crate) fn batch(&self, serial: u64, sig: u32) -> u32 {
        let Some((id, next)) = self.queues.first(serial, sig) else {
            return 0;
        };
        let Some(h) = self.queues.stashes.get(&id) else {
            return 0;
        };
        let mut n = 0;
        let mut open = true;
        h.q.read(h.count.min(BATCH), &mut |r| {
            open &= r.seq < next;
            n += u32::from(open);
        });
        // (at least one: a sender that has damaged its own queue drains it all the same)
        n.max(1)
    }

    /// The batch of `n` records of `sig` was written to `pid`.
    pub(crate) fn batch_written(&mut self, pid: Pid, sig: u32, n: u32) {
        let serial = self.serial(pid);
        if let Some((id, _)) = self.queues.first(serial, sig) {
            if let Some(h) = self.queues.stashes.get_mut(&id) {
                h.inflight = n.min(h.count);
            }
        }
    }

    /// Whether records of `sig` for `pid` are queued behind the batch of `n` of the oldest stash.
    pub fn behind(&self, pid: Pid, sig: u32, n: u32) -> bool {
        self.queues
            .first(self.serial(pid), sig)
            .is_some_and(|(id, next)| {
                next != u64::MAX || self.queues.stashes.get(&id).is_some_and(|h| h.count > n)
            })
    }

    /// Whether the channel end of `koid` is one of a stash held.
    pub fn holds_end(&self, koid: u64) -> bool {
        self.queues.ends.contains(&koid)
    }

    /// The records of the batch of `n` for `pid` and `sig` (a message is made from them): the sender.
    pub fn records(&self, pid: Pid, sig: u32, n: u32, f: &mut dyn FnMut(Record)) -> Pid {
        let Some((id, _)) = self.queues.first(self.serial(pid), sig) else {
            return 0;
        };
        let Some(h) = self.queues.stashes.get(&id) else {
            return 0;
        };
        h.q.read(n.min(h.count), f);
        h.sender
    }

    /// The batch written for `sig` is acknowledged: its records go.
    pub(crate) fn batch_taken(&mut self, pid: Pid, sig: u32) {
        let serial = self.serial(pid);
        if let Some((id, _)) = self.queues.first(serial, sig) {
            let n = self.queues.stashes.get(&id).map_or(0, |h| h.inflight);
            if n != 0 {
                self.queues.take(id, n);
            }
        }
        self.requeued(pid, sig);
    }

    /// [`Table::returned`].
    pub(crate) fn batch_returned(&mut self, pid: Pid, sig: u32, taken: u32) {
        let serial = self.serial(pid);
        if let Some((id, _)) = self.queues.first(serial, sig) {
            let n = self.queues.stashes.get_mut(&id).map_or(0, |h| {
                let n = taken.min(h.inflight);
                h.inflight = 0;
                n
            });
            if n != 0 {
                self.queues.take(id, n);
            }
        }
        self.requeued(pid, sig);
    }

    /// Set the bit for `sig` by whether `pid` still has a stash of it.
    fn requeued(&mut self, pid: Pid, sig: u32) {
        let left = self.queues.first(self.serial(pid), sig).is_some();
        if let Some(e) = self.entry_mut(pid) {
            let b = bit(sig);
            if left {
                e.queued_sigs |= b;
            } else {
                e.queued_sigs &= !b;
            }
            e.pending = e.pending & !b | (e.queued_sigs | e.bare) & b;
        }
    }

    /// Nothing is sent to `pid` of the signals of `mask` that are queued now: they are to be discarded ([`Table::step`]).
    pub(crate) fn discard(&mut self, pid: Pid, mask: u64) {
        let before = self.queues.next_seq;
        let Some(e) = self.entry_mut(pid) else {
            return;
        };
        e.bare &= !mask;
        e.pending &= !(mask & !e.queued_sigs);
        let mask = mask & e.queued_sigs;
        if mask == 0 {
            return;
        }
        e.purge_mask |= mask;
        let mut left = mask;
        while left != 0 {
            let sig = left.trailing_zeros() + 1;
            left &= left - 1;
            if let Some(b) = e.purge_before.get_mut((sig - RT_FIRST) as usize) {
                *b = before;
            }
        }
        if !e.purge_queued {
            e.purge_queued = true;
            let item = (e.serial, pid);
            // (room was made with the first stash)
            let _ = self.queues.push_purge(item);
        }
    }

    /// Do at most `max` of the discarding; `false` when none is left.
    pub(crate) fn purge_step(&mut self, max: usize) -> bool {
        for _ in 0..max {
            let Some(&(serial, pid)) = self.queues.purge.front() else {
                break;
            };
            self.touch();
            let alive = self
                .entries
                .get(&pid)
                .filter(|e| e.serial == serial && !matches!(e.state, State::Exited(_)));
            let (live, mut mask, before) = match alive {
                Some(e) => (true, e.purge_mask, e.purge_before),
                None => (false, crate::queue::RT_BITS, [u64::MAX; RT_COUNT]),
            };
            let mut found = None;
            while mask != 0 && found.is_none() {
                let sig = mask.trailing_zeros() + 1;
                mask &= mask - 1;
                found = self
                    .queues
                    .first(serial, sig)
                    .map(|(id, _)| (sig, id))
                    .filter(|(_, id)| {
                        let upto = before.get((sig - RT_FIRST) as usize).map_or(0, |&b| b);
                        self.queues.stashes.get(id).is_some_and(|h| h.head < upto)
                    });
            }
            match found {
                // (all of it goes with the stash)
                Some((_, id)) if !live => self.queues.remove(id),
                // (what came after the discarding was asked for stays)
                Some((sig, id)) => {
                    self.queues.take(id, 1);
                    self.requeued(pid, sig);
                }
                None => {
                    self.queues.purge.pop_front();
                    if live {
                        if let Some(e) = self.entry_mut(pid) {
                            (e.purge_queued, e.purge_mask) = (false, 0);
                        }
                        self.mark_ready(pid);
                    } else {
                        self.queues.armed -= 1;
                        if let Some(e) = self.entries.get_mut(&pid).filter(|e| e.serial == serial) {
                            (e.has_queue, e.purge_queued) = (false, false);
                        }
                    }
                }
            }
        }
        self.queues.busy()
    }

    /// A new image has `pid`'s connection (`exec`): what was written to the old one and not acknowledged is written again.
    pub(crate) fn batches_unwritten(&mut self, pid: Pid) {
        let serial = self.serial(pid);
        let mut left = self.entry(pid).map_or(0, |e| e.queued_sigs);
        while left != 0 {
            let sig = left.trailing_zeros() + 1;
            left &= left - 1;
            if let Some((id, _)) = self.queues.first(serial, sig) {
                if let Some(h) = self.queues.stashes.get_mut(&id) {
                    h.inflight = 0;
                }
            }
        }
    }

    /// The sender of the first stash of `sig` for `pid`, for a test.
    pub fn queued_from(&self, pid: Pid, sig: u32) -> Option<Pid> {
        let (id, _) = self.queues.first(self.serial(pid), sig)?;
        self.queues.stashes.get(&id).map(|h| h.sender)
    }

    /// How many stashes and records there are, for a test.
    pub fn queue_totals(&self) -> (usize, u64) {
        (
            self.queues.stashes.len(),
            self.queues
                .stashes
                .values()
                .map(|h| u64::from(h.count))
                .sum(),
        )
    }
}
