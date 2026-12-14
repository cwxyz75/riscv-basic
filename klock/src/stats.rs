//! The lock-take counters (KSC1, OD275: acceptance is structural): per hart and per lock class, how many times a lock of the class was
//! taken, how many of those takes had to wait, and how long the waits were. The suite reads them through `debug_stat` 310 to 315 and
//! brackets a call with them, so "this call takes no `AS`" and "this call takes `OBJ` twice" are assertions, not timings.
//!
//! One [`HartStats`] belongs to one hart and only that hart writes it (a lock is taken with interrupts off, so no handler on the hart
//! interleaves a write); other harts read it. Every word is a plain load and a plain store, not a read-modify-write (the `Atomic*` type is
//! only the way Rust lets another hart read a word the owner writes). Counting is in every build.
use crate::Class;
use core::sync::atomic::{AtomicU64, Ordering};

/// How many classes there are (the cells are indexed by the class's number less one).
pub const CLASSES: usize = Class::ALL.len();

/// What the counters hold for one class on one hart.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Counts {
    /// Takes since boot (an outermost take of a reentrant class; a `try_lock` that got the lock counts, one that did not does not).
    pub takes: u64,
    /// The takes that found the lock held and waited (a take that took the lock at its first look is not one).
    pub contended: u64,
    /// The time the contended takes waited, in the machine's clock units (from the first wait step to the lock being theirs).
    pub waited: u64,
}

/// One hart's counters.
pub struct HartStats {
    cells: [[AtomicU64; 3]; CLASSES],
}

impl Default for HartStats {
    fn default() -> Self {
        Self::new()
    }
}

/// The cell of a class: its number is 1 to `CLASSES`.
fn index(class: Class) -> usize {
    (class as usize).wrapping_sub(1)
}

impl HartStats {
    pub const fn new() -> HartStats {
        HartStats {
            cells: [const { [const { AtomicU64::new(0) }; 3] }; CLASSES],
        }
    }

    /// Record one take of `class` by the owning hart: it waited `waited` clock units, and `contended` says whether it found the lock held.
    pub fn record(&self, class: Class, contended: bool, waited: u64) {
        let Some(c) = self.cells.get(index(class)) else {
            return;
        };
        let bump = |cell: &AtomicU64, by: u64| {
            cell.store(
                cell.load(Ordering::Relaxed).wrapping_add(by),
                Ordering::Relaxed,
            )
        };
        let [takes, cont, wait] = c;
        bump(takes, 1);
        if contended {
            bump(cont, 1);
            bump(wait, waited);
        }
    }

    /// The counters of `class` (all zero for a number that is no class).
    pub fn get(&self, class: Class) -> Counts {
        match self.cells.get(index(class)) {
            Some([takes, cont, wait]) => Counts {
                takes: takes.load(Ordering::Relaxed),
                contended: cont.load(Ordering::Relaxed),
                waited: wait.load(Ordering::Relaxed),
            },
            None => Counts::default(),
        }
    }
}

/// The longest time a hart waited for a lock of each class (SCHED-SMP-SPEC 3.12, B2), in the machine's clock units. One hart's: only that
/// hart writes it (with interrupts off, as [`HartStats`]), others read it; a reader takes the largest over the harts. The kernel keeps
/// these under `latency-trace` only.
pub struct Longest {
    cells: [AtomicU64; CLASSES],
}

impl Default for Longest {
    fn default() -> Self {
        Self::new()
    }
}

impl Longest {
    pub const fn new() -> Longest {
        Longest {
            cells: [const { AtomicU64::new(0) }; CLASSES],
        }
    }

    /// The owning hart waited `waited` clock units for a lock of `class`.
    pub fn record(&self, class: Class, waited: u64) {
        if let Some(c) = self.cells.get(index(class)) {
            if waited > c.load(Ordering::Relaxed) {
                c.store(waited, Ordering::Relaxed);
            }
        }
    }

    /// The longest wait recorded for `class` (0: none).
    pub fn get(&self, class: Class) -> u64 {
        self.cells
            .get(index(class))
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }

    /// Start again from nothing. (A write to a hart's record by another: it may lose against a wait that hart records at that instant.)
    pub fn reset(&self) {
        for c in &self.cells {
            c.store(0, Ordering::Relaxed);
        }
    }
}

/// The class numbered `n` (1 to `CLASSES`), if there is one.
pub fn class_of(n: u64) -> Option<Class> {
    let i = usize::try_from(n).ok()?.checked_sub(1)?;
    Class::ALL.get(i).copied()
}
