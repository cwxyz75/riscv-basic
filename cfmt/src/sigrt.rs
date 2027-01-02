//! SGN8: a program's queues of real-time signals (34 to 64): what has reached it and not been delivered, in order of arrival within a
//! number (the lowest number is chosen by the pending set, `sigtab`). Four sources, merged by a count of arrivals:
//!
//! - **the server's batch**: at most one a signal, of one sender, up to 32 records (`pidd` sends the next when this one is
//!   acknowledged, so a slow program's signals wait in the server, where their sender pays for them);
//! - **the program's own queue**: `sigqueue` to itself, `pthread_sigqueue`, `raise` and `pthread_kill`, on the heap;
//! - **a timer's expiry**, which the caller keeps with the timer and offers by its number;
//! - **a bare instance**: raised with no record (a group's `kill`, or a `kill` that could not be queued); one at most.
//!
//! Nothing here allocates but [`Queue::reserve`] and [`Queue::push_local`], so the signal thread, which must not, may call the rest.
//!
//! The server's batches are most of the queue's bytes, and are kept on the heap: [`Queue::reserve`] makes their room once, at a program's start, so that a
//! static of this type costs no process its private pages (DL6: `libos.so`'s writable data is paid by every process).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// The first real-time signal and the last.
pub const FIRST: i32 = 34;
pub const LAST: i32 = 64;
const COUNT: usize = (LAST - FIRST + 1) as usize;
/// The most records one batch holds.
pub const BATCH: usize = 32;

/// One queued signal: `si_code`, the sender's PID (0: none) and the value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Record {
    pub code: i32,
    pub pid: u32,
    pub value: u64,
}

/// What [`Queue::take`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// A record. `batch_done`: it was the last of the server's batch, which is now to be acknowledged; `more`: the server holds
    /// more of the signal, which come then.
    Record {
        record: Record,
        batch_done: bool,
        more: bool,
    },
    /// The timer's expiry that was offered.
    Timer,
    /// The instance with no record.
    Bare,
    /// Nothing is queued.
    Nothing,
}

#[derive(Clone, Copy)]
struct Batch {
    records: [Record; BATCH],
    next: u8,
    len: u8,
    seq: u64,
    /// The server holds more behind these.
    more: bool,
    /// Held back from the taking while it is given back ([`Queue::hold_back`]).
    held: bool,
}

impl Batch {
    const EMPTY: Batch = Batch {
        records: [Record {
            code: 0,
            pid: 0,
            value: 0,
        }; BATCH],
        next: 0,
        len: 0,
        seq: 0,
        more: false,
        held: false,
    };

    fn holds(&self) -> bool {
        self.next < self.len && !self.held
    }
}

struct Local {
    /// The thread it is for (0: the process).
    to: u64,
    seq: u64,
    record: Record,
    /// Held back from the taking while an `exec` takes it along ([`Queue::hold_local`]).
    held: bool,
}

pub struct Queue {
    /// A batch a signal; empty until [`Queue::reserve`].
    batch: Vec<Batch>,
    local: [VecDeque<Local>; COUNT],
    bare: u64,
}

fn index(sig: i32) -> Option<usize> {
    (FIRST..=LAST)
        .contains(&sig)
        .then(|| (sig - FIRST) as usize)
}

fn bit(sig: i32) -> u64 {
    1 << (sig - 1)
}

impl Queue {
    pub const fn new() -> Queue {
        Queue {
            batch: Vec::new(),
            local: [const { VecDeque::new() }; COUNT],
            bare: 0,
        }
    }

    /// Make room for the server's batches. False: no memory. Until it has succeeded the queue holds none of the server's.
    #[must_use]
    pub fn reserve(&mut self) -> bool {
        if self.batch.is_empty() {
            if self.batch.try_reserve_exact(COUNT).is_err() {
                return false;
            }
            self.batch.resize(COUNT, Batch::EMPTY); // (room: no allocation)
        }
        true
    }

