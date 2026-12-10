//! The in-flight collector's pass (OSP6, OD297 layer 3, OD324; the design note `docs/records/notes/2026-12-05-object-collection-design.md`
//! section 5; INVARIANTS SW1 and IF1): a pass that looks only at the objects with a reference in a queued message, never at every live object.
//!
//! **Why that is enough.** Every counted reference to an object (`Slot::refs`) is held by a handle table (a process's, or the kernel's own, which holds
//! the kernel's holders: a process's hold, a pager's end, a job's exception channel), by an entry of a queued message, or for a moment by a call or the
//! release list (INVARIANTS IF1, the holder inventory). Reference counting frees an object when its last reference goes; what it cannot free is a cycle,
//! and a cycle closes only through queues (a table is not an object). So an object that is garbage has **every** reference in queued messages: its
//! in-flight count (`Aux::infl`, moved in the same step as each handle) equals its count of references.
//!
//! **The pass is trial deletion** over those candidates, in slices, never restarted:
//! 1. *gather*: the shared list of cells whose in-flight count rose from zero is taken whole and merged with the pass's own list (cells whose count is
//!    zero again are dropped); each object whose references are all in flight is marked a candidate (`epoch | CAND`) with its trial count = its
//!    references.
//! 2. *subtract*: for each candidate, each queued entry that names a candidate takes one from that candidate's count.
//! 3. *roots*: a candidate whose count is still above zero has a reference from outside the candidates' queues: it is made live and pushed.
//! 4. *flood*: what a live object's queue names that is a candidate is made live and pushed, until the stack is empty, no barrier is under way
//!    (`Shared::barriers_quiet`), and the pass's own list of objects to follow is empty: the decision.
//! 5. *free*: every candidate still marked is unreachable (it has no reference from a table, a call or the release list, and none from a live
//!    object's queue), and is destroyed; what it held that is not a candidate is released (owed, T206).
//!
//! **The barrier** (`Shared::shade` during the pass): a reference made outside the queues to a candidate makes it live, with the push, before the
//! lock under which the reference was taken is let go. The one that matters is a read's take-out (`ipc::hot::entries_out`): it lowers the count
//! first, then shades, both under the channel's lock, so either the gather saw the lower count (not a candidate) or the barrier sees the candidate's
//! mark. A copy from a table needs none: its source reference existed at the gather (and then the object was no candidate) or was made since by a
//! take-out, whose barrier made it live (OD324 has the argument). Objects made during a pass are born live.
//!
//! **Locks.** The pass takes one object's lock at a time (its own, to read its count, its references or its queue, or to doom it) and never two
//! nested; the rest is atomics in the cells. Its state is this struct, which the kernel keeps under its own lock (class `Collector`, after `OBJ0`,
//! before `HT`), taken by the collector thread and by a creating call short of room. Freeing needs the registry's owner (`&mut Registry`: the
//! credits, the graveyard, the release list), under `OBJ0` until it goes.
//!
//! **No allocation.** Every list is a chain through the cells' own words (`Aux::ilink`, `Aux::glink`), so a pass cannot fail for want of memory.

use crate::object::{Link, Object, Registry, SweepStep, CAND, INFL_COUNT, LISTED, NIL};
use crate::sync::Ordering::SeqCst;

/// Where a pass is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Idle,
    Gather,
    Subtract,
    Roots,
    Flood,
    Free,
}

/// The in-flight collector's state (see the module comment): the pass's own list of cells with references in flight, kept from one pass to the
/// next, and where the running pass is.
pub struct Pass {
    /// The head of the pass's own list (through `Aux::ilink`): the cells it took from the shared list and found still in flight.
    own: u32,
    stage: Stage,
    /// The gather's inputs: what is left of the shared list taken at the start, and of the own list of the last pass.
    from_new: u32,
    from_old: u32,
    /// The own list being built by the gather.
    built: u32,
    /// The cursor of the subtract, roots and free stages in the own list.
    cur: u32,
    /// Live objects whose queues the flood has yet to follow (through `Aux::glink`).
    work: u32,
    /// The pass's epoch.
    epoch: u64,
    /// Candidates marked, and objects freed, by the running pass.
    cands: usize,
    freed: usize,
}

impl Default for Pass {
    fn default() -> Self {
        Pass::new()
    }
}

impl Pass {
    /// No pass, an empty list.
    pub const fn new() -> Pass {
        Pass {
            own: NIL,
            stage: Stage::Idle,
            from_new: NIL,
            from_old: NIL,
            built: NIL,
            cur: NIL,
            work: NIL,
            epoch: 0,
            cands: 0,
            freed: 0,
        }
    }

    /// Is a pass running?
    pub fn active(&self) -> bool {
        self.stage != Stage::Idle
    }

    /// Is the running pass flooding (its roots taken, the candidates not decided yet)? For the tests that put an operation at that point.
    pub fn flooding(&self) -> bool {
        self.stage == Stage::Flood
    }

