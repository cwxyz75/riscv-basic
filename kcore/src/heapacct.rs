//! Who pays for the kernel heap's frames (T255, OD216, OD223, OD225; T271 PR B): the heap's side of the job ledger's `Own::Heap`, kept by
//! the heap under its own lock. Every frame the heap takes (a slab's, or a run's for a request above the slabs' largest class) is paid for
//! one of two ways before it is taken:
//!
//! * **headroom**: a unit of `Own::Heap` charged against the machine's commit ahead of use (at a safe point, or by the allocation itself
//!   when it may enter the ledger's gate), so the frame is commit with a free frame behind it (J6 L4);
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
//! taken only by a **promised build** (`pay_promised`: the allocation that builds such a leaf, inside the ledger's gate of the section that builds it),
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
/// the pressure input's commit term (OD308, `crate::machine::Machine::pressure_input`). The kernel's `heap::HEADROOM_TARGET` is this.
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

/// The heap's account as atomics (LGS2, OD313; the census's G1): the same rules as [`HeapAccount`], kept with no lock, so that no account path
/// takes `HEAP` (a section's end, a take of the ledger, the safe point) and the slabs' and runs' paths that do take it pay inline with one
/// compare-and-swap. `HeapAccount` stays as the reference the host model runs this against (`tests/heapacct_model.rs`).
///
/// The headroom is one word, **ordinary** headroom in the low half and the **promised** part in the high half: a payment, a promised build's
/// payment (the promised part first), a grant and the setting of the promised part each move both halves in one compare-and-swap, so no reader
/// sees a unit in both halves or in neither. What was **drawn** from the class-N reserve is a word of its own (with the most ever drawn): a
/// draw is made only when the headroom fell short, and a give-back pays it back first, then adds the rest to the headroom; a reader that sees
/// the two words between the steps of one give-back sees the frame in neither, the lenient side for the floor (the reserve is repaid before the
/// headroom grows) and invisible to the audit, which reads under `HEAP`, where give-backs are made.
pub struct AtomicHeapAccount {
    /// `promised << 32 | ordinary`.
    headroom: crate::sync::AtomicU64,
    drawn: crate::sync::AtomicU64,
    drawn_most: crate::sync::AtomicU64,
    /// Changes of `drawn` made (each draw, each take from it): the leaf's floor is set again by whoever changed it (`kernel/src/heap.rs`'s
    /// settle), told apart by this count rather than by the value, which two changes on two harts can bring back to where it was.
    drawn_moves: crate::sync::AtomicU64,
}

/// The two halves of the headroom word: `(ordinary, promised)`.
const fn split(w: u64) -> (u64, u64) {
    (w & 0xffff_ffff, w >> 32)
}

/// The word of `ordinary` and `promised` (each saturating at a half's largest value, 2^32 - 1 frames: 16 TiB of headroom).
const fn join(ordinary: u64, promised: u64) -> u64 {
    let o = if ordinary > 0xffff_ffff {
        0xffff_ffff
    } else {
        ordinary
    };
    let p = if promised > 0xffff_ffff {
        0xffff_ffff
    } else {
        promised
    };
    p << 32 | o
}

impl Default for AtomicHeapAccount {
    fn default() -> Self {
        AtomicHeapAccount::new()
    }
}

impl AtomicHeapAccount {
    /// Nothing charged, nothing drawn.
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new() -> AtomicHeapAccount {
        AtomicHeapAccount {
            headroom: crate::sync::AtomicU64::new(0),
            drawn: crate::sync::AtomicU64::new(0),
            drawn_most: crate::sync::AtomicU64::new(0),
            drawn_moves: crate::sync::AtomicU64::new(0),
        }
    }

    /// Nothing charged, nothing drawn (the checkers' atomics are not `const`).
    #[cfg(any(loom, shuttle))]
    pub fn new() -> AtomicHeapAccount {
        AtomicHeapAccount {
            headroom: crate::sync::AtomicU64::new(0),
            drawn: crate::sync::AtomicU64::new(0),
            drawn_most: crate::sync::AtomicU64::new(0),
            drawn_moves: crate::sync::AtomicU64::new(0),
        }
    }

    fn word(&self) -> u64 {
        self.headroom.load(crate::sync::Ordering::Acquire)
    }

    /// Change the headroom word by `f` (`None` leaves it as it is); what `f` returned.
    fn update<R>(&self, mut f: impl FnMut(u64, u64) -> Option<(u64, u64, R)>) -> Option<R> {
        use crate::sync::Ordering;
        #[cfg_attr(feature = "fault-heapacct-load-store", allow(unused_mut))]
        let mut w = self.word();
        loop {
            let (o, p) = split(w);
            let (o2, p2, r) = f(o, p)?;
            #[cfg(feature = "fault-heapacct-load-store")]
            {
                // (the negative control: the word read, then stored: a payment between the two is lost)
                crate::sync::spin_loop();
                self.headroom.store(join(o2, p2), Ordering::Release);
                return Some(r);
            }
            #[cfg(not(feature = "fault-heapacct-load-store"))]
            match self.headroom.compare_exchange_weak(
                w,
                join(o2, p2),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(r),
                Err(now) => w = now,
            }
        }
    }

    /// Units of headroom (the promised part included).
    pub fn headroom(&self) -> u64 {
        let (o, p) = split(self.word());
        o.saturating_add(p)
    }

    /// Of the headroom, the units kept for promised builds.
    pub fn promised(&self) -> u64 {
        split(self.word()).1
    }

    /// The headroom any take may use.
    pub fn ordinary(&self) -> u64 {
        split(self.word()).0
    }