    /// The server's batch of `sig` arrived as arrival `seq`, `more` of the signal queued behind it. One that follows a batch with
    /// more behind it keeps that batch's arrival: it was queued before what arrived here since. False: it holds nothing (to be
    /// acknowledged at once).
    pub fn set_batch(
        &mut self,
        sig: i32,
        records: impl Iterator<Item = Record>,
        seq: u64,
        more: bool,
    ) -> bool {
        let Some(i) = index(sig) else {
            return false;
        };
        let Some(b) = self.batch.get_mut(i) else {
            return false;
        };
        let seq = if b.more { b.seq } else { seq };
        (b.next, b.len, b.seq, b.more, b.held) = (0, 0, seq, more, false);
        for (to, r) in b.records.iter_mut().zip(records) {
            *to = r;
            b.len += 1;
        }
        b.holds()
    }

    /// Queue one of the program's own for the thread `to` (0: the process). False: no memory (nothing was queued).
    #[must_use]
    pub fn push_local(&mut self, sig: i32, to: u64, record: Record, seq: u64) -> bool {
        let Some(local) = index(sig).map(|i| &mut self.local[i]) else {
            return false;
        };
        if local.try_reserve(1).is_err() {
            return false;
        }
        local.push_back(Local {
            to,
            seq,
            record,
            held: false,
        });
        true
    }

    /// `sig` was raised with no record.
    pub fn raise_bare(&mut self, sig: i32) {
        if index(sig).is_some() {
            self.bare |= bit(sig);
        }
    }

    /// Take the oldest instance of `sig` for the thread `to` (0: the process). `timer` is the arrival of the oldest timer's expiry
    /// that could be it.
    pub fn take(&mut self, sig: i32, to: u64, timer: Option<u64>) -> Taken {
        let Some(i) = index(sig) else {
            return Taken::Nothing;
        };
        let batch = self
            .batch
            .get(i)
            .filter(|b| to == 0 && b.holds())
            .map(|b| b.seq);
        let at = self.local[i].iter().position(|l| l.to == to && !l.held);
        let local = at.and_then(|p| self.local[i].get(p)).map(|l| l.seq);
        let oldest = [batch, local, timer].into_iter().flatten().min();
        match oldest {
            Some(s) if batch == Some(s) => {
                let Some(b) = self.batch.get_mut(i) else {
                    return Taken::Nothing;
                };
                let record = b.records[usize::from(b.next)];
                b.next += 1;
                Taken::Record {
                    record,
                    batch_done: !b.holds(),
                    more: b.more,
                }
            }
            Some(s) if local == Some(s) => match at.and_then(|p| self.local[i].remove(p)) {
                Some(l) => Taken::Record {
                    record: l.record,
                    batch_done: false,
                    more: false,
                },
                None => Taken::Nothing,
            },
            Some(_) => Taken::Timer,
            None if to == 0 && self.bare & bit(sig) != 0 => {
                self.bare &= !bit(sig);
                Taken::Bare
            }
            None => Taken::Nothing,
        }
    }

    /// Whether more of `sig` is queued here for the thread `to` (0: the process), timers aside.
    pub fn more(&self, sig: i32, to: u64) -> bool {
        let Some(i) = index(sig) else {
            return false;
        };
        to == 0 && (self.batch.get(i).is_some_and(Batch::holds) || self.bare & bit(sig) != 0)
            || self.local[i].iter().any(|l| l.to == to && !l.held)
    }

    /// Every instance of `sig` goes, for whatever thread (it is ignored now). True: a batch of the server's was among them, to
    /// be acknowledged.
    pub fn discard(&mut self, sig: i32) -> bool {
        let Some(i) = index(sig) else {
            return false;
        };
        self.local[i].clear();
        self.bare &= !bit(sig);
        let Some(b) = self.batch.get_mut(i) else {
            return false;
        };
        let held = b.holds();
        if !b.held {
            (b.next, b.len, b.more) = (0, 0, false);
        }
        held
    }

    /// `exec`: the server's batches are to be given back. `f` gets each signal and how many of its records were taken; they are
    /// held back from the taking until [`Queue::given`] says how that went.
    pub fn hold_back(&mut self, mut f: impl FnMut(i32, u32)) {
        for (i, b) in self.batch.iter_mut().enumerate() {
            if b.holds() {
                f(FIRST + i as i32, u32::from(b.next));
                b.held = true;
            }
        }
    }

    /// The batch of `sig` held back is the server's again (`gone`), or is still the program's.
    pub fn given(&mut self, sig: i32, gone: bool) {
        if let Some(b) = index(sig).and_then(|i| self.batch.get_mut(i)) {
            if b.held && gone {
                (b.next, b.len, b.more) = (0, 0, false);
            }
            b.held = false;
        }
    }

