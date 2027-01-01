//! Epoch-based reclamation (OSP2, OD276, OD318; SCHED-SMP-SPEC 3.3 as amended 2026-12-04 (b), "Lookups take no lock").
//!
//! A reader resolves a handle, or looks a process up by id, inside an **epoch read section** (a *pin*) and takes no lock. A writer removes
//! the item from the shared table first, then **retires** it; the item's memory (a slot index, a table chunk, an object record) is given back only
//! when no reader that could still hold it is inside a section. One [`Domain`] is one such scheme; its participants are the harts, one record each.
//!
//! * **Pin** ([`Domain::pin`]): stores the global epoch to the hart's own record and makes a full fence, so that either the advancing hart sees the
//!   pin or the pinned hart's loads of the table see the removal. It nests, it needs preemption disabled (asserted, in every build), and it is not a
//!   lock: it is in no order, but `klock`'s held-lock checker refuses a switch point inside one ([`crate::Held::switch_point`]).
//! * **Retire** ([`Domain::retire`]): puts the item on the hart's own bag, tagged with the global epoch read after a full fence (the removal came
//!   first). A bag is a fixed-size ring, so a retire never allocates; a hart whose bag has reached the trigger tries to advance the epoch, and one
//!   whose bag is full is refused ([`Full`], counted): see "Bounded memory".
//! * **Advance** ([`Domain::advance`]): moves the global epoch by one when every pinned participant has seen the current one.
//! * **Reclaim** ([`Domain::reclaim`]): gives back a bag's items whose tag is two epochs old: by then the epoch has advanced twice since the retire,
//!   and each advance needed every pinned hart to have seen the epoch it left, so no section that began before the removal is still open. It runs
//!   from the hart's own safe points (the kernel's: the end of each state section, `user::epoch_safe_point`, its drain after a burst,
//!   `user::drain_epoch_bag`, and the idle loop), and from a retire that finds the bag full (`kdomain`: with the retirer's locks); the callback is the
//!   caller's, and this module allocates nothing there.
//!
//! **Bounded memory.** (`reclaim` moves the epoch on itself, at most twice, until the newest item is due; a refused retire always attempts an advance.) Sections are short (KW1: no wait and no switch point inside one), so the epoch advances whenever each hart leaves its section
//! for a moment, and a bag holds a few items **if its hart reclaims**. The contract is the caller's: a hart retires at most
//! `bag_cap - trigger` items between two safe points that call [`Domain::reclaim`], and calls it when a retire says [`Retired::ReclaimDue`]. A safe point
//! may take a part ([`Domain::reclaim_at_most`]); whoever retired a burst then reclaims part after part until the bag is empty, for **no other hart can
//! empty it** and this one may reach no further safe point. A hart that
//! holds `trigger` items tries to advance on every `stride`th retire (a sixty-fourth of the room above the trigger, at least 1); one that holds `bag_cap` of them is refused: `Err(`[`Full`]`(item))`, counted in
//! [`BagStats::refused`]. The item, which is already out of its table, must not be dropped (its slot would leak): the caller reclaims what is due and
//! retries (the callback needs no lock but the allocator's, so this is done inside the retire), or panics with the counters: a second refusal means a
//! section held past its rules (some hart pinned for as long as the bag takes to fill).
//!
//! The model checks of this protocol are `klock/tests/epoch_concurrency.rs` (loom and shuttle, with the negative controls `fault-epoch-*`).

use crate::Machine;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use kcore::sync::{fence, AtomicU64, Ordering};

/// The sizes of a domain's bags.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Config {
    /// How many retired items one hart's bag holds at most.
    pub bag_cap: usize,
    /// At this many, a retire tries to advance the epoch (and reports what is due). At most `bag_cap`.
    pub trigger: usize,
}

impl Config {
    /// The kernel's sizes: a bag of 4096 items, advance attempts from 1024.
    pub const KERNEL: Config = Config {
        bag_cap: 4096,
        trigger: 1024,
    };
}

