//! Reclaim of clean pages of pagers' VMOs (T321, KERNEL-V1-SPEC 4.4 as amended 2026-12-01, OD251): the steps of a pass, in the parts the kernel runs under
//! different locks, as `vmo_decommit`'s are (`proc.rs`). A pass is made of **steps**; each step looks at one leaf of one pager VMO's page index:
//!
//! 1. **pick** (`reclaim_pick`, the family's lock): `Vmos::reclaim_scan` ages the clean pages that were used since the sweep last passed (the clock's
//!    second chance) and names the first run of clean pages that were not.
//! 2. **age** (`reclaim_age_next`, `reclaim_age_owner`, one address space at a time under its lock): the accessed flag is taken from the mappings of the
//!    pages aged **and of the victims**, one downgrade shootdown for each space that changed (OD233's batch: a clear of the flag is a downgrade). A
//!    victim whose mapping had the flag set was used after all (Svadu hardware sets it with no fault; under Svade nothing does but the fault that also
//!    touches the page): it stays, and the run is not dropped.
//! 3. **drop** (`reclaim_begin`, then `vmo_range_take`, `vmo_range_next_owner`, `vmo_range_unmap_owner`, `vmo_range_finish` and `reclaim_end`): the
//!    kernel's own decommit of the run, the path `vmo_decommit` takes for a pager's VMO: the pages leave the index (a dirty or in-transit page stays: a
//!    page that was stored to since the pick is not a victim any more), every mapping of them is removed and shot down before the frames go back (TLB2),
//!    and the pager VMO's job is credited. V4 does not apply (OD234): the next touch is a request to the pager.
//!
//! No step holds a lock across another (K5): the family's lock, then the ledger's gate to credit and `FRAME` per frame, one address space under its `AS` lock
//! at a time. [`reclaim_all`] runs the steps one after another for the host tests, where nothing runs between them.

use crate::proc::{
    visit_owner, vmo_range_finish, vmo_range_next_owner, vmo_range_take, vmo_range_unmap_owner,
    Machine, PCtx, RangeBatch, RangeCall, Shoot,
};
use crate::walks::{MemCtx, WithMem};
use abi::syscall as nr;
use kcore::aspace::{ReclaimPick, Vmos};
use kcore::mapwalk::{MapperWalk, Visit, WalkStep};
use kcore::pagetable::PhysMem;

/// What one step has in hand: the pick, the owners walked so far, and what the mappings showed.
#[derive(Debug, Clone, Copy)]
pub struct Step {
    pub pick: ReclaimPick,
    /// The walk of the aging over the spaces that map the pages of the mask (T335 A), begun with the pick: a mapping made later is not walked, and need
    /// not be (it is made after the pick, so its leaves are made with the flag set and the page stays for this step); the drop begins its own walk.
    walk: MapperWalk,
    /// The pages (bits of the leaf) whose mappings had the accessed flag set.
    used: u64,
}

impl Step {
    /// A step for `pick`, under the family's lock in the hold that made the pick (T324's swap-out sweep builds its steps as the reclaim sweep does): the
    /// aging's walk over the pages the mask names begins here.
    pub fn new(vmos: &Vmos, pick: ReclaimPick) -> Step {
        let mask = pick.aged | pick.victims();
        let walk = if mask == 0 {
            MapperWalk::EMPTY
        } else {
            let lo = u64::from(mask.trailing_zeros());
            let hi = 64u64.saturating_sub(u64::from(mask.leading_zeros()));
            MapperWalk::new(
                vmos,
                pick.vmo.id,
                pick.base.saturating_add(lo),
                hi.saturating_sub(lo),
            )
        };
        Step {
            pick,
            walk,
            used: 0,
        }
    }

    /// The pages (bits of the leaf) whose mappings had the accessed flag set.
    pub fn used(&self) -> u64 {
        self.used
    }

    /// The bits (of the leaf's slots) the step takes the accessed flag from: the pages aged and the victims.
    pub fn mask(&self) -> u64 {
        self.pick.aged | self.pick.victims()
    }
}

/// What `reclaim_pick` found.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::large_enum_variant)] // (the step is the answer that matters, and a box would be an allocation in a section)
pub enum Picked {
    /// No family is due: nothing to reclaim.
    Nothing,
    /// A family was due and had no clean page (it is not due now): ask again.
    Drained,
    /// A step to run.
    Step(Step),
}

