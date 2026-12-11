//! The interrupt object that owns each wired source (S6a-2; OSP5 item 4, OD316): a word per source, sized once at boot to the controller's source count
//! and never grown, read by the external-interrupt path with **no lock** and written by `interrupt_create` and by the cleanup of the object that owned it.
//!
//! A word holds the owner's slot index plus one (0: no owner). It is a hint to the slot, not the authority: the authority is the interrupt object's own
//! state (`ipc::IrqObj`, its source number, under its `OBJ`), which the fire checks in the same take that counts the claim. A word naming a slot whose
//! object has gone, or that now holds another object, is harmless: the fire finds no interrupt object of that source there and does nothing, and a
//! slot that holds a newer interrupt object of the same source holds that source's only live owner (a create is refused while a live object owns its
//! source). So one atomic word suffices where the full `ObjId` (96 bits) would not fit one.

use crate::object::{ObjId, Object, SlotCells};
use crate::sync::{AtomicU32, Ordering};
use abi::status::Status;
use alloc::boxed::Box;

/// The word of a source whose creator has claimed it and not yet named its object (ODV3): no owner to fire, and no second creator or burial may take it.
pub const CLAIM: u32 = u32::MAX;
/// The word of a source whose dead owner's cleanup is ending its route (ODV3): a creator waits for it to end, so the burial never ends a new owner's route.
pub const BURY: u32 = u32::MAX - 1;

/// What one look at a source's word made of a creator's claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    /// The claim is the creator's.
    Won,
    /// A live object owns the source, or another creator holds the claim.
    Refused,
    /// A burial of the source's dead owner is ending its route: look again.
    Burying,
}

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
        self.owner_with(&|i| cells.published(i), irq)
    }

    /// [`IrqOwners::owner`] over `published`, the generation of the object a slot holds now (the host models' shape).
    pub fn owner_with(&self, published: &dyn Fn(u32) -> Option<u64>, irq: u32) -> Option<ObjId> {
        let w = self.words.get(irq as usize)?.load(Ordering::Acquire);
        if w >= BURY {
            return None;
        }
        let index = w.checked_sub(1)?;
        Some(ObjId::from_parts(index, published(index)?))
    }

    /// ODV3: a creator claims source `irq` before it takes the source from the controller or makes its object: BAD_STATE if a live object (`owns`
    /// says it is an interrupt object of the source) owns it or another creator holds the claim. One compare-and-swap, so of two creators at most one
    /// wins; a burial of an older dead owner that starts after it sees the claim and leaves the word alone, and a burial that started before it is
    /// waited for (the word says `BURY`: a creator does not take the source while the burial's end of the route may still come).
    pub fn claim<T: Object>(
        &self,
        cells: &dyn SlotCells<T>,
        irq: u32,
        owns: impl FnMut(ObjId) -> bool,
    ) -> Result<(), Status> {
        self.claim_with(&|i| cells.published(i), irq, owns)
    }

    /// [`IrqOwners::claim`] over `published`.
    pub fn claim_with(
        &self,
        published: &dyn Fn(u32) -> Option<u64>,
        irq: u32,
        mut owns: impl FnMut(ObjId) -> bool,
    ) -> Result<(), Status> {
        loop {
            match self.try_claim_with(published, irq, &mut owns) {
                Claim::Won => return Ok(()),
                Claim::Refused => return Err(Status::BadState),
                Claim::Burying => crate::sync::spin_loop(), // (a burial's few steps, no lock of ours held)
            }
        }
    }

    /// One look at the word, and the claim if it is free: the step [`IrqOwners::claim_with`] repeats while a burial is at it (a model that cannot spin
    /// takes the answer itself).
    pub fn try_claim_with(
        &self,
        published: &dyn Fn(u32) -> Option<u64>,
        irq: u32,
        mut owns: impl FnMut(ObjId) -> bool,
    ) -> Claim {
        let Some(w) = self.words.get(irq as usize) else {
            return Claim::Refused;
        };
        loop {
            let seen = w.load(Ordering::Acquire);
            if seen == CLAIM {
                return Claim::Refused;
            }
            if seen == BURY {
                return Claim::Burying;
            }
            let live = seen
                .checked_sub(1)
                .and_then(|index| Some(ObjId::from_parts(index, published(index)?)));
            if live.is_some_and(&mut owns) {
                return Claim::Refused;
            }
            #[cfg(feature = "fault-irqown-no-claim")]
            {
                return Claim::Won; // negative control: no claim is made (the word is looked at and nothing more)
            }
            #[cfg(not(feature = "fault-irqown-no-claim"))]
            if w.compare_exchange(seen, CLAIM, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Claim::Won;
            }
        }
    }

    /// The creator that claimed `irq` made its object `obj`: the claim becomes the owner (released, so a hart that takes the source's interrupt after it
    /// sees the object).
    pub fn set(&self, irq: u32, obj: ObjId) {
        if let Some(w) = self.words.get(irq as usize) {
            #[cfg(feature = "fault-irqown-no-claim")]
            w.store(obj.index().saturating_add(1), Ordering::Release);
            #[cfg(not(feature = "fault-irqown-no-claim"))]
            let _ = w.compare_exchange(
                CLAIM,
                obj.index().saturating_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    /// The creator that claimed `irq` gives it up (its create failed): the claim is cleared.
    pub fn unclaim(&self, irq: u32) {
        if let Some(w) = self.words.get(irq as usize) {
            let _ = w.compare_exchange(CLAIM, 0, Ordering::AcqRel, Ordering::Acquire);
        }
    }

    /// An interrupt object of source `irq` was destroyed (its cleanup): unless the word names a live object that `owns` says is a newer owner of the
    /// source, the word is taken for the burial (`BURY`, a compare-and-swap from what was read, so a creator's claim made meanwhile is left alone) and
    /// true is returned: the caller masks the source and ends its route, then calls [`IrqOwners::buried`]. False: a newer object or a creator owns
    /// it, and nothing changed.
    pub fn release_unless_owned<T: Object>(
        &self,
        cells: &dyn SlotCells<T>,
        irq: u32,
        owns: impl FnOnce(ObjId) -> bool,
    ) -> bool {
        self.release_unless_owned_with(&|i| cells.published(i), irq, owns)
    }

    /// [`IrqOwners::release_unless_owned`] over `published`.
    pub fn release_unless_owned_with(
        &self,
        published: &dyn Fn(u32) -> Option<u64>,
        irq: u32,
        owns: impl FnOnce(ObjId) -> bool,
    ) -> bool {
        let Some(w) = self.words.get(irq as usize) else {
            return true;
        };
        let seen = w.load(Ordering::Acquire);
        if seen >= BURY {
            return false; // (a creator holds the source, or another burial is at it: not this one's to end)
        }
        let live = seen
            .checked_sub(1)
            .and_then(|index| Some(ObjId::from_parts(index, published(index)?)));
        if live.is_some_and(owns) {
            return false;
        }
        if seen == 0 {
            return true;
        }
        #[cfg(feature = "fault-irqown-no-claim")]
        let to = 0; // negative control: the word is cleared at once, and a creator that claims it next takes a route the burial then ends
        #[cfg(not(feature = "fault-irqown-no-claim"))]
        let to = BURY;
        w.compare_exchange(seen, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// The burial that [`IrqOwners::release_unless_owned`] answered true for ended the source's route: the word is free for a creator.
    pub fn buried(&self, irq: u32) {
        if let Some(w) = self.words.get(irq as usize) {
            let _ = w.compare_exchange(BURY, 0, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}
