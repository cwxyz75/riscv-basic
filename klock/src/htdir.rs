//! The directory of cells of a handle table (OSP3, OD276, OD319): the memory `kcore::hview` reads handles from with no lock.
//!
//! **Layout.** Slot `s` has a cell at a fixed address for as long as the directory lives: no block moves once it is published, so a reader's `&Cell` stays
//! good for its whole section whatever the writer does next. Blocks are made as the table grows (`extend`, under the table's `HT` lock) and published with a
//! `Release` store of the block's address into its parent; a reader finds them with an `Acquire` load.
//! * Slots 0 to 2047: eight chunks of cells, 16, 16, 32, 64, 128, 256, 512 and 1024 of them (a table of three handles holds 384 bytes of cells).
//! * Slots from 2048: leaves of 1024 cells (24 KiB, below the stated order of K6), found through middle blocks of 128 leaf addresses (1 KiB), found through
//!   the top array of 128 middle addresses held in the directory itself: 2048 + 128 * 128 * 1024 slots, the whole of the encoding's 2^24 - 1.
//!
//! **Freeing.** Blocks leave the directory in two ways, both through the epoch ([`crate::kdomain::retire_block`]: freed only when no section that began
//! before the removal is open; at once with no domain, on the host): [`Dir::reset`] (the table's process is over and its cell goes back to the pool) and the
//! directory's drop. The directory itself is shared by `Arc` between the table, which writes it, and the process's lock-free handle (`HtCell`).

use crate::kdomain::{retire_block, BlockKind, RawBlock};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering as StdOrdering};
use kcore::hview::{Cell, CellDir};
use kcore::sync::{AtomicUsize, Ordering};

const FIRST: usize = 16;
const SMALL_CHUNKS: usize = 8;
const SMALL_SLOTS: usize = 2048;
const LEAF: usize = 1024;
const MID: usize = 128;
const TOP: usize = 128;

/// Chunk `k` of the small region: how many cells it has.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: k is below SMALL_CHUNKS (8): the shift is at most 10
const fn small_len(k: usize) -> usize {
    if k == 0 {
        FIRST
    } else {
        1 << (k + 3)
    }
}

/// The chunk and the offset in it of slot `s` below `SMALL_SLOTS`.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: s < 2048: its leading bit is bit 4 to 10, so `k` is 1 to 7 and the base is 16 to 1024, at most `s`
fn small_loc(s: usize) -> (usize, usize) {
    if s < FIRST {
        (0, s)
    } else {
        let k = (usize::BITS - 1 - s.leading_zeros()) as usize - 3;
        (k, s - (1 << (k + 3)))
    }
}

/// The directory (see the module comment).
pub struct Dir {
    small: [AtomicUsize; SMALL_CHUNKS],
    top: [AtomicUsize; TOP],
    /// The blocks made so far, as chunks in order: the 8 small ones, then the leaves (the writer's count).
    made: AtomicUsize,
    /// How many slots the blocks made so far cover (`Dir::slots_of(made)`): an `extend` that asks for no more is one load (every insert asks).
    covered: AtomicUsize,
    /// Bytes of the blocks held (read by the charge of the table's growth).
    bytes: AtomicU64,
}

impl Default for Dir {
    fn default() -> Self {
        Dir::new()
    }
}

impl Dir {
    /// An empty directory: allocates nothing.
    pub fn new() -> Dir {
        Dir {
            small: core::array::from_fn(|_| AtomicUsize::new(0)),
            top: core::array::from_fn(|_| AtomicUsize::new(0)),
            made: AtomicUsize::new(0),
            covered: AtomicUsize::new(0),
            bytes: AtomicU64::new(0),
        }
    }

    /// A zeroed block of `n` cells, leaked; its address.
    fn new_cells(n: usize) -> Result<usize, abi::status::Status> {
        let mut v: Vec<Cell> = Vec::new();
        v.try_reserve_exact(n)
            .map_err(|_| abi::status::Status::NoMemory)?;
        for _ in 0..n {
            v.push(Cell::new());
        }
        let b = v.into_boxed_slice();
        Ok(alloc::boxed::Box::into_raw(b) as *mut Cell as usize)
    }

    /// A block of `n` zero words, leaked; its address.
    fn new_words(n: usize) -> Result<usize, abi::status::Status> {
        let mut v: Vec<AtomicUsize> = Vec::new();
        v.try_reserve_exact(n)
            .map_err(|_| abi::status::Status::NoMemory)?;
        for _ in 0..n {
            v.push(AtomicUsize::new(0));
        }
        let b = v.into_boxed_slice();
        Ok(alloc::boxed::Box::into_raw(b) as *mut AtomicUsize as usize)
    }

    fn add_bytes(&self, n: usize) {
        self.bytes.fetch_add(n as u64, StdOrdering::Relaxed);
    }

    /// The chunks a table of `slots` slots needs, as a count in the order they are made.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: slots is at most 2^24; the quotients are small
    fn chunks_for(slots: usize) -> usize {
        if slots == 0 {
            0
        } else if slots <= SMALL_SLOTS {
            small_loc(slots - 1).0 + 1
        } else {
            SMALL_CHUNKS + (slots - SMALL_SLOTS).div_ceil(LEAF)
        }
    }

    /// How many slots the first `chunks` chunks cover (the inverse of `chunks_for`).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: chunks is at most SMALL_CHUNKS + TOP * MID: the products are small
    fn slots_of(chunks: usize) -> usize {
        if chunks == 0 {
            0
        } else if chunks <= SMALL_CHUNKS {
            // (chunk k ends at slot 16 << k: 16, 32, 64, ..., 2048)
            FIRST << (chunks - 1)
        } else {
            SMALL_SLOTS + (chunks - SMALL_CHUNKS) * LEAF
        }
    }

