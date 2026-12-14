//! The accounting of the latency trace (`kernel/src/latency.rs`, KSC1), apart from the machine so that it is tested on the host: per syscall number, how
//! often a call returned and how long it took from entry to return.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// The tables of one trace: `N` syscall numbers (the last takes every number past it).
pub struct SyscallTrace<const N: usize> {
    calls: [AtomicU64; N],
    sys_total: [AtomicU64; N],
}

/// One syscall's figures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallFigures {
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
            calls: [const { AtomicU64::new(0) }; N],
            sys_total: [const { AtomicU64::new(0) }; N],
        }
    }

    /// The slot of syscall number `n` (numbers past the table share its last slot).
    fn slot(n: usize) -> usize {
        n.min(N.saturating_sub(1))
    }

    /// The call `n` that began at `began` returns at `now`: its total time is recorded (a call that blocks counts the time it slept).
    pub fn end(&self, n: usize, began: u64, now: u64) {
        let n = Self::slot(n);
        if let (Some(c), Some(t)) = (self.calls.get(n), self.sys_total.get(n)) {
            c.fetch_add(1, Relaxed);
            t.fetch_add(now.saturating_sub(began), Relaxed);
        }
    }

    /// The figures of syscall slot `n` (all zero past the table).
    pub fn figures(&self, n: usize) -> CallFigures {
        let g = |a: &[AtomicU64; N]| a.get(n).map_or(0, |v| v.load(Relaxed));
        CallFigures {
            calls: g(&self.calls),
            sys_total: g(&self.sys_total),
        }
    }

    /// The slots there are.
    pub const fn len(&self) -> usize {
        N
    }

    pub const fn is_empty(&self) -> bool {
        N == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const N: usize = 8;

    #[test]
    fn each_return_adds_the_time_from_its_own_entry() {
        let t = SyscallTrace::<N>::new();
        t.end(5, 100, 120);
        t.end(6, 0, 7);
        t.end(5, 0, 500);
        // (a counter that reads lower than the entry's adds nothing)
        t.end(6, 9, 3);
        assert_eq!(
            t.figures(5),
            CallFigures {
                calls: 2,
                sys_total: 520
            }
        );
        assert_eq!(
            t.figures(6),
            CallFigures {
                calls: 2,
                sys_total: 7
            }
        );
        assert_eq!(t.figures(1), CallFigures::default());
    }

    #[test]
    fn a_number_past_the_table_shares_its_last_slot() {
        let t = SyscallTrace::<N>::new();
        t.end(1000, 0, 9);
        t.end(N - 1, 0, 1);
        assert_eq!(
            t.figures(N - 1),
            CallFigures {
                calls: 2,
                sys_total: 10
            }
        );
        assert_eq!(t.figures(N), CallFigures::default());
    }
}
