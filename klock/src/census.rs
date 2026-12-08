//! The lock census (LA1, OD326): every lock take counted by class and by path (what the hart was doing: a system call, an interrupt, a kernel thread),
//! and in a second column when the take was made by a per-hart cache's refill or drain (SCHED-SMP-SPEC amendment of 2026-12-06 (e), exception 1).
//!
//! One [`Census`] belongs to one hart and only that hart writes it (a lock is taken with interrupts off, so no handler on the hart interleaves a write);
//! other harts read it to print. Like [`crate::stats::HartStats`], every word is a plain load and a plain store, never a read-modify-write.
//!
//! The table is one block of words: per path a row of `1 + 2 * CLASSES` words, the path's **entries** (each trap or call that set the path's tag) and, per
//! class, the takes outside a refill and the takes in one. The indexing is the pure function [`cell`], tested on the host.
use crate::stats::CLASSES;
use crate::Class;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

/// How many path ids there are (`0..=255`: system calls by number, then the traps, then the kernel threads; the kernel gives them their meaning).
pub const PATHS: usize = 256;
/// Words in a path's row: its entries, then `(takes outside a refill, takes in a refill)` per class.
pub const ROW: usize = 1 + 2 * CLASSES;
/// Words in a table.
pub const WORDS: usize = PATHS * ROW;

/// The word of the takes of class number `class` (1 to `CLASSES`) on path `path`, outside a refill (`refilling` false) or inside one; `None` for a path
/// or a class number out of range (the take is dropped, never written elsewhere).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: path < 256 and class <= CLASSES, so the sum is below WORDS
pub fn cell(path: usize, class: usize, refilling: bool) -> Option<usize> {
    if path >= PATHS || class == 0 || class > CLASSES {
        return None;
    }
    Some(path * ROW + 1 + (class - 1) * 2 + usize::from(refilling))
}

/// The word of path `path`'s entries; `None` for a path out of range.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: path < 256
pub fn entries_cell(path: usize) -> Option<usize> {
    (path < PATHS).then_some(path * ROW)
}

/// Paths in one block of the table: the table is [`PATHS`] / this many blocks of about 12 KiB, none above the kernel's stated order for a heap run (OD227 point 7: a
/// long-lived table is not one block of a hundred).
pub const PATHS_PER_BLOCK: usize = 32;
const BLOCK_WORDS: usize = PATHS_PER_BLOCK * ROW;

/// The place a hart keeps its table (`PerHart::census` in the kernel): empty unless the census is on, set once at boot before the other harts start, and the table
/// is never freed. The deref is here, in the one crate that holds the kernel's pure `unsafe`.
pub struct Slot {
    p: AtomicPtr<Census>,
}

impl Slot {
    /// An empty place.
    pub const fn new() -> Slot {
        Slot {
            p: AtomicPtr::new(core::ptr::null_mut()),
        }
    }

    /// Put the table in (once, at boot).
    pub fn set(&self, table: &'static Census) {
        self.p
            .store(table as *const Census as *mut Census, Ordering::Release);
    }

    /// The table, for the hart that owns it (a plain load: the pointer was stored before the hart started) or, with `Acquire` ordering, for any other.
    #[inline(always)]
    pub fn mine(&self) -> Option<&'static Census> {
        // SAFETY: the pointer is null or the `&'static Census` that `set` stored, whose table is never freed.
        unsafe { self.p.load(Ordering::Relaxed).as_ref() }
    }

    /// The table, read from another hart.
    pub fn get(&self) -> Option<&'static Census> {
        // SAFETY: as `mine`.
        unsafe { self.p.load(Ordering::Acquire).as_ref() }
    }
}

impl Default for Slot {
    fn default() -> Self {
        Self::new()
    }
}

/// One hart's table.
pub struct Census {
    blocks: Box<[Box<[AtomicU64]>]>,
}

impl Default for Census {
    fn default() -> Self {
        Self::new()
    }
}

impl Census {
    /// A table of zeros (allocates [`WORDS`] words: about 100 KiB, in blocks of [`PATHS_PER_BLOCK`] paths).
    pub fn new() -> Census {
        Census {
            blocks: (0..PATHS / PATHS_PER_BLOCK)
                .map(|_| (0..BLOCK_WORDS).map(|_| AtomicU64::new(0)).collect())
                .collect(),
        }
    }

    /// The word at index `i` of the flat table ([`cell`]'s numbering).
    fn word(&self, i: usize) -> Option<&AtomicU64> {
        self.blocks.get(i / BLOCK_WORDS)?.get(i % BLOCK_WORDS)
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a counter of events cannot reach u64::MAX
    fn bump(&self, i: Option<usize>) {
        if let Some(c) = i.and_then(|i| self.word(i)) {
            c.store(c.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
        }
    }

    /// Count a take of `class` on `path`; in the refill column when `refilling`. Called by the owning hart only.
    pub fn take(&self, path: usize, class: Class, refilling: bool) {
        self.bump(cell(path, class as usize, refilling));
    }

    /// Count a trap or call that set `path`'s tag. Called by the owning hart only.
    pub fn enter(&self, path: usize) {
        self.bump(entries_cell(path));
    }

    /// The takes of class number `class` on `path` (0 for a path or class out of range).
    pub fn takes(&self, path: usize, class: usize, refilling: bool) -> u64 {
        cell(path, class, refilling)
            .and_then(|i| self.word(i))
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }

    /// The entries of `path` (0 for a path out of range).
    pub fn entries(&self, path: usize) -> u64 {
        entries_cell(path)
            .and_then(|i| self.word(i))
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }
}