    /// How many of the program's own are for the process or for the thread `tid`.
    pub fn locals(&self, tid: u64) -> usize {
        let mine = |l: &&Local| l.to == 0 || l.to == tid;
        self.local
            .iter()
            .map(|q| q.iter().filter(mine).count())
            .sum()
    }

    /// The oldest of the program's own of the lowest signal that is for the process or for the thread `tid`, with whose it is:
    /// what an `exec` takes along. It is held back from the taking until [`Queue::done_local`].
    pub fn hold_local(&mut self, tid: u64) -> Option<(i32, u64, Record)> {
        self.local.iter_mut().enumerate().find_map(|(i, q)| {
            q.iter_mut()
                .find(|l| !l.held && (l.to == 0 || l.to == tid))
                .map(|l| {
                    l.held = true;
                    (FIRST + i as i32, l.to, l.record)
                })
        })
    }

    /// The one of `sig` held back has been taken along (`gone`), or is still the program's.
    pub fn done_local(&mut self, sig: i32, gone: bool) {
        let Some(q) = index(sig).map(|i| &mut self.local[i]) else {
            return;
        };
        if let Some(at) = q.iter().position(|l| l.held) {
            if gone {
                q.remove(at);
            } else if let Some(l) = q.get_mut(at) {
                l.held = false;
            }
        }
    }

    /// The thread `to` ended: what was queued for it goes.
    pub fn drop_thread(&mut self, to: u64) {
        if to != 0 {
            for q in &mut self.local {
                q.retain(|l| l.to != to);
            }
        }
    }

    /// A `fork` child has nothing pending.
    pub fn clear(&mut self) {
        for b in &mut self.batch {
            (b.next, b.len, b.more, b.held) = (0, 0, false, false);
        }
        for q in &mut self.local {
            q.clear();
        }
        self.bare = 0;
    }
}