    /// Is the running pass freeing its garbage? Meanwhile a candidate still to be freed keeps the in-flight count of the entries of those freed before it
    /// (its own count goes with it), so an audit of the counts waits for the end.
    pub fn freeing(&self) -> bool {
        self.stage == Stage::Free
    }

    /// The candidates the running (or last) pass marked.
    pub fn candidates(&self) -> usize {
        self.cands
    }

    /// Begin a pass (false when one of either kind runs): a new epoch and the phase that turns the barrier to this pass's; the shared list taken whole.
    pub fn begin<T: Object>(&mut self, reg: &mut crate::object::ObjsCx<'_, T>) -> bool {
        if self.active() || !reg.inflight_begin() {
            return false;
        }
        self.epoch = reg.sweep_epoch();
        self.from_new = reg.shared().take_listed();
        self.from_old = self.own;
        self.own = NIL;
        self.built = NIL;
        self.cur = NIL;
        self.work = NIL;
        self.cands = 0;
        self.freed = 0;
        self.stage = Stage::Gather;
        true
    }

    /// One slice of the running pass, of `budget` units (a cell looked at in a stage, an object followed: what the whole-graph sweep's marker counts, an
    /// object's queue read whole under its lock in one unit): `More`
    /// until the last slice, which says how many objects the pass freed. References an earlier slice left owed are paid first (T206), a bounded number.
    pub fn step<T: Object>(
        &mut self,
        reg: &mut crate::object::ObjsCx<'_, T>,
        budget: usize,
    ) -> SweepStep {
        if !self.active() {
            return SweepStep::Done(0);
        }
        reg.note_slice();
        if !reg.release_step(crate::object::RELEASE_UNITS) {
            return SweepStep::More;
        }
        let budget = budget.max(1);
        let mut units = 0usize;
        while units < budget {
            match self.stage {
                Stage::Idle => break,
                Stage::Gather => {
                    let Some(i) = self.next_gather(reg) else {
                        self.own = self.built;
                        self.cur = self.own;
                        self.stage = Stage::Subtract;
                        continue;
                    };
                    units = units.saturating_add(1);
                    self.gather(reg, i);
                }
                Stage::Subtract => {
                    let Some(i) = self.next_own(reg) else {
                        self.cur = self.own;
                        self.stage = Stage::Roots;
                        continue;
                    };
                    units = units.saturating_add(1);
                    self.subtract(reg, i);
                }
                Stage::Roots => {
                    let Some(i) = self.next_own(reg) else {
                        // (the flood begins with the next slice: a point the tests can put an operation at, its roots taken and nothing followed)
                        self.stage = Stage::Flood;
                        break;
                    };
                    units = units.saturating_add(1);
                    self.root(reg, i);
                }
                Stage::Flood => {
                    if self.work == NIL {
                        self.work = reg.shared().take_greys();
                    }
                    if self.work == NIL {
                        // (the decision: nothing to follow, nothing pushed, no barrier between its look and its push)
                        if !reg.shared().barriers_quiet() {
                            return SweepStep::More;
                        }
                        self.cur = self.own;
                        self.stage = Stage::Free;
                        continue;
                    }
                    let i = self.work;
                    self.work = reg.shared().link(i, Link::Grey);
                    units = units.saturating_add(1);
                    self.follow(reg, i);
                }
                Stage::Free => {
                    let Some(i) = self.next_own(reg) else {
                        // (a candidate made live since the decision, between two slices of the freeing, is on the barrier's stack: IF1's one way, a
                        // weak link made strong (a thread's or a process's own object put in the kernel's table), whose object holds no queue. The
                        // stack is followed and emptied before the pass ends, so the next pass finds none of this one's, and the freeing looks again;
                        // the doom skips it, its mark being live)
                        if !reg.shared().barriers_quiet() {
                            self.stage = Stage::Flood;
                            continue;
                        }
                        self.stage = Stage::Idle;
                        reg.inflight_end(self.freed);
                        return SweepStep::Done(self.freed);
                    };
                    units = units.saturating_add(1);
                    self.free_one(reg, i);
                }
            }
        }
        SweepStep::More
    }

    /// The freeing of cell `i`: doomed when it is still a candidate of this pass (its own function: `step`'s frame stays under the stack bound).
    #[inline(never)]
    fn free_one<T: Object>(&mut self, reg: &mut crate::object::ObjsCx<'_, T>, i: u32) {
        if reg.cells().mark(i) == self.epoch | CAND && reg.doom_candidate(i, self.epoch).is_some() {
            self.freed = self.freed.saturating_add(1);
        }
    }

    /// The next cell of the gather's inputs (the shared list's first, then the last pass's own list), taken off its list.
    fn next_gather<T: Object>(&mut self, reg: &Registry<T>) -> Option<u32> {
        let s = reg.shared();
        if self.from_new != NIL {
            let i = self.from_new;
            self.from_new = s.link(i, Link::Infl);
            return Some(i);
        }
        if self.from_old != NIL {
            let i = self.from_old;
            self.from_old = s.link(i, Link::Infl);
            return Some(i);
        }
        None
    }

