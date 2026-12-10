//! The published copy of a handle table, and the one way to look a handle up (OSP3, OD276, OD319; SCHED-SMP-SPEC 3.3 as amended 2026-12-04 (b)).
//!
//! A handle table is **written** under its process's `HT` lock (`kcore::handle::HandleTable`, `&mut self`) and **read** by anyone, with no lock, inside an
//! epoch read section. What a reader sees is not the table: it is a [`Cell`] per slot, which the writer keeps equal to the slot it changes, in a directory
//! of cells ([`CellDir`]) whose memory never moves while the table lives (the kernel's is `klock::htdir`, which holds the raw pointers this crate may not;
//! its blocks are given back through the epoch, never while a section that began before the removal is open).
//!
//! **The protocol of a cell** (a sequence lock on one word):
//! * `ver` is `generation << 1 | occupied`, and only grows: free at `g` (`g << 1`), occupied at `g` (`g << 1 | 1`), free at `g + 1`, ... A slot's value
//!   never comes back, so a reader that saw one `ver` and sees the same one again saw nothing in between.
//! * The writer **sets** a free cell by writing the entry's words and then storing `ver` occupied with `Release`, after a `Release` fence that orders the
//!   removal that freed the cell before the new words (a reader that sees a new word then also sees the removal, `fault-hview-no-fence` leaves it out).
//!   It **clears** an occupied cell by storing `ver` free at the next generation: the old words stay, unread.
//! * A reader loads `ver` (`Acquire`); a free cell, or one at another generation than the handle's, is BAD_HANDLE (a stale or forged value); it loads the
//!   words, fences (`Acquire`) and loads `ver` again; **a changed `ver` is BAD_HANDLE too**: the handle was closed while it was read, which is a legal
//!   order of the two calls (`fault-hview-no-recheck` leaves the second load out: a torn entry, an object of one handle with the rights of another).
//!
//! A reader never sees more rights than the handle had: the words it returns are those of one occupancy of the cell, the one the generation names
//! (INVARIANTS H2, H3).

use crate::handle::{Entry, GENERATIONS, SLOT_BITS, SLOT_MASK};
use crate::object::ObjId;
use crate::sync::{fence, AtomicU64, Ordering};
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;

/// How a handle is looked up: the table itself (a writer, which holds its lock or owns it), or the lock-free view of a table that lives under one.
/// Everything that only reads a table takes this, not the table (`kcore::ipc::resolve` and the `*_of` family).
pub trait Lookup {
    /// The entry a live handle names, or BAD_HANDLE (a value that names no slot, a freed one, or one of an earlier generation).
    fn get(&self, h: Handle) -> Result<Entry, Status>;

    /// The table's identity (L21c: a binding of a port names the table and the handle it was made through).
    fn id(&self) -> u64;

    /// Check that `h` is live and transferable without removing it (ACCESS_DENIED without TRANSFER).
    fn check_transferable(&self, h: Handle) -> Result<Entry, Status> {
        let entry = self.get(h)?;
        if entry.rights.contains(Rights::TRANSFER) {
            Ok(entry)
        } else {
            Err(Status::AccessDenied)
        }
    }
}

impl<T: Lookup> Lookup for crate::fbox::FBox<T> {
    fn get(&self, h: Handle) -> Result<Entry, Status> {
        (**self).get(h)
    }

    fn id(&self) -> u64 {
        (**self).id()
    }
}

impl<T: Lookup> Lookup for alloc::sync::Arc<T> {
    fn get(&self, h: Handle) -> Result<Entry, Status> {
        (**self).get(h)
    }

    fn id(&self) -> u64 {
        (**self).id()
    }
}

/// One slot as a reader sees it (see the module comment for the protocol).
pub struct Cell {
    /// `generation << 1 | occupied`.
    ver: AtomicU64,
    /// The entry's object index (high half) and rights (low half).
    who: AtomicU64,
    /// The entry's object generation.
    ogen: AtomicU64,
}

impl Default for Cell {
    fn default() -> Self {
        Cell::new()
    }
}

impl Cell {
    /// A cell that is free at generation 0 (what a slot that has not been made reads as: no handle names it).
    pub fn new() -> Cell {
        Cell {
            ver: AtomicU64::new(0),
            who: AtomicU64::new(0),
            ogen: AtomicU64::new(0),
        }
    }

