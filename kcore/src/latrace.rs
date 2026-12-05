//! The accounting of the latency trace (`kernel/src/latency.rs`, KSC1, SFU2), apart from the machine so that it is tested on the host: per syscall number, how
//! often a call returned and how long it took from entry to return, and how long the big kernel lock was held and waited for **by that call**.
//!
//! The attribution of a lock wait or hold is to the call the hart is serving, which is a word of the hart (`current`: 0 is "none", a section outside a
//! call). A call that blocks is switched out and the hart serves something else, so the word is **parked** with the thread when it is switched out
//! ([`park`]) and **restored** when the thread is switched back in ([`resume`]), on whichever hart it resumes on: then the whole of a blocking call, the
//! sections after its wake included, is booked to it, and `(WAIT_TOTAL + HOLD_TOTAL) / SYS_TOTAL` is exact, not a lower bound (before SFU2 nothing restored
//! the word, and the sections after a wake went to slot 0).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// The tables of one trace: `N` syscall numbers (the last takes every number past it).
pub struct SyscallTrace<const N: usize> {
    holds: [AtomicU64; N],
    hold_total: [AtomicU64; N],
    hold_max: [AtomicU64; N],
    wait_total: [AtomicU64; N],
    wait_max: [AtomicU64; N],
    calls: [AtomicU64; N],
    sys_total: [AtomicU64; N],
}

/// One syscall's figures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallFigures {
    pub holds: u64,
    pub hold_total: u64,
    pub hold_max: u64,
    pub wait_total: u64,
    pub wait_max: u64,
    pub calls: u64,
    pub sys_total: u64,
}

impl<const N: usize> Default for SyscallTrace<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> SyscallTrace<N> {
    pub const fn new() -> Self {
        Self {
            holds: [const { AtomicU64::new(0) }; N],
            hold_total: [const { AtomicU64::new(0) }; N],
            hold_max: [const { AtomicU64::new(0) }; N],
            wait_total: [const { AtomicU64::new(0) }; N],
            wait_max: [const { AtomicU64::new(0) }; N],
            calls: [const { AtomicU64::new(0) }; N],
            sys_total: [const { AtomicU64::new(0) }; N],
        }
    }

    /// The slot of syscall number `n` (numbers past the table share its last slot; slot 0 is "no call").
    fn slot(n: usize) -> usize {
        n.min(N.saturating_sub(1))
    }

    /// A call `n` begins on the hart whose word is `current`.
    pub fn begin(&self, current: &AtomicU32, n: usize) {
        current.store(Self::slot(n) as u32, Relaxed);
    }

    /// The call `n` that began at `began` returns at `now` (the hart's word is `current`): its total time is recorded and the attribution ends.
    pub fn end(&self, current: &AtomicU32, n: usize, began: u64, now: u64) {
        let n = Self::slot(n);
        if let (Some(c), Some(t)) = (self.calls.get(n), self.sys_total.get(n)) {
            c.fetch_add(1, Relaxed);
            t.fetch_add(now.saturating_sub(began), Relaxed);
        }
        current.store(0, Relaxed);
    }

    /// A take of the big lock on the hart `current` finished: it waited `waited`.
    pub fn acquired(&self, current: &AtomicU32, waited: u64) {
        let n = current.load(Relaxed) as usize;
        if let (Some(t), Some(m)) = (self.wait_total.get(n), self.wait_max.get(n)) {
            t.fetch_add(waited, Relaxed);
            m.fetch_max(waited, Relaxed);
        }
    }

    /// The outermost release of the big lock on the hart `current`, after `held` cycles.
    pub fn released(&self, current: &AtomicU32, held: u64) {
        let n = current.load(Relaxed) as usize;
        if let (Some(c), Some(t), Some(m)) = (
            self.holds.get(n),
            self.hold_total.get(n),
            self.hold_max.get(n),
        ) {
            c.fetch_add(1, Relaxed);
            t.fetch_add(held, Relaxed);
            m.fetch_max(held, Relaxed);
        }
    }

    /// The figures of syscall slot `n` (all zero past the table).
    pub fn figures(&self, n: usize) -> CallFigures {
        let g = |a: &[AtomicU64; N]| a.get(n).map_or(0, |v| v.load(Relaxed));
        CallFigures {
            holds: g(&self.holds),
            hold_total: g(&self.hold_total),
            hold_max: g(&self.hold_max),
            wait_total: g(&self.wait_total),
            wait_max: g(&self.wait_max),
            calls: g(&self.calls),
            sys_total: g(&self.sys_total),
        }
    }