impl Default for Queue {
    fn default() -> Queue {
        Queue::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn rec(value: u64) -> Record {
        Record {
            code: -1,
            pid: 7,
            value,
        }
    }

    fn queue() -> Queue {
        let mut q = Queue::new();
        assert!(q.reserve());
        q
    }

    fn values(q: &mut Queue, sig: i32, to: u64) -> Vec<u64> {
        let mut v = Vec::new();
        while let Taken::Record { record, .. } = q.take(sig, to, None) {
            v.push(record.value);
        }
        v
    }

    #[test]
    fn the_sources_merge_by_arrival_within_a_number_and_a_thread() {
        let mut q = queue();
        assert!(q.push_local(34, 0, rec(1), 1));
        assert!(q.set_batch(34, [rec(2), rec(3)].into_iter(), 2, false));
        assert!(q.push_local(34, 0, rec(4), 3));
        assert!(q.push_local(34, 0x10u64, rec(100), 0));
        assert!(q.push_local(35, 0, rec(50), 0));
        assert_eq!(values(&mut q, 34, 0), [1, 2, 3, 4]);
        assert!(!q.more(34, 0) && q.more(34, 0x10u64) && q.more(35, 0));
        assert_eq!(values(&mut q, 34, 0x10), [100]);
        assert_eq!(values(&mut q, 35, 0), [50]);
    }

    #[test]
    fn the_last_of_a_batch_says_so() {
        let mut q = queue();
        assert!(q.set_batch(40, [rec(1), rec(2)].into_iter(), 1, false));
        for (value, done) in [(1, false), (2, true)] {
            assert_eq!(
                q.take(40, 0, None),
                Taken::Record {
                    record: rec(value),
                    batch_done: done,
                    more: false
                }
            );
        }
        assert!(!q.set_batch(40, core::iter::empty(), 2, false));
        // (a batch longer than a message holds is cut)
        assert!(q.set_batch(40, (0..40).map(rec), 3, false));
        assert_eq!(values(&mut q, 40, 0).len(), BATCH);
    }

    #[test]
    fn a_timer_is_taken_in_its_turn_and_a_bare_instance_last() {
        let mut q = queue();
        q.raise_bare(34);
        q.raise_bare(34);
        assert!(q.push_local(34, 0, rec(1), 5));
        assert_eq!(q.take(34, 0, Some(4)), Taken::Timer);
        assert!(matches!(q.take(34, 0, Some(9)), Taken::Record { .. }));
        assert_eq!(q.take(34, 0, Some(9)), Taken::Timer);
        assert!(q.more(34, 0));
        assert_eq!(q.take(34, 0, None), Taken::Bare);
        assert_eq!(q.take(34, 0, None), Taken::Nothing);
    }

    #[test]
    fn discarding_and_a_threads_end_leave_the_others() {
        let mut q = queue();
        assert!(q.set_batch(34, [rec(1)].into_iter(), 1, false));
        assert!(q.push_local(34, 0x10u64, rec(2), 2));
        assert!(q.push_local(35, 0x10u64, rec(3), 3));
        assert!(q.push_local(35, 0, rec(4), 4));
        assert!(q.discard(34));
        assert!(!q.more(34, 0) && !q.more(34, 0x10u64));
        assert!(!q.discard(34));
        q.drop_thread(0x10u64);
        assert!(!q.more(35, 0x10u64) && q.more(35, 0));
        q.clear();
        assert!(!q.more(35, 0));
    }

    #[test]
    fn what_follows_a_batch_keeps_its_place_and_a_held_back_batch_returns() {
        let mut q = queue();
        assert!(q.set_batch(34, [rec(1)].into_iter(), 1, true));
        assert!(q.push_local(34, 0, rec(9), 2));
        assert!(matches!(
            q.take(34, 0, None),
            Taken::Record {
                batch_done: true,
                more: true,
                ..
            }
        ));
        assert!(q.set_batch(34, [rec(2), rec(3)].into_iter(), 3, false));
        assert!(matches!(q.take(34, 0, None), Taken::Record { .. }));
        let mut back = Vec::new();
        q.hold_back(|sig, taken| back.push((sig, taken)));
        assert_eq!(back, [(34, 1)]);
        // (held back: not to be taken)
        assert!(matches!(q.take(34, 0, None), Taken::Record { record, .. } if record == rec(9)));
        assert!(!q.more(34, 0));
        q.given(34, false);
        assert_eq!(values(&mut q, 34, 0), [3]);
        assert!(q.set_batch(34, [rec(4)].into_iter(), 4, false));
        q.hold_back(|_, _| {});
        q.given(34, true);
        assert!(!q.more(34, 0));
    }

    #[test]
    fn a_held_local_is_not_taken_and_what_is_removed_is_that_one() {
        let mut q = queue();
        assert!(q.push_local(34, 0, rec(1), 1));
        assert!(q.push_local(34, 0, rec(2), 2));
        let (sig, to, record) = q.hold_local(0x10).unwrap();
        assert_eq!((sig, to, record), (34, 0, rec(1)));
        assert_eq!(values(&mut q, 34, 0), [2]);
        assert!(!q.more(34, 0));
        q.done_local(34, false);
        assert_eq!(values(&mut q, 34, 0), [1]);
        assert!(q.push_local(34, 0, rec(3), 3));
        assert!(q.hold_local(0x10).is_some());
        q.done_local(34, true);
        assert!(!q.more(34, 0));
        assert!(q.push_local(34, 0x20, rec(4), 4));
        assert!(!q.discard(34));
        assert!(!q.more(34, 0x20));
    }

    #[test]
    fn a_standard_signal_is_not_queued() {
        let mut q = queue();
        assert!(!q.push_local(10, 0, rec(1), 1));
        assert!(!q.set_batch(33, [rec(1)].into_iter(), 1, false));
        q.raise_bare(10);
        assert_eq!(q.take(10, 0, None), Taken::Nothing);
    }

    #[test]
    fn a_queue_with_no_room_holds_none_of_the_servers() {
        let mut q = Queue::new();
        assert!(!q.set_batch(34, [rec(1)].into_iter(), 1, false));
        assert_eq!(q.take(34, 0, None), Taken::Nothing);
        assert!(!q.more(34, 0) && !q.discard(34));
        assert!(q.reserve() && q.reserve());
        assert!(q.set_batch(34, [rec(1)].into_iter(), 1, false));
        assert_eq!(values(&mut q, 34, 0), [1]);
    }
}