    /// Make chunk number `n` (in the order of `made`).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: n < SMALL_CHUNKS for the small chunks; for a leaf, c = n - 8 is below TOP * MID (the cap of the encoding), so `mid` is below TOP and `within` below MID
    fn make_chunk(&self, n: usize) -> Result<(), abi::status::Status> {
        if n < SMALL_CHUNKS {
            let len = small_len(n);
            let p = Self::new_cells(len)?;
            self.add_bytes(len * core::mem::size_of::<Cell>());
            self.small[n].store(p, Ordering::Release);
            return Ok(());
        }
        let c = n - SMALL_CHUNKS;
        let (mid, within) = (c / MID, c % MID);
        if mid >= TOP {
            return Err(abi::status::Status::Quota);
        }
        let mut m = self.top[mid].load(Ordering::Relaxed);
        if m == 0 {
            m = Self::new_words(MID)?;
            self.add_bytes(MID * core::mem::size_of::<usize>());
            self.top[mid].store(m, Ordering::Release);
        }
        let p = Self::new_cells(LEAF)?;
        self.add_bytes(LEAF * core::mem::size_of::<Cell>());
        // SAFETY: `m` is the address of a leaked block of MID words made above or by an earlier call, which lives as long as the directory; `within` < MID.
        let word = unsafe { &*(m as *const AtomicUsize).add(within) };
        word.store(p, Ordering::Release);
        Ok(())
    }

    /// Take every block out and retire it (the directory is empty again, as new). The caller has no reader that is not pinned and that could find the
    /// directory through a path it kept: the process behind it is over.
    ///
    /// # Safety
    /// No reference to a cell of this directory is held outside an epoch read section, and the table that writes the cells is gone (a reset on a live table
    /// would make its later publishes find no cell).
    pub unsafe fn reset(&self) {
        self.made.store(0, Ordering::Relaxed);
        self.covered.store(0, Ordering::Relaxed);
        for (k, w) in self.small.iter().enumerate() {
            let p = w.swap(0, Ordering::AcqRel);
            if p != 0 {
                // (its length is known from its place: the chunks are made in order, `small_len`)
                retire_block(RawBlock::new(p, small_len(k), BlockKind::Cells));
            }
        }
        for w in &self.top {
            let m = w.swap(0, Ordering::AcqRel);
            if m == 0 {
                continue;
            }
            for i in 0..MID {
                // SAFETY: `m` is a leaked block of MID words (see `make_chunk`), taken out of the top array just above and not yet retired: this is the only
                // reference to it that is used, and `i` < MID.
                let leaf = unsafe { &*(m as *const AtomicUsize).add(i) }.load(Ordering::Acquire);
                if leaf != 0 {
                    retire_block(RawBlock::new(leaf, LEAF, BlockKind::Cells));
                }
            }
            retire_block(RawBlock::new(m, MID, BlockKind::Words));
        }
        self.bytes.store(0, StdOrdering::Relaxed);
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        // SAFETY: the last reference to the directory is gone, so no table writes it and no reader can reach it.
        unsafe { self.reset() };
    }
}

impl CellDir for Dir {
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the indexes are bounded by the layout (see `make_chunk`), and a block's address is checked non-zero before it is used
    fn cell(&self, slot: usize) -> Option<&Cell> {
        if slot < SMALL_SLOTS {
            let (k, off) = small_loc(slot);
            let p = self.small[k].load(Ordering::Acquire);
            if p == 0 {
                return None;
            }
            // SAFETY: `p` is a published block of `small_len(k)` cells that is not freed while the directory lives and its readers are in sections
            // (`reset` and the drop retire it through the epoch); `off` < `small_len(k)` by `small_loc`.
            return Some(unsafe { &*(p as *const Cell).add(off) });
        }
        let j = slot - SMALL_SLOTS;
        let c = j / LEAF;
        let (mid, within) = (c / MID, c % MID);
        if mid >= TOP {
            return None;
        }
        let m = self.top[mid].load(Ordering::Acquire);
        if m == 0 {
            return None;
        }
        // SAFETY: `m` is a published block of MID words (see above); `within` < MID.
        let leaf = unsafe { &*(m as *const AtomicUsize).add(within) }.load(Ordering::Acquire);
        if leaf == 0 {
            return None;
        }
        // SAFETY: `leaf` is a published block of LEAF cells (see above); `j % LEAF` < LEAF.
        Some(unsafe { &*(leaf as *const Cell).add(j % LEAF) })
    }

    fn extend(&self, slots: usize) -> Result<(), abi::status::Status> {
        if slots <= self.covered.load(Ordering::Relaxed) {
            return Ok(());
        }
        let want = Self::chunks_for(slots);
        let mut n = self.made.load(Ordering::Relaxed);
        while n < want {
            self.make_chunk(n)?;
            n = n.saturating_add(1);
            self.made.store(n, Ordering::Relaxed);
            self.covered.store(Self::slots_of(n), Ordering::Relaxed);
        }
        Ok(())
    }

    fn bytes(&self) -> u64 {
        self.bytes.load(StdOrdering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `slots_of` is the inverse of `chunks_for` at every chunk boundary, and covers what `chunks_for` asked for in between (the quick look of
    /// `extend` must never skip a block a table needs).
    #[test]
    fn covered_slots_match_the_chunks() {
        for c in 0..(SMALL_CHUNKS + 40) {
            assert_eq!(Dir::chunks_for(Dir::slots_of(c)), c, "chunks {c}");
        }
        for slots in 0..(SMALL_SLOTS + 5 * LEAF) {
            assert!(
                Dir::slots_of(Dir::chunks_for(slots)) >= slots,
                "slots {slots}"
            );
        }
    }
}