/// Pick: the next step of the sweep (under the family's lock). A memory-only section (OMM4: the kernel's `MemCtx`, no object, no process table).
pub fn reclaim_pick<M: PhysMem>(c: &mut impl WithMem<M>) -> Picked {
    let Some(f) = c.mem_mut().reclaimable() else {
        return Picked::Nothing;
    };
    // (T323: no page of a NONPAGED job is chosen; the family's lock, then the ledger for the question, in the order of the credit that follows a drop)
    let jobs = f.jobs;
    let Some(pick) = f.vmos.reclaim_scan(&mut |j| jobs.ledger().is_nonpaged(j)) else {
        return Picked::Drained;
    };
    Picked::Step(Step::new(f.vmos, pick))
}

/// The next step of the aging's walk: a space (and node) that maps some of the step's pages, in the VMO or a node below it; `NotYet` (the step's budget
/// is spent: the caller lets go, passes a switch point and asks again, KW1); or `Done`.
pub fn reclaim_age_next<M: PhysMem>(c: &mut impl WithMem<M>, step: &mut Step) -> WalkStep {
    step.walk.next(c.mem_mut().fam(step.pick.vmo).vmos)
}

/// Age: take the accessed flag from the pages of the step in process `visit.owner`'s space (the caller holds it, and no other), in the node the visit
/// names, and have every hart drop what it cached if anything changed (a downgrade, OD233). The pages whose flag was set are noted in the step.
pub fn reclaim_age_owner<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
    step: &mut Step,
    visit: Visit,
) {
    let Some((first, m, up)) = visit.age_window(step.pick.base, step.mask()) else {
        return;
    };
    let used = visit_owner(c, &visit, Shoot::Sweep, |a, mm| {
        a.age_vmo_pages(mm, visit.node, first, m)
    });
    step.used |= used << up;
}

/// `reclaim_age_owner` over the parts of a visit with no `PCtx` (the kernel's, which takes no object lock: OSP5 item 3).
pub fn reclaim_age_in<O: crate::Owners + ?Sized, M: PhysMem, X: Machine>(
    (owners, spaces): (&O, &mut crate::Spaces),
    mem: &mut dyn kcore::vmofam::MemAccess<M>,
    machine: &mut X,
    step: &mut Step,
    visit: Visit,
) {
    let Some((first, m, up)) = visit.age_window(step.pick.base, step.mask()) else {
        return;
    };
    let used = crate::proc::visit_in(
        (owners, spaces),
        mem,
        machine,
        (&visit, Shoot::Sweep),
        |a, mm| a.age_vmo_pages(mm, visit.node, first, m),
    );
    step.used |= used << up;
}

/// Decide, after the aging: the victims whose mappings showed a use stay (their `recent` bit is set again), and the counters move. Whether the run may be
/// dropped (no victim was used: the run is one piece for the decommit's steps, so a used page keeps the whole run for the next round, where the
/// sweep finds it aged and takes it a step later).
pub fn reclaim_settle<M: PhysMem>(c: &mut impl WithMem<M>, step: &Step) -> bool {
    let victims = step.pick.victims();
    let kept = step.used & victims;
    let f = c.mem_mut().fam(step.pick.vmo);
    if step.used != 0 {
        f.vmos
            .reclaim_keep(step.pick.vmo.id, step.pick.base, step.used);
    }
    kcore::reclaim::note_aged(u64::from(step.pick.aged.count_ones()));
    kcore::reclaim::note_kept(u64::from(kept.count_ones()));
    step.pick.run.is_some() && kept == 0
}

/// Begin the drop of the step's run: the VMO is busy until `reclaim_end`, held by the thread that runs the pass (a call or a fault that finds the VMO held
/// lends it its priority, NR2), or by none when `idle` (the idle hart's pass: it is never switched out in the middle of the pass, so it ends within its bound
/// and a waiter sleeps without lending). `None` when it cannot be (another decommit has hold of it, the VMO went): nothing is posted, the sweep goes on.
pub fn reclaim_begin<M: PhysMem>(
    c: &mut impl WithMem<M>,
    step: &Step,
    idle: bool,
) -> Option<RangeCall> {
    let (a, b) = step.pick.run?;
    let f = c.mem_mut().fam(step.pick.vmo);
    match f.vmos.range_begin(f.jobs, step.pick.vmo.id, a, b, None) {
        Ok(true) => {
            // (STR4: the grants of a trapped file's pages stay when the kernel drops its clean frames)
            f.vmos.set_range_reclaim(step.pick.vmo.id);
            if idle {
                f.vmos.set_range_unlendable(step.pick.vmo.id);
            }
            Some(RangeCall {
                id: step.pick.vmo,
                first: a,
                end: b,
            })
        }
        _ => None,
    }
}