    /// The next cell of the own list from the cursor.
    fn next_own<T: Object>(&mut self, reg: &Registry<T>) -> Option<u32> {
        if self.cur == NIL {
            return None;
        }
        let i = self.cur;
        self.cur = reg.shared().link(i, Link::Infl);
        Some(i)
    }

    /// The gather of cell `i` (this pass owns it: it is `LISTED` and on one of the inputs): kept on the own list while its count is above zero (else
    /// let go: its `LISTED` cleared, and taken back if a writer raised the count meanwhile and did not push it), and marked a candidate when every
    /// reference of its object is in flight.
    fn gather<T: Object>(&mut self, reg: &Registry<T>, i: u32) {
        let s = reg.shared();
        let keep = crate::object::aux_do(reg.cells().as_ref(), i, |a| {
            if a.infl.load(SeqCst) & INFL_COUNT != 0 {
                return true;
            }
            a.infl.fetch_and(!LISTED, SeqCst);
            // (a writer that raised the count after the clear either set LISTED itself, and pushed the cell, or finds it set by this take-back)
            a.infl.load(SeqCst) & INFL_COUNT != 0 && a.infl.fetch_or(LISTED, SeqCst) & LISTED == 0
        })
        .unwrap_or(false);
        if !keep {
            return;
        }
        s.set_link(i, Link::Infl, self.built);
        self.built = i;
        let epoch = self.epoch;
        let cells = reg.cells();
        // (under the object's lock: its count of references, and the in-flight count, which a take-out lowers before its barrier)
        let marked = reg
            .at(i, |slot| {
                slot.obj.as_ref()?;
                let refs = slot.refs();
                let infl =
                    crate::object::aux_do(cells.as_ref(), i, |a| a.infl.load(SeqCst) & INFL_COUNT)?;
                if infl == 0 || refs != infl {
                    return None;
                }
                let m = cells.mark(i);
                if m == epoch || m == epoch | CAND {
                    return None;
                }
                if !cells.cas_mark(i, m, epoch | CAND) {
                    return None;
                }
                reg.shared().mark_replaced(m);
                crate::object::aux_do(cells.as_ref(), i, |a| a.gc.store(refs, SeqCst));
                Some(())
            })
            .flatten();
        if marked.is_some() {
            self.cands = self.cands.saturating_add(1);
        }
    }

    /// Is `r` (an id from a queue) a live candidate of this pass now?
    fn is_cand<T: Object>(reg: &Registry<T>, r: crate::object::ObjId, cand: u64) -> bool {
        reg.cells().published(r.index()) == Some(r.gen()) && reg.cells().mark(r.index()) == cand
    }

    /// The subtract of cell `i`: if it holds a candidate, each entry of its queue that names a candidate takes one from that candidate's trial count.
    fn subtract<T: Object>(&mut self, reg: &Registry<T>, i: u32) {
        let cand = self.epoch | CAND;
        if reg.cells().mark(i) != cand {
            return;
        }
        let cells = reg.cells();
        reg.at(i, |slot| {
            let Some(o) = slot.obj.as_ref() else { return };
            o.held(&mut |r| {
                if Self::is_cand(reg, r, cand) {
                    crate::object::aux_do(cells.as_ref(), r.index(), |a| {
                        let g = a.gc.load(SeqCst);
                        a.gc.store(g.saturating_sub(1), SeqCst);
                    });
                }
            });
        });
    }

    /// The roots stage for cell `i`: a candidate with a reference from outside the candidates' queues is made live and pushed.
    fn root<T: Object>(&mut self, reg: &Registry<T>, i: u32) {
        let cand = self.epoch | CAND;
        if reg.cells().mark(i) != cand {
            return;
        }
        let gc = crate::object::aux_do(reg.cells().as_ref(), i, |a| a.gc.load(SeqCst)).unwrap_or(0);
        if gc > 0 && reg.cells().cas_mark(i, cand, self.epoch) {
            self.push(reg, i);
        }
    }

    /// Push `i` (made live by this pass's compare-and-swap) on the pass's list of objects to follow.
    fn push<T: Object>(&mut self, reg: &Registry<T>, i: u32) {
        reg.shared().set_link(i, Link::Grey, self.work);
        self.work = i;
    }

    /// The flood from live object `i`: each candidate its queue names is made live and pushed.
    fn follow<T: Object>(&mut self, reg: &Registry<T>, i: u32) {
        let cand = self.epoch | CAND;
        let epoch = self.epoch;
        let cells = reg.cells();
        let mut found: u32 = NIL;
        reg.at(i, |slot| {
            let Some(o) = slot.obj.as_ref() else { return };
            o.held(&mut |r| {
                if Self::is_cand(reg, r, cand) && cells.cas_mark(r.index(), cand, epoch) {
                    // (the swap's winner pushes: a chain through `glink`, joined to the work list below)
                    reg.shared().set_link(r.index(), Link::Grey, found);
                    found = r.index();
                }
            });
        });
        while found != NIL {
            let next = reg.shared().link(found, Link::Grey);
            self.push(reg, found);
            found = next;
        }
    }
}
