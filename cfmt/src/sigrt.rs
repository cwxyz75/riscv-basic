//! SGN8: a program's queues of real-time signals (34 to 64): what has reached it and not been delivered, in order of arrival within a
//! number (the lowest number is chosen by the pending set, `sigtab`). Four sources, merged by a count of arrivals:
//!
//! - **the server's batch**: at most one a signal, of one sender, up to 32 records (`pidd` sends the next when this one is
//!   acknowledged, so a slow program's signals wait in the server, where their sender pays for them);
//! - **the program's own queue**: `sigqueue` to itself, `pthread_sigqueue`, `raise` and `pthread_kill`, on the heap;
//! - **a timer's expiry**, which the caller keeps with the timer and offers by its number;
//! - **a bare instance**: raised with no record (a group's `kill`, or a `kill` that could not be queued); one at most.
//!
//! Nothing here allocates but [`Queue::push_local`], so the signal thread, which must not, may call the rest.

use alloc::collections::VecDeque;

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
    /// A record. `batch_done`: it was the last of the server's batch, which is now to be acknowledged.
    Record { record: Record, batch_done: bool },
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
    };

    fn holds(&self) -> bool {
        self.next < self.len
    }
}

struct Local {
    sig: u8,
    /// The thread it is for (0: the process).
    to: u64,
    seq: u64,
    record: Record,
}

