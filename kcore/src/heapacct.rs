//! Who pays for the kernel heap's frames (T255, OD216, OD223, OD225; T271 PR B): the heap's side of the job ledger's `Own::Heap`, kept by
//! the heap under its own lock. Every frame the heap takes (a slab's, or a run's for a request above the slabs' largest class) is paid for
//! one of two ways before it is taken:
//!
//! * **headroom**: a unit of `Own::Heap` charged against the machine's commit ahead of use (at a safe point, or by the allocation itself
//!   when it may take `JOBS`), so the frame is commit with a free frame behind it (J6 L4);
//! * **the class-N reserve** (OD223): an allocation that must not fail (class N) with no headroom left and no room in the commit takes its
//!   frames from the reserve the leaf allocator keeps below its floor, outside the commit, and they are counted here as **drawn** until a
//!   free gives them back or a safe point charges them to the commit after all (`repay`).
//!
//! A class-R allocation (one a call can be refused) with neither is refused: nothing is taken. A frame the heap gives back pays the reserve
//! back first and becomes headroom after (its charge stays: a safe point credits what is above the high mark). So, with the heap's frames
//! counted apart, J6's L7 reads `own(Heap) == heap frames + headroom - drawn`, exact under the heap's lock, and the leaf's floor is the
//! reserve less what is drawn (`floor`), so a class-R take that a commit promised is never refused for a frame class N took.
//!
//! Pure bookkeeping, allocation-free; `kcore/tests/commit_kernel.rs` drives it with the job ledger and the leaf allocator.

use crate::palloc::Class;

/// How a take was paid for (to undo it when the frames are not there after all).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paid {
    /// Units of headroom.
    Headroom,
    /// Frames of the class-N reserve.
    Reserve,
}

/// The heap's account: see the module comment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeapAccount {
    headroom: u64,
    drawn: u64,
    drawn_most: u64,
}

impl HeapAccount {
    /// Nothing charged, nothing drawn.
    pub const fn new() -> HeapAccount {
        HeapAccount {
            headroom: 0,
            drawn: 0,
            drawn_most: 0,
        }
    }

    /// Units of headroom: `Own::Heap` charged and not yet a frame.
    pub fn headroom(&self) -> u64 {
        self.headroom
    }

    /// Frames the heap holds from the class-N reserve, uncharged.
    pub fn drawn(&self) -> u64 {
        self.drawn
    }

    /// The most ever drawn at once (the measurement the reserve's size is checked against).
    pub fn drawn_most(&self) -> u64 {
        self.drawn_most
    }

    /// Units of headroom a take of `n` frames lacks.
    pub fn shortfall(&self, n: u64) -> u64 {
        n.saturating_sub(self.headroom)
    }

    /// Pay for `n` frames about to be taken: from headroom if there are `n` units, else from the reserve for class N; `None` (nothing
    /// changed) for class R without the headroom.
    pub fn pay(&mut self, n: u64, class: Class) -> Option<Paid> {
        if let Some(left) = self.headroom.checked_sub(n) {
            self.headroom = left;
            return Some(Paid::Headroom);
        }
        if class == Class::N {
            self.drawn = self.drawn.saturating_add(n);
            self.drawn_most = self.drawn_most.max(self.drawn);
            return Some(Paid::Reserve);
        }
        None
    }

    /// Undo a `pay` of `n` whose frames were not there.
    pub fn unpay(&mut self, n: u64, paid: Paid) {
        match paid {
            Paid::Headroom => self.headroom = self.headroom.saturating_add(n),
            Paid::Reserve => self.drawn = self.drawn.saturating_sub(n),
        }
    }

    /// `n` of the heap's frames went back to the leaf: the reserve is paid back first, the rest becomes headroom (still charged).
    pub fn give_back(&mut self, n: u64) {
        let repaid = n.min(self.drawn);
        self.drawn = self.drawn.saturating_sub(repaid);
        self.headroom = self.headroom.saturating_add(n.saturating_sub(repaid));
    }

    /// `n` units were charged to `Own::Heap` (a top-up).
    pub fn top_up(&mut self, n: u64) {
        self.headroom = self.headroom.saturating_add(n);
    }

    /// Take the units above `target` away, to be credited back to the commit; how many.
    pub fn surplus(&mut self, target: u64) -> u64 {
        let over = self.headroom.saturating_sub(target);
        self.headroom = self.headroom.saturating_sub(over);
        over
    }

    /// `n` drawn frames were charged to `Own::Heap` after all (a safe point found room in the commit): they are no longer the reserve's.
    pub fn repay(&mut self, n: u64) {
        self.drawn = self.drawn.saturating_sub(n);
    }

    /// The leaf's floor for a class-N reserve of `reserve` frames: what is not drawn.
    pub fn floor(&self, reserve: u64) -> u64 {
        reserve.saturating_sub(self.drawn)
    }

    /// What `Own::Heap` must be with the heap holding `frames` (J6 L7).
    pub fn charge_for(&self, frames: u64) -> u64 {
        frames
            .saturating_add(self.headroom)
            .saturating_sub(self.drawn)
    }
}