/// The drop is over (whatever its steps answered): the VMO is free for the next call. The pages taken are counted.
pub fn reclaim_end<M: PhysMem>(
    c: &mut impl WithMem<M>,
    call: RangeCall,
    dropped: u64,
    finished: bool,
) {
    let f = c.mem_mut().fam(call.id);
    let _ = f.vmos.range_end(f.mm, f.jobs, call.id.id, finished);
    kcore::reclaim::note_dropped(dropped);
}

/// The whole drop of a run with no switch point between the parts (the host tests, where nothing else runs). Returns the pages dropped. It is
/// `reclaim_drop_hold` run until it says it is over, as the kernel runs it with a switch point between the holds.
pub fn reclaim_drop_all<M: PhysMem, X: Machine>(c: &mut PCtx<'_, M, X>, step: &Step) -> u64 {
    let mut run = DropRun::new();
    let mut batch = RangeBatch::EMPTY;
    let mut sections = OneSection(c);
    while !reclaim_drop_hold(&mut sections, step, &mut run, &mut batch, DROP_HOLD_VISITS) {}
    run.dropped
}

/// The visits of the drop's walk one hold makes at most (ASF1, OD290): with the walker's budget per step, a bounded hold.
pub const DROP_HOLD_VISITS: u32 = 16;