    /// Frames the heap holds from the class-N reserve, uncharged.
    pub fn drawn(&self) -> u64 {
        self.drawn.load(crate::sync::Ordering::Acquire)
    }

    /// How many times what was drawn has changed (read before an operation and again after it: a change in between, this hart's or
    /// another's, whatever it left the value at).
    pub fn drawn_moves(&self) -> u64 {
        self.drawn_moves.load(crate::sync::Ordering::Acquire)
    }

    /// The most ever drawn at once.
    pub fn drawn_most(&self) -> u64 {
        self.drawn_most.load(crate::sync::Ordering::Relaxed)
    }

    /// Units of ordinary headroom a take of `n` frames lacks.
    pub fn shortfall(&self, n: u64) -> u64 {
        n.saturating_sub(self.ordinary())
    }

    /// [`HeapAccount::pay`]: one compare-and-swap that takes `n` from the ordinary headroom if it has them; else a draw for class N.
    pub fn pay(&self, n: u64, class: Class) -> Option<Paid> {
        if self
            .update(|o, p| (o >= n).then(|| (o.saturating_sub(n), p, ())))
            .is_some()
        {
            return Some(Paid::Headroom);
        }
        if class == Class::N {
            self.draw(n);
            return Some(Paid::Reserve);
        }
        None
    }

    /// [`HeapAccount::pay_promised`].
    pub fn pay_promised(&self, n: u64) -> Paid {
        let paid = self.update(|o, p| {
            (o.saturating_add(p) >= n).then(|| {
                let k = p.min(n);
                (
                    o.saturating_sub(n.saturating_sub(k)),
                    p.saturating_sub(k),
                    k,
                )
            })
        });
        match paid {
            Some(k) => Paid::Promised(k),
            None => {
                self.draw(n);
                Paid::Reserve
            }
        }
    }

    fn draw(&self, n: u64) {
        use crate::sync::Ordering;
        let now = self.drawn.fetch_add(n, Ordering::AcqRel).saturating_add(n);
        self.drawn_most.fetch_max(now, Ordering::Relaxed);
        self.drawn_moves.fetch_add(1, Ordering::AcqRel);
    }

    /// Take up to `n` from what was drawn; how many.
    fn undraw(&self, n: u64) -> u64 {
        use crate::sync::Ordering;
        let mut d = self.drawn.load(Ordering::Acquire);
        loop {
            let k = d.min(n);
            if k == 0 {
                return 0;
            }
            match self.drawn.compare_exchange_weak(
                d,
                d.saturating_sub(k),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.drawn_moves.fetch_add(1, Ordering::AcqRel);
                    return k;
                }
                Err(now) => d = now,
            }
        }
    }

    /// [`HeapAccount::unpay`].
    pub fn unpay(&self, n: u64, paid: Paid) {
        match paid {
            Paid::Headroom => self.top_up(n),
            Paid::Promised(k) => {
                let _ = self.update(|o, p| {
                    Some((
                        o.saturating_add(n.saturating_sub(k)),
                        p.saturating_add(k),
                        (),
                    ))
                });
            }
            Paid::Reserve => {
                let _ = self.undraw(n);
            }
        }
    }

    /// [`HeapAccount::grant`].
    pub fn grant(&self, n: u64) {
        let _ = self.update(|o, p| Some((o, p.saturating_add(n), ())));
    }

    /// [`HeapAccount::set_promised`]: the promised part becomes `units`, as far as the headroom holds it (one compare-and-swap moves the units
    /// between the halves).
    pub fn set_promised(&self, units: u64) {
        let _ = self.update(|o, p| {
            let total = o.saturating_add(p);
            let p2 = units.min(total);
            Some((total.saturating_sub(p2), p2, ()))
        });
    }

    /// [`HeapAccount::give_back`].
    pub fn give_back(&self, n: u64) {
        let rest = n.saturating_sub(self.undraw(n));
        if rest > 0 {
            self.top_up(rest);
        }
    }

    /// [`HeapAccount::give_back_promised`].
    pub fn give_back_promised(&self, n: u64) {
        let rest = n.saturating_sub(self.undraw(n));
        if rest > 0 {
            self.grant(rest);
        }
    }

    /// [`HeapAccount::top_up`].
    pub fn top_up(&self, n: u64) {
        let _ = self.update(|o, p| Some((o.saturating_add(n), p, ())));
    }

    /// [`HeapAccount::surplus`].
    pub fn surplus(&self, target: u64) -> u64 {
        self.update(|o, p| {
            let over = o.saturating_sub(target);
            Some((o.saturating_sub(over), p, over))
        })
        .unwrap_or(0)
    }

    /// Take up to `n` units of ordinary headroom away (to be credited back to the commit); how many.
    pub fn take(&self, n: u64) -> u64 {
        self.update(|o, p| {
            let k = o.min(n);
            Some((o.saturating_sub(k), p, k))
        })
        .unwrap_or(0)
    }

    /// [`HeapAccount::repay`]: up to `n` drawn frames were charged to the commit after all; how many were still drawn (the rest of the charge is
    /// the caller's to give back: a give-back repaid them meanwhile).
    pub fn repay(&self, n: u64) -> u64 {
        self.undraw(n)
    }

    /// [`HeapAccount::floor`].
    pub fn floor(&self, reserve: u64) -> u64 {
        reserve.saturating_sub(self.drawn())
    }

    /// [`HeapAccount::charge_for`].
    pub fn charge_for(&self, frames: u64) -> u64 {
        frames
            .saturating_add(self.headroom())
            .saturating_sub(self.drawn())
    }
}