    /// The cell holds `entry` at generation `gen`. The writer's: the cell is free (it was cleared, or never set), and only one writer exists (the table's `HT`).
    pub fn set(&self, gen: u64, entry: Entry) {
        debug_assert!(gen < GENERATIONS, "a retired slot is never set again");
        // (the removal that freed the cell, or the cell's start, is before this fence: a reader that loads a word stored below then loads a `ver` that
        // is no older than the removal: the negative control leaves the fence out)
        if !cfg!(feature = "fault-hview-no-fence") {
            fence(Ordering::Release);
        }
        let occupied = (gen << 1) | 1;
        if cfg!(feature = "fault-hview-publish-first") {
            // (the negative control: the cell is occupied before its words are written, so a reader takes the old occupant's entry for the new generation's)
            self.ver.store(occupied, Ordering::Release);
        }
        self.who.store(
            (u64::from(entry.obj.index()) << 32) | u64::from(entry.rights.0),
            Ordering::Relaxed,
        );
        self.ogen.store(entry.obj.gen(), Ordering::Relaxed);
        self.ver.store(occupied, Ordering::Release);
    }

    /// The cell is free, and the next handle to name it has generation `next_gen` (`GENERATIONS`: it is retired). The writer's.
    pub fn clear(&self, next_gen: u64) {
        self.ver.store(next_gen << 1, Ordering::Release);
    }

    /// The entry of the handle whose generation is `gen`: lock-free, from inside an epoch read section (the cell's memory is the caller's to keep from
    /// being freed). BAD_HANDLE for a free cell, another generation, or a cell that changed while it was read.
    pub fn read(&self, gen: u64) -> Result<Entry, Status> {
        let v1 = self.ver.load(Ordering::Acquire);
        if v1 != (gen << 1) | 1 {
            return Err(Status::BadHandle);
        }
        let who = self.who.load(Ordering::Relaxed);
        let ogen = self.ogen.load(Ordering::Relaxed);
        if !cfg!(feature = "fault-hview-no-recheck") {
            fence(Ordering::Acquire);
            if self.ver.load(Ordering::Relaxed) != v1 {
                return Err(Status::BadHandle);
            }
        }
        Ok(Entry {
            obj: ObjId::from_parts((who >> 32) as u32, ogen),
            rights: Rights(who as u32),
        })
    }
}

/// The directory of a table's cells: memory that does not move while the table lives, so that a reader's `&Cell` stays good for the length of its
/// section. The kernel's is `klock::htdir::Dir`; the host tests of this crate use a fixed vector of cells.
pub trait CellDir: Send + Sync {
    /// The cell of `slot`, if the directory covers it.
    fn cell(&self, slot: usize) -> Option<&Cell>;

    /// Make the directory cover at least `slots` slots (the writer's, under the table's lock); `NO_MEMORY` when a block cannot be had. Cells already
    /// there are never moved or changed.
    fn extend(&self, slots: usize) -> Result<(), Status>;

    /// The memory the directory holds, in bytes (charged to the table's job with its slots, MM5).
    fn bytes(&self) -> u64;
}

/// The lock-free view of a table: a handle's value decoded, and the cell it names read ([`Cell::read`]).
pub fn lookup_in(dir: &dyn CellDir, h: Handle) -> Result<Entry, Status> {
    let value = h.0;
    let slot = (value & SLOT_MASK)
        .checked_sub(1)
        .ok_or(Status::BadHandle)?;
    let gen = value >> SLOT_BITS;
    let cell = dir.cell(slot as usize).ok_or(Status::BadHandle)?;
    cell.read(gen)
}

/// A directory of a fixed number of cells (the host tests'; the kernel's grows).
pub struct FixedDir {
    cells: alloc::boxed::Box<[Cell]>,
}

impl FixedDir {
    pub fn new(slots: usize) -> FixedDir {
        FixedDir {
            cells: (0..slots).map(|_| Cell::new()).collect(),
        }
    }
}

impl CellDir for FixedDir {
    fn cell(&self, slot: usize) -> Option<&Cell> {
        self.cells.get(slot)
    }

    fn extend(&self, slots: usize) -> Result<(), Status> {
        if slots <= self.cells.len() {
            Ok(())
        } else {
            Err(Status::NoMemory)
        }
    }

    fn bytes(&self) -> u64 {
        self.cells
            .len()
            .saturating_mul(core::mem::size_of::<Cell>()) as u64
    }
}