/// The sections a drop runs in: the kernel's (OMM4: a memory-only section for each part, and a visit holding the owner's `AS` alone then the family's, all
/// inside one stretch with interrupts off and no switch point, `calls::reclaim_drop`) or the host's (`OneSection`: one context that holds every space).
pub trait DropSections<M: PhysMem> {
    /// Is the pass the idle hart's (never switched out in the middle: its holds record no thread to lend to, NR2)?
    fn idle(&self) -> bool {
        false
    }
    /// Run `f` as a section of the memory alone (no address space, no object, no process table).
    fn section<R>(&mut self, f: impl FnOnce(&mut MemCtx<'_, M>) -> R) -> R;
    /// Part B for one visit of the batch's walk: the span cleared in process `v.owner`'s space (its `AS` alone, then the family's), the harts that ran it
    /// shot down before the locks go (TLB2).
    fn visit(&mut self, batch: &mut RangeBatch, v: Visit);
}

/// The host's sections: every call runs in the one context, which holds every space.
pub struct OneSection<'a, 'b, M: PhysMem, X: Machine>(pub &'a mut PCtx<'b, M, X>);

impl<M: PhysMem, X: Machine> DropSections<M> for OneSection<'_, '_, M, X> {
    fn section<R>(&mut self, f: impl FnOnce(&mut MemCtx<'_, M>) -> R) -> R {
        f(&mut MemCtx {
            mem: &mut *self.0.mem,
        })
    }

    fn visit(&mut self, batch: &mut RangeBatch, v: Visit) {
        vmo_range_unmap_owner(self.0, nr::VMO_DECOMMIT, batch, v);
    }
}

/// Where a drop is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropAt {
    Begin,
    Take,
    Walk,
    Finish,
    End,
    Over,
}

/// What a drop keeps from one hold to the next (the batch itself is in its caller's frame: KT13).
#[derive(Debug)]
pub struct DropRun {
    pub at: DropAt,
    call: Option<RangeCall>,
    pub dropped: u64,
    ok: bool,
}

impl DropRun {
    /// The VMO the drop held (its begin made one and the drop has not ended it yet), for the pass to wake the threads that the drop's hold kept off after its end (NR2).
    pub fn held_vmo(&self) -> Option<kcore::aspace::VmoRef> {
        self.call.map(|c| c.id)
    }

    pub fn new() -> DropRun {
        DropRun {
            at: DropAt::Begin,
            call: None,
            dropped: 0,
            ok: true,
        }
    }
}

impl Default for DropRun {
    fn default() -> DropRun {
        DropRun::new()
    }
}

/// One hold of the kernel's drop of a step's run (the module's part 3): from where `run` is to the end of the run (`true`), or to a `NotYet` of the walk
/// of part B or `max_visits` visits of it (`false`: the caller passes its point and runs the next hold). The run is **one hold**, in the kernel a stretch
/// with interrupts off and no lock between its sections (OMM4, O2; it was a hold of the old global lock), where the walk fits one budget (so that no switch point
/// parks the thread with the VMO busy and its frames detached: a pager's supply and a mapping of the VMO would be refused until it ran again; the run is at
/// most one batch of 64 pages); a bigger walk ends the hold (ASF1, KW1, OD290). A frame of its own (KT13).
#[inline(never)]
pub fn reclaim_drop_hold<M: PhysMem, S: DropSections<M>>(
    s: &mut S,
    step: &Step,
    run: &mut DropRun,
    batch: &mut RangeBatch,
    max_visits: u32,
) -> bool {
    // (the visits this hold has made: a budget bounds each `next`, and a walk whose every step finds a visit never says `NotYet`, so the hold ends after a
    // constant number of visits as well)
    let mut visits = 0u32;
    loop {
        match run.at {
            DropAt::Begin => {
                let idle = s.idle();
                run.call = s.section(|c| reclaim_begin(c, step, idle));
                run.at = if run.call.is_some() {
                    DropAt::Take
                } else {
                    DropAt::Over
                };
            }
            DropAt::Take => {
                let Some(call) = run.call else {
                    run.at = DropAt::Over;
                    continue;
                };
                match s.section(|c| vmo_range_take(c, call, batch)) {
                    Err(_) => {
                        run.ok = false;
                        run.at = DropAt::End;
                    }
                    Ok(true) => run.at = DropAt::Walk,
                    // (the plan of the step's credit spent its slice: nothing is taken and the VMO stays busy; the hold ends, and the next goes on from the plan)
                    Ok(false) => return false,
                }
            }
            DropAt::Walk => {
                let Some(call) = run.call else {
                    run.at = DropAt::Over;
                    continue;
                };
                match s.section(|c| vmo_range_next_owner(c, call, batch)) {
                    WalkStep::Visit(v) => {
                        s.visit(batch, v);
                        visits = visits.saturating_add(1);
                        if visits >= max_visits {
                            return false;
                        }
                    }
                    WalkStep::NotYet => return false,
                    WalkStep::Done => {
                        run.dropped = run.dropped.saturating_add(batch.pages());
                        run.at = DropAt::Finish;
                    }
                }
            }
            DropAt::Finish => {
                let Some(call) = run.call else {
                    run.at = DropAt::Over;
                    continue;
                };
                match s.section(|c| vmo_range_finish(c, nr::VMO_DECOMMIT, call, batch)) {
                    Ok(true) => run.at = DropAt::End,
                    Ok(false) => run.at = DropAt::Take,
                    Err(_) => {
                        run.ok = false;
                        run.at = DropAt::End;
                    }
                }
            }
            DropAt::End => {
                if let Some(call) = run.call {
                    let (dropped, ok) = (run.dropped, run.ok);
                    s.section(|c| reclaim_end(c, call, dropped, ok));
                }
                run.at = DropAt::Over;
            }
            DropAt::Over => return true,
        }
    }
}

/// One pass with no switch points (the host tests): steps until `want` pages were dropped, `max_steps` steps were taken, or no family is due.
/// Returns the pages dropped.
pub fn reclaim_all<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
    want: u64,
    max_steps: u64,
) -> u64 {
    let (mut dropped, mut steps) = (0u64, 0u64);
    kcore::reclaim::note_pass();
    while dropped < want && steps < max_steps {
        steps = steps.saturating_add(1);
        // (the step is used where `reclaim_pick` left it: a copy of it would be a frame of its own, KT13)
        let mut picked = reclaim_pick(c);
        let step = match &mut picked {
            Picked::Nothing => break,
            Picked::Drained => continue,
            Picked::Step(s) => s,
        };
        // (the host's one-go form: nothing runs between two steps, so a `NotYet` is asked again at once)
        loop {
            match reclaim_age_next(c, step) {
                WalkStep::Visit(v) => reclaim_age_owner(c, step, v),
                WalkStep::NotYet => {}
                WalkStep::Done => break,
            }
        }
        if reclaim_settle(c, step) {
            dropped = dropped.saturating_add(reclaim_drop_all(c, step));
        }
    }
    dropped
}
