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
