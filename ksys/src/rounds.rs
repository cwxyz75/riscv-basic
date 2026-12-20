//! The rounds of a call whose page tables are built in slices (T372): what the kernel does between the slices and the section that makes the mapping or the
//! thread, written against a trait so that the host tests drive the same loop with a scripted sibling (a table freed between two rounds) and a fake
//! machine. The kernel's `ops` are its sections (`kernel/src/user/calls.rs`, `proccalls.rs`).
//!
//! **No bound, and no refusal for the caller** (CONCURRENCY rule 1): a round goes on only because another thread of the process did something since the last
//! one (freed a table in the range, or at least `PRUNE_RING` anywhere, or changed the call's handle, region or record), so each round is another thread's
//! progress, and the call's own work in it is a slice and a check of at most `PRUNE_RING` records. No lock, flag or wait is added here.

use crate::{AsCall, Machine, PlanCheck, Reply, TablePlan};
use abi::status::Status;
use kcore::pagetable::PhysMem;

/// What the section that makes the mapping found.
pub enum MapRound<R> {
    /// The mapping was tried: the call's answer.
    Made(R),
    /// A table in the plan's range may have been freed since: build what is missing and try again, nothing given back.
    Redo,
    /// The plan is for another call than this one: give it back and plan again.
    Replan,
}

/// How a large mapping's rounds ended.
pub enum MapEnd<R> {
    Made(R),
    /// A slice was refused (QUOTA, NO_MEMORY, the target is gone): what was built is given back already.
    Failed(Status),
    /// Given back already; the caller plans again.
    Replan,
}

/// The sections of a large mapping.
pub trait MapOps<R> {
    /// Every slice of the plan's tables (`tables_step` until it says whole), a section each, with the switch point between.
    fn build(&mut self, plan: &mut TablePlan) -> Result<(), Status>;
    /// Give back the slices (`tables_undo_step` until nothing is left).
    fn undo(&mut self, plan: &mut TablePlan);
    /// The section that makes the mapping (`tables_current`, then the call).
    fn finish(&mut self, plan: &TablePlan) -> MapRound<R>;
    /// The switch point between two rounds.
    fn window(&mut self);
}

/// The rounds of a large `process_map` or `process_clone_region`: slices, then the mapping; a table freed in the range meanwhile is built again and the
/// mapping asked again, with no count.
pub fn map_rounds<R>(plan: &mut TablePlan, ops: &mut dyn MapOps<R>) -> MapEnd<R> {
    loop {
        if let Err(e) = ops.build(plan) {
            ops.undo(plan);
            return MapEnd::Failed(e);
        }
        match ops.finish(plan) {
            MapRound::Made(r) => return MapEnd::Made(r),
            MapRound::Redo => ops.window(),
            MapRound::Replan => {
                ops.undo(plan);
                return MapEnd::Replan;
            }
        }
    }
}

/// A round of a spawn that found its tables stale and made nothing.
#[derive(Debug)]
pub struct Stale;

/// The sections of a `thread_spawn`.
pub trait SpawnOps<R> {
    /// A round with a plan: the slices, then the spawn. `Err`: the tables went stale and nothing was made (what was built stays).
    fn once(&mut self, plan: &mut TablePlan) -> Result<R, Stale>;
    /// A round with no plan: the spawn itself. `Err`: the stack turned large since.
    fn plain(&mut self) -> Result<R, Stale>;
    /// The plan the call asks for now.
    fn fresh(&mut self) -> Option<TablePlan>;
    /// Give back the slices of a plan that is not used again.
    fn undo(&mut self, plan: &mut TablePlan);
    /// The switch point between two rounds.
    fn window(&mut self);
}

/// The rounds of a `thread_spawn`: until the spawn is made or refused for a real reason. A round that finds the tables stale looks at what the call is
/// asked for again: the same stack (the same process, place and length) keeps its tables, and the next slices build only what the space's ring of frees names;
/// another stack has the old tables given back and is planned; no large stack is spawned plainly.
pub fn spawn_rounds<R>(mut plan: Option<TablePlan>, ops: &mut dyn SpawnOps<R>) -> R {
    loop {
        let stale = match plan.as_mut() {
            Some(p) => ops.once(p),
            None => ops.plain(),
        };
        if let Ok(r) = stale {
            return r;
        }
        ops.window();
        let fresh = ops.fresh();
        let same = match (plan.as_ref(), fresh.as_ref()) {
            (Some(old), Some(f)) => {
                old.tpid == f.tpid && old.start == f.start && old.pages == f.pages
            }
            _ => false,
        };
        if same {
            continue;
        }
        if let Some(old) = plan.as_mut() {
            ops.undo(old);
        }
        plan = fresh;
    }
}

/// The section that makes a large mapping (`process_map` or `process_clone_region`, `n` with arguments `a`) once its tables are built: the plan is checked
/// (`tables_current`), the call is made with the tables found built, and a refusal it gives is looked at again, because the call's own section takes the spaces
/// again after the check and a table freed in the gap makes it refuse before it changes anything (`Redo`); a refusal that is the call's own (a decommit under
/// way: its need is posted) goes on with the tables whole, and the kernel makes the call again. The caller takes the SNAPSHOT walker after a `Made`.
pub fn map_section<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    a: &[u64; 6],
    plan: &TablePlan,
) -> MapRound<Reply> {
    map_section_with(c, n, a, plan, |_| {})
}

/// The need the checks before the final section left is no one's to wait for (a look that ran out of budget is kept in the family and goes on in the call): the checks'
/// section is ended first, so a look still in the open family moves to the thread's record, where it is dropped. A frame of its own (KT13).
#[inline(never)]
fn drop_checks_need<M: PhysMem, X: Machine>(c: &mut impl AsCall<M, X>) {
    let c = &mut c.call();
    c.end();
    c.machine.drop_check_need();
}

/// [`map_section`] with `between` run after the plan was found whole and before the call is made: the gap in which the spaces are let go and a sibling's free
/// of a table can land (the host test of the recheck; the kernel passes nothing).
pub fn map_section_with<M: PhysMem, X: Machine, C: AsCall<M, X>>(
    c: &mut C,
    n: usize,
    a: &[u64; 6],
    plan: &TablePlan,
    between: impl FnOnce(&mut C),
) -> MapRound<Reply> {
    let step = |c: &mut dyn FnMut() -> PlanCheck| match c() {
        PlanCheck::Whole => None,
        PlanCheck::Redo => Some(MapRound::Redo),
        PlanCheck::Replan => Some(MapRound::Replan),
    };
    if let Some(r) = step(&mut || crate::tables_current(c, n, a, plan)) {
        return r;
    }
    drop_checks_need(c);
    between(c);
    let r = crate::proc_call_prebuilt(n, *a, plan.gen, c).unwrap_or(Err((
        Status::BadSyscall,
        None,
        None,
    )));
    // (a table freed in the gap between the check and the section: the section answered nothing, the mark says so, and the rounds build what went)
    if c.call().machine.take_tables_stale() {
        // (the call's section holds the spaces still: they are let go before the next round looks at the objects again, OBJ comes before AS)
        c.call().end();
        return MapRound::Redo;
    }
    MapRound::Made(r)
}
