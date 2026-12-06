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
//! **Promised headroom** (OD228): part of the headroom is the commit of index leaves a VMO's job was charged for when the VMO was made and
//! that no page has needed yet (`Jobs::charge_heap_grant`, granted to the heap with the section that made the promise). Those units are
//! taken only by a **promised build** (`pay_promised`: the allocation that builds such a leaf, under the hold of `JOBS` that builds it),
//! so a touch of committed memory never finds its index refused for a frame another allocation took; every other take sees only the
//! **ordinary** headroom (`ordinary`), which is what the marks and the surplus are about. A promised build that finds no headroom at all
//! draws from the class-N reserve: it must not fail. The promised part is set from the machine's promises at the end of every section
//! (`set_promised`), so what was built or given back is ordinary headroom again.
//!
//! Pure bookkeeping, allocation-free; `kcore/tests/commit_kernel.rs` drives it with the job ledger and the leaf allocator.

use crate::palloc::Class;

/// The slab pool of promised builds (OD229): `slab::Slab::pool(PROMISE_POOL)`. Its slabs' spare objects serve promised builds only, so
/// an ordinary allocation can never take what a promise counted on; an object of it goes back to it whoever frees it (the pool is in the slab's
/// header).
pub const PROMISE_POOL: u32 = 1;

/// Frames of headroom kept for promised builds beyond what the promises add up to (OD229): a promise is a share of a frame per object
/// (`pagemap::PROMISE_LEAF_BYTES`), and the pool's frames come whole, so what the promises still need of new frames can exceed their sum by the
/// rounding: at most a frame a size class for the frames' rounding, and as much again for a promise made while a class's last frame was
/// partly spare and for a frame the pool gave back. Three frames a class covers both with a class to spare.
pub const PROMISE_SLACK: u64 = 3 * crate::slab::CLASSES as u64;

/// Frames of charged ordinary headroom the heap keeps at rest (a safe point tops it up to this and credits what is above it back): the level of
/// the pressure input's commit term (OD308, `Jobs::set_heap_float`). The kernel's `heap::HEADROOM_TARGET` is this.
pub const HEADROOM_TARGET: u64 = 1024;

/// How a take was paid for (to undo it when the frames are not there after all).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paid {
    /// Units of ordinary headroom.
    Headroom,
    /// Units of headroom for a promised build, this many of them from the promised part.
    Promised(u64),
    /// Frames of the class-N reserve.
    Reserve,
}

/// The heap's account: see the module comment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeapAccount {
    headroom: u64,
    /// Of `headroom`, the units only a promised build may take (OD228).
    promised: u64,
    drawn: u64,
    drawn_most: u64,
}

impl HeapAccount {
    /// Nothing charged, nothing drawn.
    pub const fn new() -> HeapAccount {
        HeapAccount {
            headroom: 0,
            promised: 0,
            drawn: 0,
            drawn_most: 0,
        }
    }

    /// Units of headroom: `Own::Heap` charged and not yet a frame (the promised part included).
    pub fn headroom(&self) -> u64 {
        self.headroom
    }

    /// Of the headroom, the units kept for promised builds.
    pub fn promised(&self) -> u64 {
        self.promised
    }

    /// The headroom any take may use: all but the promised part.
    pub fn ordinary(&self) -> u64 {
        self.headroom.saturating_sub(self.promised)
    }

    /// Frames the heap holds from the class-N reserve, uncharged.
    pub fn drawn(&self) -> u64 {
        self.drawn
    }

    /// The most ever drawn at once (the measurement the reserve's size is checked against).
    pub fn drawn_most(&self) -> u64 {
        self.drawn_most
    }

    /// Units of ordinary headroom a take of `n` frames lacks.
    pub fn shortfall(&self, n: u64) -> u64 {
        n.saturating_sub(self.ordinary())
    }

    /// Pay for `n` frames about to be taken: from ordinary headroom if there are `n` units, else from the reserve for class N; `None`
    /// (nothing changed) for class R without the headroom. The promised part is never touched.
    pub fn pay(&mut self, n: u64, class: Class) -> Option<Paid> {
        if self.ordinary() >= n {
            self.headroom = self.headroom.saturating_sub(n);
            return Some(Paid::Headroom);
        }
        if class == Class::N {
            self.draw(n);
            return Some(Paid::Reserve);
        }
        None
    }

    /// Pay for `n` frames a promised build is about to take: from the headroom, the promised part first, if there are `n` units; else from
    /// the class-N reserve (a promised build must not fail).
    pub fn pay_promised(&mut self, n: u64) -> Paid {
        if self.headroom >= n {
            let k = self.promised.min(n);
            self.promised = self.promised.saturating_sub(k);
            self.headroom = self.headroom.saturating_sub(n);
            return Paid::Promised(k);
        }
        self.draw(n);
        Paid::Reserve
    }

    fn draw(&mut self, n: u64) {
        self.drawn = self.drawn.saturating_add(n);
        self.drawn_most = self.drawn_most.max(self.drawn);
    }

    /// Undo a `pay` or `pay_promised` of `n` whose frames were not there.
    pub fn unpay(&mut self, n: u64, paid: Paid) {
        match paid {
            Paid::Headroom => self.headroom = self.headroom.saturating_add(n),
            Paid::Promised(k) => {
                self.headroom = self.headroom.saturating_add(n);
                self.promised = self.promised.saturating_add(k);
            }
            Paid::Reserve => self.drawn = self.drawn.saturating_sub(n),
        }
    }

    /// `n` units were charged to `Own::Heap` for promised index leaves (`Jobs::take_heap_grant`): headroom kept for promised builds.
    pub fn grant(&mut self, n: u64) {
        self.headroom = self.headroom.saturating_add(n);
        self.promised = self.promised.saturating_add(n);
    }

    /// The machine's promises now need `units` (the end of a section): the promised part becomes that, as far as the headroom holds it (what
    /// was built or given back is ordinary headroom again, and a promise that grew takes ordinary units).
    pub fn set_promised(&mut self, units: u64) {
        self.promised = units.min(self.headroom);
    }

    /// `n` of the heap's frames went back to the leaf: the reserve is paid back first, the rest becomes headroom (still charged).
    pub fn give_back(&mut self, n: u64) {
        let repaid = n.min(self.drawn);
        self.drawn = self.drawn.saturating_sub(repaid);
        self.headroom = self.headroom.saturating_add(n.saturating_sub(repaid));
    }

    /// `n` frames of the promise's pool (`PROMISE_POOL`) went back to the leaf: the reserve is paid back first, the rest is headroom kept for
    /// promised builds (the pool's free objects went with the frame, so what the promises still need of the pool's frames may have grown by as
    /// much; the next section end sets the promised part again).
    pub fn give_back_promised(&mut self, n: u64) {
        let repaid = n.min(self.drawn);
        self.drawn = self.drawn.saturating_sub(repaid);
        let rest = n.saturating_sub(repaid);
        self.headroom = self.headroom.saturating_add(rest);
        self.promised = self.promised.saturating_add(rest);
    }

    /// `n` units were charged to `Own::Heap` (a top-up).
    pub fn top_up(&mut self, n: u64) {
        self.headroom = self.headroom.saturating_add(n);
    }

    /// Take the units of ordinary headroom above `target` away, to be credited back to the commit; how many.
    pub fn surplus(&mut self, target: u64) -> u64 {
        let over = self.ordinary().saturating_sub(target);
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