/// What a successful retire says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Retired {
    /// The item is on the bag; nothing is due.
    Queued,
    /// The item is on the bag, and the bag holds items that [`Domain::reclaim`] can give back now: call it at the next safe point.
    ReclaimDue,
}

/// The bag is full: the item was not taken. Some hart has been pinned for long enough to fill it, which a section's rules forbid.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Full<T>(pub T);

/// What a hart's bag has done (read by its own hart).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct BagStats {
    /// Items retired and taken.
    pub retired: u64,
    /// Items given back by reclaim.
    pub reclaimed: u64,
    /// Retires refused because the bag was full: the bound was reached.
    pub refused: u64,
    /// The most items the bag has held at once.
    pub high_water: usize,
    /// Items on the bag now.
    pub pending: usize,
}

/// The state only the owning hart touches.
struct Own<T> {
    /// How many pins the hart holds (nesting).
    depth: u32,
    /// The ring: `len` entries from `head`, each `(tag, item)`, tags not decreasing.
    ring: Box<[Option<(u64, T)>]>,
    head: usize,
    len: usize,
    stats: BagStats,
}

/// One participant: the hart's published section and its own state.
#[repr(align(64))]
struct Part<T> {
    /// 0 when the hart is outside a section, else `(epoch << 1) | 1`, the epoch it read when it entered the outermost one.
    local: AtomicU64,
    /// How many items the hart's bag holds: a copy of `Own::len` that its own hart reads with one load and no section (the safe point's quick look,
    /// [`Domain::pending_here`]). Written by the hart alone, inside its sections with interrupts off.
    queued: AtomicU64,
    own: UnsafeCell<Own<T>>,
}

// SAFETY: `own` is touched only through `with_own`, which turns interrupts off and only then asks which hart this is (`M::hart()`, which the
// `Machine` contract says is the running hart's index, unique among the running contexts: the soundness of this impl rests on it), so the record
// is the running hart's own, no other hart touches it and no handler on this hart can interleave with a touch; `local` is atomic. `T: Send`
// because an item is retired on one hart and reclaimed by the same hart only, but the domain itself is shared.
unsafe impl<T: Send> Sync for Part<T> {}

/// A value on a cache line of its own (a word that one kind of access writes often, kept off the line another kind only reads).
#[repr(align(64))]
struct OwnLine<V>(V);

/// One epoch scheme over a set of harts.
pub struct Domain<M: Machine, T: Copy + Send> {
    global: AtomicU64,
    /// How many items all the bags hold together (each hart adds and takes away its own): a safe point on any hart whose look finds 0 needs nothing
    /// more, one load ([`Domain::pending_anywhere`]). A line of its own: every retire and reclaim writes it, every pin reads `global`.
    queued: OwnLine<AtomicU64>,
    parts: Box<[Part<T>]>,
    cfg: Config,
    _m: PhantomData<fn() -> M>,
}

/// An epoch read section. Dropping it leaves the section. Not `Send`: it belongs to the hart that pinned.
pub struct Pin<'a, M: Machine, T: Copy + Send> {
    domain: &'a Domain<M, T>,
    hart: usize,
    epoch: u64,
    _not_send: PhantomData<*mut ()>,
}

impl<M: Machine, T: Copy + Send> Domain<M, T> {
    /// A domain of `harts` participants (the kernel passes the count KSC5 sized the hart tables with). Allocates the bags; nothing after allocates.
    pub fn new(harts: usize, cfg: Config) -> Self {
        assert!(
            cfg.bag_cap > 0 && cfg.trigger > 0 && cfg.trigger <= cfg.bag_cap,
            "an epoch domain needs 0 < trigger <= bag_cap"
        );
        let parts: Vec<Part<T>> = (0..harts)
            .map(|_| Part {
                local: AtomicU64::new(0),
                queued: AtomicU64::new(0),
                own: UnsafeCell::new(Own {
                    depth: 0,
                    ring: alloc::vec![None; cfg.bag_cap].into_boxed_slice(),
                    head: 0,
                    len: 0,
                    stats: BagStats::default(),
                }),
            })
            .collect();
        Domain {
            global: AtomicU64::new(0),
            queued: OwnLine(AtomicU64::new(0)),
            parts: parts.into_boxed_slice(),
            cfg,
            _m: PhantomData,
        }
    }

