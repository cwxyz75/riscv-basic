//! The kernel's side of a clock object (D41, CLK1; KERNEL-V1-SPEC, the amendment of 2026-12-30): what `clock_set` says about how wall time follows from the
//! monotonic clock, kept where the timers armed on the clock can read it **with no lock**.
//!
//! **Where it lives.** A [`ClockCell`] per clock, in chunks that are made as clocks are and never freed (the queue locks' owner holds the pointers:
//! `timer::QueueLocks::clock_chunk`). The clock object names its cell by a [`ClockRef`], and so does every timer armed on the clock: a timer holds **no
//! reference** to the clock object. When the object ends the cell is retired (its generation moves on), a timer that names it reads nothing any more and
//! keeps the last reading it had, so it fires when the clock last said.
//!
//! **What stays.** A job is charged a clock's cell while the clock lives. A chunk is the kernel's table, as a chunk of object slots or of the job table is: made
//! when a clock that was already charged finds no free cell, and kept, so the chunks there are hold the most clocks that were ever alive at once (their heap
//! pages are in the kernel's own charge against the commit). A refused `clock_create` makes none.
//!
//! **Reading.** The cell is the clock page's type (`clockmodel::page::Page`: two copies under a count), so the kernel and a program convert by the same
//! arithmetic, and a reader waits for nobody: it looks again only when the writer published during the look. There is one writer at a time, the holder of
//! the clock object's `OBJ`.

use crate::sync::{fence, AtomicU64, Ordering};
use clockmodel::page::Page;
pub use clockmodel::page::{Params, MAX_PPB};
use falloc::{FVec, NoMemory};

/// The cells of a chunk (one bit each in its free word).
pub const CHUNK: usize = 64;
const SLOT_BITS: u32 = 28;
/// The largest generation a name can hold (the bits left beside the slot). A cell whose names are spent is not used again, so no name is ever given twice.
const GEN_MASK: u64 = u64::MAX >> SLOT_BITS;
/// The most chunks a directory can have: what a [`ClockRef`]'s slot can name.
const MAX_CHUNKS: usize = (1 << SLOT_BITS) / CHUNK;

/// The length of the directory of chunks for a machine whose live-objects backstop is `objects`: a clock is an object, so the directory never refuses one
/// the backstop would allow (no fixed count of clocks: KERNEL-V1-SPEC 2.5, the amendment of 2026-12-15).
pub fn chunks_for(objects: usize) -> usize {
    objects.div_ceil(CHUNK).min(MAX_CHUNKS)
}

/// A clock's cell by name: its slot and the slot's generation (odd: a live cell), so a retired cell's name reads nothing. Never 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockRef(u64);

impl ClockRef {
    /// The name as one word (a queue entry's tag; 0 is no clock).
    pub fn word(self) -> u64 {
        self.0
    }

    fn new(slot: usize, gen: u64) -> ClockRef {
        ClockRef((gen << SLOT_BITS) | slot as u64)
    }

    fn slot(self) -> usize {
        (self.0 & ((1 << SLOT_BITS) - 1)) as usize
    }

    fn gen(self) -> u64 {
        self.0 >> SLOT_BITS
    }
}

/// A reading of a clock: its parameters (`generation` counts the steps) and the count it was published under.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Setting {
    pub params: Params,
    pub version: u64,
}

/// One clock's cell.
pub struct ClockCell {
    /// Odd while a clock object owns the cell.
    gen: AtomicU64,
    page: Page,
}

impl ClockCell {
    fn new() -> ClockCell {
        ClockCell {
            gen: AtomicU64::new(0),
            page: Page::new(),
        }
    }
}

/// A chunk of cells.
pub struct ClockChunk {
    /// A set bit: the cell has no owner.
    free: AtomicU64,
    cells: FVec<ClockCell>,
}

impl ClockChunk {
    /// A chunk of free cells.
    pub fn try_new() -> Result<ClockChunk, NoMemory> {
        let mut cells = FVec::try_with_capacity(CHUNK)?;
        for _ in 0..CHUNK {
            cells.try_push(ClockCell::new())?;
        }
        Ok(ClockChunk {
            free: AtomicU64::new(u64::MAX),
            cells,
        })
    }

    /// Take a free cell of this chunk, chunk `c`: its clock is not set (offset 0, no correction, no step). `None` when all have owners.
    pub fn take(&self, c: usize) -> Option<ClockRef> {
        let mut free = self.free.load(Ordering::Acquire);
        loop {
            if free == 0 {
                return None;
            }
            let i = free.trailing_zeros() as usize;
            match self.free.compare_exchange(
                free,
                free & !(1u64 << i),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let cell = self.cells.get(i)?;
                    // (the cell is this caller's alone until its name is given out)
                    cell.page.write(Params::default());
                    let gen = cell.gen.load(Ordering::Relaxed).wrapping_add(1);
                    cell.gen.store(gen, Ordering::Release);
                    return Some(ClockRef::new(c.wrapping_mul(CHUNK).wrapping_add(i), gen));
                }
                Err(now) => free = now,
            }
        }
    }

    fn cell(&self, at: ClockRef) -> Option<&ClockCell> {
        self.cells.get(at.slot() % CHUNK)
    }

    /// Give `at`'s cell back (its clock object has ended).
    pub fn retire(&self, at: ClockRef) {
        let Some(cell) = self.cell(at) else { return };
        let gen = cell.gen.load(Ordering::Relaxed);
        if gen != at.gen() {
            debug_assert!(false, "a clock's cell retired twice");
            return;
        }
        cell.gen.store(gen.wrapping_add(1), Ordering::Release);
        if gen >= GEN_MASK {
            return;
        }
        self.free
            .fetch_or(1u64 << (at.slot() % CHUNK), Ordering::AcqRel);
    }

    /// The clock `at` as it is; `None` once its cell is retired.
    pub fn read(&self, at: ClockRef) -> Option<Setting> {
        let cell = self.cell(at)?;
        if cell.gen.load(Ordering::Acquire) != at.gen() {
            return None;
        }
        let (params, version) = cell.page.read_versioned();
        fence(Ordering::Acquire);
        (cell.gen.load(Ordering::Relaxed) == at.gen()).then_some(Setting { params, version })
    }

    /// Publish a new setting of `at` (`step`: the time jumped, counted in `generation`); what was published. The caller holds the clock object's `OBJ`.
    pub fn publish(&self, at: ClockRef, offset: i64, ppb: i64, step: bool) -> Option<Setting> {
        let old = self.read(at)?;
        let cell = self.cell(at)?;
        cell.page.write(Params {
            generation: old.params.generation.wrapping_add(u64::from(step)),
            offset,
            ppb,
        });
        self.read(at)
    }

    /// The chunk that holds `at`.
    pub fn index_of(at: ClockRef) -> usize {
        at.slot() / CHUNK
    }
}

#[cfg(all(test, not(any(loom, shuttle))))]
#[allow(clippy::unwrap_used)] // INVARIANT: a test
mod tests {
    use super::*;

    #[test]
    fn a_cell_whose_names_are_spent_is_not_used_again() {
        let chunk = ClockChunk::try_new().unwrap();
        // (cell 0 at its last free generation: its next name is the last there is)
        chunk.cells[0].gen.store(GEN_MASK - 1, Ordering::Relaxed);
        let last = chunk.take(0).unwrap();
        assert!(chunk.read(last).is_some());
        chunk.retire(last);
        assert!(chunk.read(last).is_none());
        assert_ne!(chunk.take(0).unwrap().slot(), last.slot());
    }
}