pub struct Queue {
    batch: [Batch; COUNT],
    local: VecDeque<Local>,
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
            batch: [Batch::EMPTY; COUNT],
            local: VecDeque::new(),
            bare: 0,
        }
    }

    /// The server's batch of `sig` arrived as arrival `seq`. False: it holds nothing (to be acknowledged at once).
    pub fn set_batch(&mut self, sig: i32, records: impl Iterator<Item = Record>, seq: u64) -> bool {
        let Some(i) = index(sig) else {
            return false;
        };
        let b = &mut self.batch[i];
        (b.next, b.len, b.seq) = (0, 0, seq);
        for (to, r) in b.records.iter_mut().zip(records) {
            *to = r;
            b.len += 1;
        }
        b.holds()
    }

    /// Queue one of the program's own for the thread `to` (0: the process). False: no memory (nothing was queued).
    #[must_use]
    pub fn push_local(&mut self, sig: i32, to: u64, record: Record, seq: u64) -> bool {
        if index(sig).is_none() || self.local.try_reserve(1).is_err() {
            return false;
        }
        self.local.push_back(Local {
            sig: sig as u8,
            to,
            seq,
            record,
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
        let batch = (to == 0 && self.batch[i].holds()).then_some(self.batch[i].seq);
        let at = self
            .local
            .iter()
            .position(|l| l.sig == sig as u8 && l.to == to);
        let local = at.and_then(|p| self.local.get(p)).map(|l| l.seq);
        let oldest = [batch, local, timer].into_iter().flatten().min();
        match oldest {
            Some(s) if batch == Some(s) => {
                let b = &mut self.batch[i];
                let record = b.records[usize::from(b.next)];
                b.next += 1;
                Taken::Record {
                    record,
                    batch_done: !b.holds(),
                }
            }
            Some(s) if local == Some(s) => match at.and_then(|p| self.local.remove(p)) {
                Some(l) => Taken::Record {
                    record: l.record,
                    batch_done: false,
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
        to == 0 && (self.batch[i].holds() || self.bare & bit(sig) != 0)
            || self.local.iter().any(|l| l.sig == sig as u8 && l.to == to)
    }

    /// Every instance of `sig` for the process and for the thread `tid` goes (it is ignored now). True: a batch of the server's was among them, to be acknowledged.
    pub fn discard(&mut self, sig: i32, tid: u64) -> bool {
        let Some(i) = index(sig) else {
            return false;
        };
        self.local
            .retain(|l| l.sig != sig as u8 || l.to != 0 && l.to != tid);
        self.bare &= !bit(sig);
        let held = self.batch[i].holds();
        (self.batch[i].next, self.batch[i].len) = (0, 0);
        held
    }

    /// `exec`: the server's batches are given back. `f` gets each signal and how many of its records were taken.
    pub fn give_back(&mut self, mut f: impl FnMut(i32, u32)) {
        for (i, b) in self.batch.iter_mut().enumerate() {
            if b.holds() {
                f(FIRST + i as i32, u32::from(b.next));
                (b.next, b.len) = (0, 0);
            }
        }
    }

    /// The oldest of the program's own for the process or for the thread `tid`, with whose it is: what an `exec` takes along.
    pub fn oldest_local(&self, tid: u64) -> Option<(i32, u64, Record)> {
        self.local
            .iter()
            .find(|l| l.to == 0 || l.to == tid)
            .map(|l| (i32::from(l.sig), l.to, l.record))
    }

    /// [`Queue::oldest_local`] has been taken along.
    pub fn drop_local(&mut self, sig: i32, to: u64) {
        if let Some(at) = self
            .local
            .iter()
            .position(|l| i32::from(l.sig) == sig && l.to == to)
        {
            self.local.remove(at);
        }
    }

    /// The thread `to` ended: what was queued for it goes.
    pub fn drop_thread(&mut self, to: u64) {
        if to != 0 {
            self.local.retain(|l| l.to != to);
        }
    }

    /// A `fork` child has nothing pending.
    pub fn clear(&mut self) {
        for b in &mut self.batch {
            (b.next, b.len) = (0, 0);
        }
        self.local.clear();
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

    fn values(q: &mut Queue, sig: i32, to: u64) -> Vec<u64> {
        let mut v = Vec::new();
        while let Taken::Record { record, .. } = q.take(sig, to, None) {
            v.push(record.value);
        }
        v
    }

    #[test]
    fn the_sources_merge_by_arrival_within_a_number_and_a_thread() {
        let mut q = Queue::new();
        assert!(q.push_local(34, 0, rec(1), 1));
        assert!(q.set_batch(34, [rec(2), rec(3)].into_iter(), 2));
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
        let mut q = Queue::new();
        assert!(q.set_batch(40, [rec(1), rec(2)].into_iter(), 1));
        for (value, done) in [(1, false), (2, true)] {
            assert_eq!(
                q.take(40, 0, None),
                Taken::Record {
                    record: rec(value),
                    batch_done: done
                }
            );
        }
        assert!(!q.set_batch(40, core::iter::empty(), 2));
        // (a batch longer than a message holds is cut)
        assert!(q.set_batch(40, (0..40).map(rec), 3));
        assert_eq!(values(&mut q, 40, 0).len(), BATCH);
    }

    #[test]
    fn a_timer_is_taken_in_its_turn_and_a_bare_instance_last() {
        let mut q = Queue::new();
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
        let mut q = Queue::new();
        assert!(q.set_batch(34, [rec(1)].into_iter(), 1));
        assert!(q.push_local(34, 0x10u64, rec(2), 2));
        assert!(q.push_local(35, 0x10u64, rec(3), 3));
        assert!(q.push_local(35, 0, rec(4), 4));
        assert!(q.discard(34, 0x10));
        assert!(!q.more(34, 0) && !q.more(34, 0x10u64));
        assert!(!q.discard(34, 0x10));
        q.drop_thread(0x10u64);
        assert!(!q.more(35, 0x10u64) && q.more(35, 0));
        q.clear();
        assert!(!q.more(35, 0));
    }

    #[test]
    fn a_standard_signal_is_not_queued() {
        let mut q = Queue::new();
        assert!(!q.push_local(10, 0, rec(1), 1));
        assert!(!q.set_batch(33, [rec(1)].into_iter(), 1));
        q.raise_bare(10);
        assert_eq!(q.take(10, 0, None), Taken::Nothing);
    }
}