    /// The bags' sizes.
    pub fn config(&self) -> Config {
        self.cfg
    }

    /// How many participants there are.
    pub fn harts(&self) -> usize {
        self.parts.len()
    }

    /// The global epoch now.
    pub fn epoch(&self) -> u64 {
        self.global.load(Ordering::Acquire)
    }

    /// The calling hart's record. Only a hart that cannot move (preemption disabled, or interrupts off) gets an answer that stays true.
    fn mine(&self) -> (usize, &Part<T>) {
        let hart = M::hart();
        match self.parts.get(hart) {
            Some(p) => (hart, p),
            #[allow(clippy::panic)]
            // INVARIANT: the domain is sized from the same hart count that numbers the harts; a larger index is a kernel bug
            None => panic!(
                "hart {hart} is not a participant of an epoch domain of {}",
                self.parts.len()
            ),
        }
    }

    /// Run `f` on the calling hart's own state, with interrupts off for its length (a handler on the hart may pin or retire too).
    ///
    /// The hart is resolved **after** interrupts are off: a thread that runs with them on may be moved to another hart between asking which it is and
    /// touching that hart's record, and would then alias another hart's `&mut`.
    fn with_own<R>(&self, f: impl FnOnce(&mut Own<T>) -> R) -> R {
        let was = M::irq_save();
        let (_, part) = self.mine();
        // SAFETY: see the `Sync` impl: the owning hart (resolved with interrupts off, so it cannot change under us), interrupts off, and `f` is one of
        // this module's closures, which call nothing that comes back here.
        let r = f(unsafe { &mut *part.own.get() });
        M::irq_restore(was);
        r
    }

    /// `with_own`, with the hart's published record as well (its `queued` copy of the bag's length).
    fn with_part<R>(&self, f: impl FnOnce(&Part<T>, &mut Own<T>) -> R) -> R {
        let was = M::irq_save();
        let (_, part) = self.mine();
        // SAFETY: as `with_own`.
        let r = f(part, unsafe { &mut *part.own.get() });
        M::irq_restore(was);
        r
    }

    /// Does any hart's bag hold an item? One load: the quick look of a safe point, before [`Domain::pending_here`].
    pub fn pending_anywhere(&self) -> bool {
        self.queued.0.load(Ordering::Relaxed) != 0
    }

    /// How many items the calling hart's bag holds (as [`Domain::pending_here`]: exact with interrupts off).
    pub fn queued_here(&self) -> u64 {
        self.parts
            .get(M::hart())
            .map_or(0, |p| p.queued.load(Ordering::Relaxed))
    }

    /// Does the calling hart's bag hold an item? Exact when the hart cannot move (interrupts off, as at the kernel's safe points);
    /// otherwise a hint, which only decides whether a reclaim is tried now. No section is entered and no interrupt state is changed.
    pub fn pending_here(&self) -> bool {
        let hart = M::hart();
        // (as loud as `mine` about a hart the domain was not sized for, in the builds that check)
        debug_assert!(
            hart < self.parts.len(),
            "hart {hart} is not in the epoch domain"
        );
        self.parts
            .get(hart)
            .is_some_and(|p| p.queued.load(Ordering::Relaxed) != 0)
    }

