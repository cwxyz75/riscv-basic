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
//! No step holds a lock across another (K5): the family's lock, then `JOBS` to credit and `FRAME` per frame, one address space under its `AS` lock
//! at a time. [`reclaim_all`] runs the steps one after another for the host tests, where nothing runs between them.

use crate::proc::{
    vmo_range_finish, vmo_range_next_owner, vmo_range_take, vmo_range_unmap_owner, Machine, PCtx,
    RangeBatch, RangeCall,
};
use abi::syscall as nr;
use kcore::aspace::ReclaimPick;
use kcore::pagetable::PhysMem;

/// What one step has in hand: the pick, the owners walked so far, and what the mappings showed.
#[derive(Debug, Clone, Copy)]
pub struct Step {
    pub pick: ReclaimPick,
    /// The greatest process id that maps the VMO or a node below it when the step began: where the walk of the aging stops. A mapping made later is not
    /// walked, and need not be (it is made after the pick, so its leaves are made with the flag set and the page stays for this step); the take recomputes
    /// its own bound.
    bound: u64,
    /// The last process whose space was walked (the walk goes up from it).
    cursor: u64,
    /// The pages (bits of the leaf) whose mappings had the accessed flag set.
    used: u64,
}

impl Step {
    /// A step for `pick`, whose VMO is mapped by processes up to `bound` (T324's swap-out sweep builds its steps as the reclaim sweep does).
    pub fn new(pick: ReclaimPick, bound: u64) -> Step {
        Step {
            pick,
            bound,
            cursor: 0,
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
pub enum Picked {
    /// No family is due: nothing to reclaim.
    Nothing,
    /// A family was due and had no clean page (it is not due now): ask again.
    Drained,
    /// A step to run.
    Step(Step),
}

/// Pick: the next step of the sweep (under the family's lock).
pub fn reclaim_pick<M: PhysMem, X: Machine>(c: &mut PCtx<'_, M, X>) -> Picked {
    let Some(f) = c.mem.reclaimable() else {
        return Picked::Nothing;
    };
    // (T323: no page of a NONPAGED job is chosen; the family's lock, then `JOBS` for the question, in the order of the credit that follows a drop)
    let jobs = f.jobs;
    let Some(pick) = f.vmos.reclaim_scan(&mut |j| jobs.ledger().is_nonpaged(j)) else {
        return Picked::Drained;
    };
    Picked::Step(Step {
        pick,
        bound: f.vmos.max_mapper(pick.vmo),
        cursor: 0,
        used: 0,
    })
}

/// The next process (above the last one walked) that maps the step's VMO or a node below it, if any.
pub fn reclaim_age_next<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
    step: &Step,
) -> Option<u64> {
    if step.mask() == 0 {
        return None;
    }
    c.mem
        .fam(step.pick.vmo)
        .vmos
        .next_mapper(step.pick.vmo, step.cursor, step.bound)
}

/// Age: take the accessed flag from the pages of the step in process `owner`'s space (the caller holds it, and no other), for the VMO and every node
/// below it, and have every hart drop what it cached if anything changed. The pages whose flag was set are noted in the step.
pub fn reclaim_age_owner<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
    step: &mut Step,
    owner: u64,
) {
    let PCtx {
        procs,
        mem,
        machine,
        ..
    } = c;
    let f = mem.fam(step.pick.vmo);
    let (mm, vmos) = (f.mm, f.vmos);
    step.cursor = owner;
    let Some(p) = procs.get_mut(&owner) else {
        return;
    };
    let (base, mask) = (step.pick.base, step.mask());
    let mut used = 0u64;
    vmos.for_each_below(step.pick.vmo, 0, &mut |d, nbase| {
        // (the leaf's page `base + i` of the root is page `base + i - nbase` of the node: the bits move up when the node starts above the leaf)
        let (first, m, up) = if nbase <= base {
            (base.saturating_sub(nbase), mask, 0)
        } else {
            let up = nbase.saturating_sub(base);
            if up >= 64 {
                return;
            }
            (0, mask >> up, up)
        };
        used |= p.aspace.held_mut().age_vmo_pages(mm, d, first, m) << up;
    });
    step.used |= used;
    if used != 0 {
        // (the harts that ran this space and the pages whose flag went: a downgrade, OD233)
        machine.shootdown_of(&p.aspace);
    }
}

/// Decide, after the aging: the victims whose mappings showed a use stay (their `recent` bit is set again), and the counters move. Whether the run may be
/// dropped (no victim was used: the run is one piece for the decommit's steps, so a used page keeps the whole run for the next round, where the
/// sweep finds it aged and takes it a step later).
pub fn reclaim_settle<M: PhysMem, X: Machine>(c: &mut PCtx<'_, M, X>, step: &Step) -> bool {
    let victims = step.pick.victims();
    let kept = step.used & victims;
    let f = c.mem.fam(step.pick.vmo);
    if step.used != 0 {
        f.vmos
            .reclaim_keep(step.pick.vmo, step.pick.base, step.used);
    }
    kcore::reclaim::note_aged(u64::from(step.pick.aged.count_ones()));
    kcore::reclaim::note_kept(u64::from(kept.count_ones()));
    step.pick.run.is_some() && kept == 0
}

/// Begin the drop of the step's run: the VMO is busy until `reclaim_end`. `None` when it cannot be (another decommit has hold of it, the VMO went).
pub fn reclaim_begin<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
    step: &Step,
) -> Option<RangeCall> {
    let (a, b) = step.pick.run?;
    let f = c.mem.fam(step.pick.vmo);
    match f.vmos.range_begin(f.jobs, step.pick.vmo, a, b, None) {
        Ok(true) => Some(RangeCall { id: step.pick.vmo }),
        _ => None,
    }
}

/// The drop is over (whatever its steps answered): the VMO is free for the next call. The pages taken are counted.
pub fn reclaim_end<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
    call: RangeCall,
    dropped: u64,
    finished: bool,
) {
    let f = c.mem.fam(call.id);
    let _ = f.vmos.range_end(f.mm, f.jobs, call.id, finished);
    kcore::reclaim::note_dropped(dropped);
}

/// The whole drop of a run with no switch point between the parts (the host tests, where nothing else runs). Returns the pages dropped.
pub fn reclaim_drop_all<M: PhysMem, X: Machine>(c: &mut PCtx<'_, M, X>, step: &Step) -> u64 {
    let Some(call) = reclaim_begin(c, step) else {
        return 0;
    };
    let mut dropped = 0u64;
    let mut ok = true;
    let mut batch = RangeBatch::EMPTY;
    loop {
        if vmo_range_take(c, call, &mut batch).is_err() {
            ok = false;
            break;
        }
        while let Some(owner) = vmo_range_next_owner(c, call, &batch) {
            vmo_range_unmap_owner(c, nr::VMO_DECOMMIT, call, &mut batch, owner);
        }
        dropped = dropped.saturating_add(batch.pages());
        match vmo_range_finish(c, nr::VMO_DECOMMIT, call, &mut batch) {
            Ok(true) => break,
            Ok(false) => {}
            Err(_) => {
                ok = false;
                break;
            }
        }
    }
    reclaim_end(c, call, dropped, ok);
    dropped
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
        let mut step = match reclaim_pick(c) {
            Picked::Nothing => break,
            Picked::Drained => continue,
            Picked::Step(s) => s,
        };
        while let Some(owner) = reclaim_age_next(c, &step) {
            reclaim_age_owner(c, &mut step, owner);
        }
        if reclaim_settle(c, &step) {
            dropped = dropped.saturating_add(reclaim_drop_all(c, &step));
        }
    }
    dropped
}
