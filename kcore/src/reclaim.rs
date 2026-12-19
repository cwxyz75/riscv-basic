//! Reclaim of clean pages of pagers' VMOs (T321, KERNEL-V1-SPEC 4.4 as amended 2026-12-01; OD251): the counters the kernel's `debug_stat` rows read. The
//! logic is in `aspace` (the sweep's place in the page index: `Vmos::reclaim_scan`, the accessed flag: `AddressSpace::age_vmo_pages`, the fault an aged
//! page takes: `AddressSpace::fault_aged`) and in `ksys::reclaim` (the passes: aging, the kernel-made decommit).
//!
//! The counters are plain atomics (a statistic: no lock is taken to count, and a count is never read to decide anything).

use core::sync::atomic::{AtomicU64, Ordering};

/// Some family may hold a clean page of a pager's VMO (the kernel's list of such families is not empty): the idle loop's cheap test before it looks.
pub static RECLAIM_PENDING: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

static DROPPED: AtomicU64 = AtomicU64::new(0);
static REFAULTS: AtomicU64 = AtomicU64::new(0);
static AGINGS: AtomicU64 = AtomicU64::new(0);
static PASSES: AtomicU64 = AtomicU64::new(0);
static KEPT: AtomicU64 = AtomicU64::new(0);

/// The most pages one reclaim pass drops before it answers (a refused commit asks for what it needs; the pass never frees more than a megabyte-scale
/// batch at a time, with a switch point between batches): a bound, so that the pass is bounded work for the thread that asked (OD251).
pub const PASS_MAX_PAGES: u64 = 4096;

/// The most steps of the sweep one pass takes (a step looks at one leaf of a page index: 64 pages): a pass over a family of clean, recently used pages ages
/// them and a second round takes them, so this bounds three rounds of a cache of up to about 340 MiB (a mapped page is aged twice before it goes), never more; a bigger one is taken over several refusals.
pub const PASS_MAX_STEPS: u64 = 4096;

/// The pages an idle batch drops at most (OD218's shape: eight at a time, one shootdown).
pub const IDLE_BATCH: u64 = 8;

/// The steps of the sweep an idle hart takes at most before it looks at the rest of its work again (a step is one leaf of a page index).
pub const IDLE_STEPS: u64 = 16;

/// The idle loop's backoff (T321 review 8): an idle batch that dropped nothing (the pages were aged, or are in use) makes the idle harts leave reclaim alone
/// for a while, and the wait doubles with each such batch, from `IDLE_BACKOFF_MIN_NS` to `IDLE_BACKOFF_MAX_NS`; a batch that drops something clears it. Without it a
/// cache that is in use at a steady LOW level would have every wake of every idle hart clear accessed flags (a ranged shootdown for each space that
/// changed) and take the refaults that follow, which is work for no pages. A refused commit's pass is not delayed by it.
pub const IDLE_BACKOFF_MIN_NS: u64 = 20_000_000;
/// The longest an idle hart waits between two batches that dropped nothing.
pub const IDLE_BACKOFF_MAX_NS: u64 = 1_000_000_000;

/// The backoff's state: the time before which no idle batch runs, and the wait the next fruitless batch sets. Plain atomics, as the counters are (a hart
/// that reads a stale value runs a batch a little early or late: a hint, never a decision of correctness).
pub struct IdleBackoff {
    until: AtomicU64,
    wait: AtomicU64,
}

impl IdleBackoff {
    pub const fn new() -> IdleBackoff {
        IdleBackoff {
            until: AtomicU64::new(0),
            wait: AtomicU64::new(0),
        }
    }

    /// The time an idle hart that found work and a backoff not over (`due` false at `now`) must be woken at, so that the batch runs when the backoff ends: `None` when a
    /// batch may run now. Without it the hart halts with nothing armed (an idle hart arms no timer), and the work waits for whatever wakes it next, which on a machine
    /// with nothing else going on is nothing: the swap rigs' fills stopped 1,500 pages short under host load (T382).
    pub fn wake_at(&self, now: u64) -> Option<u64> {
        let until = self.until.load(Ordering::Relaxed);
        (until > now).then_some(until)
    }

    /// May an idle batch run at time `now` (nanoseconds)?
    pub fn due(&self, now: u64) -> bool {
        now >= self.until.load(Ordering::Relaxed)
    }

    /// An idle batch ended at `now` having dropped `dropped` pages: a batch that took something clears the backoff, one that took nothing doubles it.
    pub fn done(&self, now: u64, dropped: u64) {
        if dropped > 0 {
            self.wait.store(0, Ordering::Relaxed);
            self.until.store(0, Ordering::Relaxed);
            return;
        }
        let w = self
            .wait
            .load(Ordering::Relaxed)
            .saturating_mul(2)
            .clamp(IDLE_BACKOFF_MIN_NS, IDLE_BACKOFF_MAX_NS);
        self.wait.store(w, Ordering::Relaxed);
        self.until.store(now.saturating_add(w), Ordering::Relaxed);
    }
}

impl Default for IdleBackoff {
    fn default() -> Self {
        Self::new()
    }
}

/// The idle loops' backoff (all harts share it).
pub static IDLE: IdleBackoff = IdleBackoff::new();

/// A clean page was dropped (the kernel's own decommit of a page of a pager's VMO).
pub fn note_dropped(n: u64) {
    DROPPED.fetch_add(n, Ordering::Relaxed);
}

/// A page the aging pass had taken the accessed flag from was used again: the fault that set it (a soft refault).
pub fn note_refault() {
    REFAULTS.fetch_add(1, Ordering::Relaxed);
}

/// A step of the sweep aged `n` clean pages (took the accessed flag from their mappings and cleared their recent bit).
pub fn note_aged(n: u64) {
    AGINGS.fetch_add(n, Ordering::Relaxed);
}

/// A reclaim pass ran (a refused commit's, or an idle batch).
pub fn note_pass() {
    PASSES.fetch_add(1, Ordering::Relaxed);
}

/// Pages a victim test found used after all (the accessed flag was set: Svadu hardware, or a mapping made since): kept.
pub fn note_kept(n: u64) {
    KEPT.fetch_add(n, Ordering::Relaxed);
}

/// Pages dropped since boot.
pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Faults on aged pages since boot.
pub fn refaults() -> u64 {
    REFAULTS.load(Ordering::Relaxed)
}

/// Pages aged since boot.
pub fn aged() -> u64 {
    AGINGS.load(Ordering::Relaxed)
}

/// Reclaim passes since boot.
pub fn passes() -> u64 {
    PASSES.load(Ordering::Relaxed)
}

/// Victims kept because their mappings showed a use.
pub fn kept() -> u64 {
    KEPT.load(Ordering::Relaxed)
}