    /// Enter an epoch read section (they nest). Preemption must be disabled (asserted in every build): the pin is stored in the hart's own record.
    ///
    /// The store of the epoch is followed by a full fence (the section's loads of the table are after it): see the module comment.
    #[track_caller]
    pub fn pin(&self) -> Pin<'_, M, T> {
        assert!(
            M::preemption_disabled(),
            "an epoch read section is entered with preemption enabled"
        );
        // (one section with interrupts off: a handler that pins between the depth and the store would read an epoch that is not yet published; on a
        // machine where preemption disabled is interrupts off, the assert above already says they are)
        let masked = M::preemption_disabled_masks_irqs();
        let (hart, epoch) = {
            let was = if masked { false } else { M::irq_save() };
            let (hart, part) = self.mine();
            // SAFETY: as `with_own`: the running hart's own record, interrupts off, nothing in the body calls back here.
            let o = unsafe { &mut *part.own.get() };
            o.depth = o.depth.saturating_add(1);
            let epoch = if o.depth == 1 {
                // (`Acquire`: it pairs with the `Release` of the advance that made this epoch, so a retire's later read of the epoch cannot return an
                // older one than a reader that has already fenced)
                let e = self.global.load(Ordering::Acquire);
                part.local.store((e << 1) | 1, Ordering::Relaxed);
                // (the negative control `fault-epoch-no-fence`: a pin whose store the advancing hart need not see before the reader's loads)
                if !cfg!(feature = "fault-epoch-no-fence") {
                    fence(Ordering::SeqCst);
                }
                e
            } else {
                // a nested pin is inside the outer one's epoch
                part.local.load(Ordering::Relaxed) >> 1
            };
            if !masked {
                M::irq_restore(was);
            }
            (hart, epoch)
        };
        M::pinned();
        Pin {
            domain: self,
            hart,
            epoch,
            _not_send: PhantomData,
        }
    }

    /// Is the calling hart inside a section?
    pub fn pinned(&self) -> bool {
        self.with_own(|o| o.depth > 0)
    }

    /// Retire `item`, which the caller has already removed from the shared table (every later reader's loads see the removal).
    ///
    /// Preemption must be disabled (asserted). Takes no lock and allocates nothing; the caller may hold any lock. `Err(Full(item))` when the hart's bag
    /// holds `bag_cap` items (counted as refused).
    #[track_caller]
    pub fn retire(&self, item: T) -> Result<Retired, Full<T>> {
        assert!(
            M::preemption_disabled(),
            "an item is retired with preemption enabled"
        );
        let cap = self.cfg.bag_cap;
        let trigger = self.cfg.trigger;
        let (queued, len) = self.with_part(|part, o| {
            // the removal is before this fence and the read of the epoch after it: a reader that this retire does not wait for began after the removal
            // (the negative control `fault-epoch-retire-no-fence`: the removal may still sit in the store buffer when the epoch is read). The tag is read
            // inside the section with interrupts off, so a handler's retire cannot put a later tag ahead of it on the ring
            if !cfg!(feature = "fault-epoch-retire-no-fence") {
                fence(Ordering::SeqCst);
            }
            let tag = self.global.load(Ordering::Relaxed);
            if o.len >= cap {
                o.stats.refused = o.stats.refused.saturating_add(1);
                return (false, o.len);
            }
            let at = o.head.saturating_add(o.len).checked_rem(cap).unwrap_or(0);
            if let Some(slot) = o.ring.get_mut(at) {
                *slot = Some((tag, item));
            }
            o.len = o.len.saturating_add(1);
            o.stats.retired = o.stats.retired.saturating_add(1);
            o.stats.high_water = o.stats.high_water.max(o.len);
            o.stats.pending = o.len;
            part.queued.store(o.len as u64, Ordering::Relaxed);
            self.queued.0.fetch_add(1, Ordering::Relaxed);
            (true, o.len)
        });
        // past the trigger the epoch is pushed on at every `stride`th retire, a sixty-fourth of the room left (an advance is a look at every hart, and the
        // retire may hold locks): 48 for the kernel's bag, every retire for a small one
        let stride = (cap.saturating_sub(trigger) / 64).max(1);
        if len >= trigger && (!queued || len.wrapping_sub(trigger).checked_rem(stride) == Some(0)) {
            self.advance();
        }
        if !queued {
            return Err(Full(item));
        }
        Ok(if self.with_own(|o| self.due(o)) {
            Retired::ReclaimDue
        } else {
            Retired::Queued
        })
    }

    /// Does the bag's oldest item have a tag two epochs old?
    fn due(&self, o: &Own<T>) -> bool {
        if o.len == 0 {
            return false;
        }
        let g = self.global.load(Ordering::Acquire);
        matches!(o.ring.get(o.head), Some(Some((tag, _))) if Self::old_enough(*tag, g))
    }

    /// Is an item tagged `tag` reclaimable at the global epoch `g`? Two epochs on (the negative control `fault-epoch-reclaim-early`: one).
    fn old_enough(tag: u64, g: u64) -> bool {
        let lag = if cfg!(feature = "fault-epoch-reclaim-early") {
            1
        } else {
            2
        };
        tag.saturating_add(lag) <= g
    }

    /// Begin a grace period (SW1, OSP4 part 3): what the caller wrote before this call (a sweep's phase) is seen by every section that begins after it,
    /// and [`Domain::grace_over`] with the returned tag says when every section that began before it has ended. The same argument as a retire's: a full
    /// fence, then the global epoch read (the negative control `fault-epoch-grace-early` ends the period at once: `tests/sweep_grace.rs`).
    pub fn grace_begin(&self) -> u64 {
        fence(Ordering::SeqCst);
        self.global.load(Ordering::Acquire)
    }

    /// Has the grace period begun at `tag` ended: has every section that began before its [`Domain::grace_begin`] ended? Two epochs on, as a retired
    /// item's (a section pinned at `tag` or before blocks the advance from `tag + 1`). Moves the epoch on itself (one look at each participant, at
    /// most twice). Takes no lock; any hart, in no section of its own (a caller's own pin would hold the epoch where it is).
    pub fn grace_over(&self, tag: u64) -> bool {
        if cfg!(feature = "fault-epoch-grace-early") {
            return true;
        }
        for _ in 0..2 {
            if Self::old_enough(tag, self.global.load(Ordering::Acquire)) {
                return true;
            }
            self.advance();
        }
        Self::old_enough(tag, self.global.load(Ordering::Acquire))
    }

    /// Move the global epoch on by one if every pinned participant has seen the current one. True when it moved (by this call).
    ///
    /// Any hart may call it, in or out of a section, with any lock held: it takes no lock and allocates nothing. Its cost is one look at each
    /// participant, so it is called only when something waits for it (a bag at its trigger, a safe point with a bag to empty).
    pub fn advance(&self) -> bool {
        let g = self.global.load(Ordering::Relaxed);
        // the participants' pins are read after this fence: a pin that began before it is seen, or the pinned hart's loads see what was removed before it
        // (the negative control `fault-epoch-advance-no-fence`)
        if !cfg!(feature = "fault-epoch-advance-no-fence") {
            fence(Ordering::SeqCst);
        }
        for (i, part) in self.parts.iter().enumerate() {
            // (the negative control `fault-epoch-ignore-participant`: the last hart is never looked at)
            if cfg!(feature = "fault-epoch-ignore-participant")
                && i.saturating_add(1) == self.parts.len()
            {
                continue;
            }
            let l = part.local.load(Ordering::Relaxed);
            if l & 1 == 1 && l >> 1 != g {
                return false;
            }
        }
        fence(Ordering::Acquire);
        self.global
            .compare_exchange(g, g.saturating_add(1), Ordering::Release, Ordering::Relaxed)
            .is_ok()
    }

    /// Give back, through `f`, this hart's retired items that are two epochs old; returns how many. Called from the hart's own safe points with no
    /// lock held (`f` is the caller's: it returns a slot to the registry's free list, a chunk to the allocator). Nothing here allocates.
    pub fn reclaim(&self, f: impl FnMut(T)) -> usize {
        self.reclaim_at_most(usize::MAX, f)
    }

    /// [`Domain::reclaim`] of at most `max` items, the oldest first: the rest stay due. A safe point that holds interrupts off bounds its section by this (a
    /// full bag is thousands of items); a caller that may have retired more than `max` calls it again until [`Domain::pending_here`] is false.
    pub fn reclaim_at_most(&self, max: usize, mut f: impl FnMut(T)) -> usize {
        let cap = self.cfg.bag_cap;
        // a safe point moves the epoch itself (at most twice: one look at every hart each) until the newest item is due, so that a hart that follows
        // the contract finds its whole bag due whenever nobody is pinned, whatever the stride of the retires' own attempts
        for _ in 0..2 {
            let newest_due = self.with_own(|o| {
                let last = o.head.saturating_add(o.len).saturating_sub(1).checked_rem(cap).unwrap_or(0);
                o.len == 0
                    || matches!(o.ring.get(last), Some(Some((tag, _))) if Self::old_enough(*tag, self.global.load(Ordering::Acquire)))
            });
            if newest_due {
                break;
            }
            self.advance();
        }
        let g = self.global.load(Ordering::Acquire);
        let mut n = 0usize;
        while n < max {
            // one item at a time, so that a handler's retire between two of them finds the ring consistent
            let next = self.with_part(|part, o| {
                if o.len == 0 {
                    return None;
                }
                let Some(Some((tag, item))) = o.ring.get(o.head).copied() else {
                    return None;
                };
                if !Self::old_enough(tag, g) {
                    return None;
                }
                if let Some(slot) = o.ring.get_mut(o.head) {
                    *slot = None;
                }
                o.head = o.head.saturating_add(1).checked_rem(cap).unwrap_or(0);
                o.len = o.len.saturating_sub(1);
                o.stats.reclaimed = o.stats.reclaimed.saturating_add(1);
                o.stats.pending = o.len;
                part.queued.store(o.len as u64, Ordering::Relaxed);
                self.queued.0.fetch_sub(1, Ordering::Relaxed);
                Some(item)
            });
            match next {
                Some(item) => {
                    f(item);
                    n = n.saturating_add(1);
                }
                None => break,
            }
        }
        n
    }

    /// The calling hart's bag, as it stands.
    pub fn bag_stats(&self) -> BagStats {
        self.with_own(|o| o.stats)
    }
}

