//! The pool of vacant address-space cells (OLF1; KT9, T177: an `Arc` cannot be made fallibly, so `process_create` arms one of these and teardown gives it
//! back): a boot-sized array with a lock-free stack of the free slots (`kcore::idxstack`). A free slot holds the pool's `Arc` of its cell, the only one
//! there is, so the taker can arm it (`AsCell::arm` needs the cell unshared); a taken slot is empty until the cell is given back.

use crate::aslock::AsCell;
use alloc::sync::Arc;
use core::cell::UnsafeCell;
use kcore::chunkvec::ChunkVec;
use kcore::idxstack::IndexStack;

pub struct AsPool {
    /// (in blocks of the heap's stated order, as the stack's links: T335 F)
    slots: ChunkVec<UnsafeCell<Option<Arc<AsCell>>>>,
    free: IndexStack,
}

// SAFETY: a slot's contents are reached only by the one holder of its index: the taker that popped it, or the giver that pushes it, and the stack's
// compare-and-swaps (release on a push, acquire on a pop) order the two. `AsCell` is itself `Send` and `Sync`.
unsafe impl Sync for AsPool {}
// SAFETY: as above; the pool owns its cells.
unsafe impl Send for AsPool {}

impl AsPool {
    /// A pool of `n` vacant cells. `None` without memory for the array (a cell's own allocation failure is a failure to start, as at boot).
    pub fn try_new(n: usize) -> Option<AsPool> {
        let free = IndexStack::try_full(n)?;
        let mut slots = ChunkVec::new();
        slots.try_reserve(n).ok()?;
        for i in 0..u32::try_from(n).ok()? {
            let mut cell = AsCell::vacant();
            cell.set_pool_slot(i);
            slots.try_push(UnsafeCell::new(Some(Arc::new(cell)))).ok()?;
        }
        Some(AsPool { slots, free })
    }

    /// How many cells the pool was made with.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// A vacant cell, the caller's alone.
    pub fn take(&self) -> Option<Arc<AsCell>> {
        let i = self.free.pop()?;
        let slot = self.slots.get(i as usize)?;
        // SAFETY: the pop gave this caller the index: no one else reaches the slot until it is pushed again.
        unsafe { (*slot.get()).take() }
    }

    /// Give back a cell `take` gave (its space taken out: `AsCell::vacate`). A cell that is not this pool's, or whose slot is full, is dropped.
    pub fn give(&self, cell: Arc<AsCell>) {
        let i = cell.pool_slot();
        let Some(slot) = self.slots.get(i as usize) else {
            return;
        };
        // SAFETY: the caller holds the cell the slot's taker took, so the slot is empty and its index is not on the stack: this caller alone
        // reaches it until the push.
        let contents = unsafe { &mut *slot.get() };
        if contents.is_some() {
            return;
        }
        *contents = Some(cell);
        self.free.push(i);
    }
}