    /// The longest hold of slot `n`, which a test window takes and starts again.
    pub fn take_hold_max(&self, n: usize) -> u64 {
        self.hold_max.get(n).map_or(0, |v| v.swap(0, Relaxed))
    }

    /// The slots there are.
    pub const fn len(&self) -> usize {
        N
    }

    pub const fn is_empty(&self) -> bool {
        N == 0
    }
}

/// The hart whose word is `current` switches the thread out: the call it was serving goes with the thread (returned), and the hart serves none until the next
/// thread says otherwise. Called after the thread's last section under the lock is booked (`released`), so that section is the call's.
pub fn park(current: &AtomicU32) -> u32 {
    current.swap(0, Relaxed)
}

/// The thread switched back in on the hart whose word is `current` (not necessarily the hart it left): it serves the call it parked.
pub fn resume(current: &AtomicU32, parked: u32) {
    current.store(parked, Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    const N: usize = 8;

    /// The model of two harts and a clock: a thread's call is `begin`, a blocking call `park`s and `resume`s (on the same hart or on another), and every lock take
    /// and release is booked to what the hart serves. A call that is switched out and back in has the whole of its time in locks charged to it, and none of it to slot 0.
    #[test]
    fn a_call_switched_out_and_back_in_is_charged_all_of_its_time() {
        let t = SyscallTrace::<N>::new();
        let (h0, h1) = (AtomicU32::new(0), AtomicU32::new(0));
        // thread A: call 5 on hart 0: waits 3, holds 10 before it blocks (the release comes before the switch)
        t.begin(&h0, 5);
        t.acquired(&h0, 3);
        t.released(&h0, 10);
        let a = park(&h0);
        assert_eq!(a, 5);
        // hart 0 serves thread B's call 6, hart 1 runs the idle thread
        t.begin(&h0, 6);
        t.acquired(&h0, 1);
        t.released(&h0, 2);
        t.end(&h0, 6, 100, 120);
        // A wakes on hart 1: it waits 4 and holds 20 for the sections after its wake, and returns
        resume(&h1, a);
        t.acquired(&h1, 4);
        t.released(&h1, 20);
        t.end(&h1, 5, 0, 500);
        let c5 = t.figures(5);
        assert_eq!(
            (
                c5.wait_total,
                c5.hold_total,
                c5.holds,
                c5.calls,
                c5.sys_total
            ),
            (7, 30, 2, 1, 500)
        );
        assert_eq!(c5.wait_max, 4);
        assert_eq!(c5.hold_max, 20);
        let c6 = t.figures(6);
        assert_eq!(
            (c6.wait_total, c6.hold_total, c6.calls, c6.sys_total),
            (1, 2, 1, 20)
        );
        let c0 = t.figures(0);
        assert_eq!(
            (c0.wait_total, c0.hold_total, c0.holds),
            (0, 0, 0),
            "nothing is booked to no call"
        );
        assert_eq!(
            h0.load(Relaxed) + h1.load(Relaxed),
            0,
            "the attribution ends with the call"
        );
    }

    /// What the thread does after it is switched back in without `resume` (the trace before SFU2) is booked to slot 0: the check that this test can fail.
    #[test]
    fn without_a_resume_the_rest_of_the_call_is_lost() {
        let t = SyscallTrace::<N>::new();
        let h = AtomicU32::new(0);
        t.begin(&h, 5);
        let _ = park(&h);
        t.acquired(&h, 4);
        t.released(&h, 20);
        t.end(&h, 5, 0, 100);
        assert_eq!(t.figures(5).hold_total, 0);
        assert_eq!(t.figures(0).hold_total, 20);
    }

    #[test]
    fn a_number_past_the_table_shares_its_last_slot() {
        let t = SyscallTrace::<N>::new();
        let h = AtomicU32::new(0);
        t.begin(&h, 1000);
        t.released(&h, 5);
        t.end(&h, 1000, 0, 9);
        assert_eq!(t.figures(N - 1).calls, 1);
        assert_eq!(t.figures(N - 1).hold_total, 5);
        assert_eq!(t.take_hold_max(N - 1), 5);
        assert_eq!(t.take_hold_max(N - 1), 0);
    }
}