impl<M: Machine, T: Copy + Send> Pin<'_, M, T> {
    /// The epoch this section was entered at (the outermost pin's).
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl<M: Machine, T: Copy + Send> Drop for Pin<'_, M, T> {
    fn drop(&mut self) {
        // (a pin ends with preemption still disabled: a lock guard dropped inside the section, or a wait, would have turned interrupts back on, and the
        // hart may have moved. Asserted in every build)
        assert!(
            M::preemption_disabled(),
            "an epoch read section ends with preemption enabled"
        );
        let Some(part) = self.domain.parts.get(self.hart) else {
            return;
        };
        let masked = M::preemption_disabled_masks_irqs();
        let was = if masked { false } else { M::irq_save() };
        // SAFETY: as `with_own`: the pinning hart's own record (the pin is not `Send` and preemption stayed disabled, so this is still that hart),
        // interrupts off.
        let o = unsafe { &mut *part.own.get() };
        assert!(
            o.depth > 0,
            "an epoch read section left that was not entered"
        );
        o.depth = o.depth.saturating_sub(1);
        if o.depth == 0 {
            // the section's loads are done before the hart is seen outside it
            part.local.store(0, Ordering::Release);
        }
        if !masked {
            M::irq_restore(was);
        }
        M::unpinned();
    }
}
