//! The interrupt object that owns each wired source (S6a-2; OSP5 item 4, OD316): a word per source, sized once at boot to the controller's source count
//! and never grown, read by the external-interrupt path with **no lock** and written by `interrupt_create` and by the cleanup of the object that owned it.
//!
//! A word holds the owner's slot index plus one (0: no owner). It is a hint to the slot, not the authority: the authority is the interrupt object's own
//! state (`ipc::IrqObj`, its source number, under its `OBJ`), which the fire checks in the same take that counts the claim. A word naming a slot whose
//! object has gone, or that now holds another object, is harmless: the fire finds no interrupt object of that source there and does nothing, and a
//! slot that holds a newer interrupt object of the same source holds that source's only live owner (a create is refused while a live object owns its
//! source). So one atomic word suffices where the full `ObjId` (96 bits) would not fit one.

use crate::object::{ObjId, Object, SlotCells};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicU32, Ordering};

/// The owner of each source, by source number.
pub struct IrqOwners {
    words: Box<[AtomicU32]>,
}

impl IrqOwners {
    /// Room for sources `0 .. n` (the controller's source count plus one; 0 without a controller), none owned. Boot only (it allocates).
    pub fn new(n: usize) -> IrqOwners {
        IrqOwners {
            words: (0..n).map(|_| AtomicU32::new(0)).collect(),
        }
    }

    /// How many sources there is room for.
    pub fn len(&self) -> usize {
        self.words.len()
    }

    /// Is there room for no source at all?
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Has source `irq` a word (an allowed source always has: the table is sized by the highest one)?
    pub fn has(&self, irq: u32) -> bool {
        (irq as usize) < self.words.len()
    }

    /// The live object in the slot the word of `irq` names, as `cells` publish it now (`None`: no owner, or the slot holds nothing live). Not yet
    /// checked to be an interrupt object of `irq`: the caller does that under the object's lock.
    pub fn owner<T: Object>(&self, cells: &dyn SlotCells<T>, irq: u32) -> Option<ObjId> {
        let w = self.words.get(irq as usize)?.load(Ordering::Acquire);
        let index = w.checked_sub(1)?;
        let gen = cells.published(index)?;
        Some(ObjId::from_parts(index, gen))
    }

    /// Source `irq` is owned by `obj` from now on (its creating call, after the object was made, before the source is unmasked: the store is
    /// released, so a hart that takes the source's interrupt after it sees the object).
    pub fn set(&self, irq: u32, obj: ObjId) {
        if let Some(w) = self.words.get(irq as usize) {
            w.store(obj.index().saturating_add(1), Ordering::Release);
        }
    }

    /// An interrupt object of source `irq` was destroyed (its cleanup): unless the word names a live object that `owns` says is a newer owner of the
    /// source, the word is cleared (a compare-and-swap from what was read, so a create that stored a newer owner meanwhile is left alone) and true is
    /// returned: the caller masks the source and ends its route. False: a newer object owns it, and nothing changed.
    pub fn release_unless_owned<T: Object>(
        &self,
        cells: &dyn SlotCells<T>,
        irq: u32,
        owns: impl FnOnce(ObjId) -> bool,
    ) -> bool {
        let Some(w) = self.words.get(irq as usize) else {
            return true;
        };
        let seen = w.load(Ordering::Acquire);
        let live = seen
            .checked_sub(1)
            .and_then(|index| Some(ObjId::from_parts(index, cells.published(index)?)));
        if live.is_some_and(owns) {
            return false;
        }
        seen == 0
            || w.compare_exchange(seen, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
}
