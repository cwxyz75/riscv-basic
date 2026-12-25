//! The whole-graph sweep (MM10, KERNEL-V1-SPEC 4.6; the reference model OSP6 keeps, run for a leaked reference and by the test kernels' audit): mark everything
//! reachable from the roots, then free the rest, in slices.
//!
//! **The sweep's state is the collector's alone** (ORG3, OD316 exception 2): the marker's work list, its two cursors, its scratch, the count it freed, whether the
//! roots are still being shaded, whether a reference could not be followed, and the cursor of the walk of the processes' tables ([`Sweep::root_next`],
//! [`Sweep::root_slot`], U17) with the grace period the walk waits for. The kernel keeps all of it under its collector lock; a host world keeps one beside its
//! registry. The sweep runs over a [`Cx`] of shared references: **no owner of the registry**.
//!
//! **The barrier is one thing.** A reference made outside the queues while a sweep runs is shaded through [`Shared::shade`]: the cell's mark word goes to
//! `epoch | GREY` by compare-and-swap, counted in `greys`. Nobody but the marker pushes on the work list. The marker finds the greys with [`Sweep::step`]'s
//! scan (`next_grey`), blackens each with a swap (`blacken`) and follows it. What the marker itself reaches (the roots it is given, the references it follows)
//! it marks black and pushes (`mark`), with no grey step: the grey scan is for the barrier's. The mark word is the only state the two share, written by
//! compare-and-swap or swap, so there is no pair (P21: closed (b)).
//!
//! **Memory.** The work list grows by doubling under the collector's lock (an allocation in a background thread's own state); a growth that fails sets
//! `incomplete`, as a reference that cannot be followed for want of room does (T177): the sweep then frees nothing and ends unfinished.

use crate::chunkvec::ChunkVec;
use crate::object::{at_in, Cx, ObjId, Object, Phase, Shared, SweepStep, RELEASE_UNITS};
use falloc::Reserved;

/// The whole-graph sweep's state (see the module).
pub struct Sweep {
    /// Marked objects whose references have not been followed yet (the worklist of the marking phase).
    work: ChunkVec<ObjId>,
    /// Where the freeing phase is up to in the slot table.
    cursor: usize,
    /// Where the marker's search for grey slots is up to (`next_grey`).
    grey_cursor: usize,
    /// Scratch for the references of the object being scanned (kept between calls: a slice allocates only when an object holds more than before).
    scan: ChunkVec<ObjId>,
    /// The object whose queue the marker is partway through, and where its next slice resumes (IPK4: a queue is followed in slices, `Object::held_slice`).
    resume: Option<(ObjId, u64)>,
    /// Objects the current sweep has freed so far.
    swept: usize,
    /// The roots of the running sweep are still being shaded by the caller, a slice at a time ([`Sweep::begin_pending`]): nothing is freed until it says done.
    roots_pending: bool,
    /// A reference of a live object could not be followed for lack of memory (T177): the running sweep must free nothing.
    incomplete: bool,
    /// The slices run since the state was made.
    slices: u64,
    /// The process the roots' walk is at (U17: the processes with an id at or above this are yet to be shaded, in id order; the kernel's own table last, as `u64::MAX`).
    /// A cursor by process id (ids are never reused), so it costs nothing in memory whatever the number of processes.
    pub root_next: u64,
    /// The slot of that process's table (or of the kernel's) the walk has reached.
    pub root_slot: usize,
    /// KLIM1: where the walk of the job heads (the job objects the ledger's structure holds, the last roots) has reached, a slot at a time like the tables;
    /// `None` until the kernel's own table is done.
    pub root_heads: Option<u32>,
    /// SW1: the grace period the running sweep's start began (`klock::kdomain::grace_begin`, whose value is the caller's), until it has ended: the roots are read
    /// only after it.
    pub grace: Option<Option<u64>>,
}

impl Default for Sweep {
    fn default() -> Self {
        Sweep::new()
    }
}

impl Sweep {
    /// No sweep.
    pub const fn new() -> Sweep {
        Sweep {
            work: ChunkVec::new(),
            cursor: 0,
            grey_cursor: 0,
            scan: ChunkVec::new(),
            resume: None,
            swept: 0,
            roots_pending: false,
            incomplete: false,
            slices: 0,
            root_next: 0,
            root_slot: 0,
            root_heads: None,
            grace: None,
        }
    }

    /// The slices run since the state was made.
    pub fn slice_count(&self) -> u64 {
        self.slices
    }

    /// Start a sweep in slices (MM10, KERNEL-V1-SPEC 4.6): mark `roots` (the objects of every handle table) and return true, or false if a sweep or a pass is
    /// already running. Then call [`Sweep::step`] until it says `Done`. **While a sweep runs, every new handle to an object must be shaded**
    /// (`HandleTable::insert` does it, which is why it takes the barrier): a handle moved out of a queued message into a table would otherwise hide its object
    /// from the marker, which may already have passed the message's channel.
    pub fn begin<T: Object>(&mut self, sh: &Shared<T>, roots: &[ObjId]) -> bool {
        if sh.phase() != Phase::Idle {
            return false;
        }
        sh.epoch_next();
        // (KSC6: whatever asked for a pass before this moment is covered by it: the garbage it wanted gone was made by drops this pass has seen)
        sh.pass_begins();
        sh.set_phase(Phase::Marking);
        self.work.clear();
        self.resume = None;
        self.incomplete = false;
        self.cursor = 0;
        self.swept = 0;
        for &r in roots {
            self.mark(sh, r);
        }
        true
    }

    /// Start a sweep whose roots the caller shades itself ([`Sweep::shade_root`] for each object of a table, in as many slices as it likes, T206), and then
    /// [`Sweep::roots_done`]: until then `step` marks but frees nothing. The barrier holds from this call on, so a handle made or moved while the scan runs is a
    /// root already; a table that is closed meanwhile has nothing left to shade. Returns false if a sweep runs.
    pub fn begin_pending<T: Object>(&mut self, sh: &Shared<T>) -> bool {
        if !self.begin(sh, &[]) {
            return false;
        }
        self.roots_pending = true;
        true
    }

    /// Are the roots of the running sweep still being shaded?
    pub fn roots_are_pending(&self) -> bool {
        self.roots_pending
    }

    /// Every root has been shaded: the sweep may free what is unmarked.
    pub fn roots_done(&mut self) {
        self.roots_pending = false;
    }

    /// Shade a root the walk of the tables found (the marker's own mark: black, on the work list).
    pub fn shade_root<T: Object>(&mut self, sh: &Shared<T>, id: ObjId) {
        self.mark(sh, id);
    }

    /// Put `id` on the work list. A growth that fails leaves the sweep incomplete (T177: a reference not followed frees nothing).
    fn push_work(&mut self, id: ObjId) {
        if self.work.len() >= self.work.capacity() && self.work.try_reserve(1).is_err() {
            self.incomplete = true;
            return;
        }
        self.work.try_push(id).reserved();
    }

    /// The marker marks `id` reached, if a sweep runs and it is not marked yet, and puts it on its work list (its references are followed in a later slice).
    /// What a barrier made grey is blackened here and followed from the list rather than found by the scan. A no-op when no sweep runs, or `id` is not live.
    #[inline(never)]
    fn mark<T: Object>(&mut self, sh: &Shared<T>, id: ObjId) {
        match sh.phase() {
            Phase::Marking | Phase::Freeing => {}
            _ => return,
        }
        let epoch = sh.epoch();
        // (the mark is a word of the cell, outside the slot's lock: a mark takes no lock, OSP4)
        let cells = sh.cells();
        if cells.published(id.index()) != Some(id.gen()) {
            return;
        }
        let m = cells.mark(id.index());
        if m == epoch {
            return;
        }
        if m == epoch | crate::object::GREY {
            if sh.blacken(id.index(), epoch) {
                self.push_work(id);
            }
            return;
        }
        // (the swap takes the mark whatever it was: a barrier that greyed it between the look and here is replaced, and counted out)
        sh.set_mark(id.index(), epoch);
        self.push_work(id);
    }

    /// One slice of the sweep: follow the references of up to `budget` marked objects, or (once everything reachable is marked) free the
    /// unmarked objects among the next `budget` slots. Between slices anything may happen to the object graph as long as new handles are
    /// shaded and nothing is unmarked. `More` until the last slice, which says how many objects the whole sweep freed.
    pub fn step<T: Object>(&mut self, cx: &mut Cx<'_, T>, budget: usize) -> SweepStep {
        let sh = cx.shared();
        // (OSP6: an in-flight collector's pass is not this sweep's to step)
        if matches!(sh.phase(), Phase::Idle | Phase::Inflight) {
            return SweepStep::Done(0);
        }
        self.slices = self.slices.wrapping_add(1);
        // (KSC6's negative control: a pass that starts over whenever the graph changed. Under churn that never stops, it never ends: condition 2 of the design note)
        #[cfg(feature = "fault-collect-restart")]
        if sh.restart_due.swap(false, crate::sync::Ordering::SeqCst) {
            sh.epoch_next();
            self.work.clear();
            self.resume = None;
            self.incomplete = false;
            self.cursor = 0;
            self.swept = 0;
            sh.set_phase(Phase::Marking);
            self.roots_pending = true;
            return SweepStep::More;
        }
        // marking (also after a shade that reached a white object while freeing: its references must be followed before anything is freed)
        let left = self.mark_some(cx, budget);
        let sh = cx.shared();
        if !self.work.is_empty() || self.resume.is_some() || self.roots_pending || sh.greys() > 0 {
            return SweepStep::More;
        }
        if self.incomplete {
            // (T177: a reference could not be followed, so an unmarked object may be reachable: free nothing, and sweep again later)
            self.incomplete = false;
            sh.set_phase(Phase::Idle);
            self.swept = 0;
            sh.pass_unfinished();
            return SweepStep::Done(0);
        }
        sh.set_phase(Phase::Freeing);
        // freeing
        self.free_some(cx, left);
        cx.release_step(RELEASE_UNITS);
        let sh = cx.shared();
        if self.cursor < sh.cells().len() {
            return SweepStep::More;
        }
        sh.reset_threshold();
        sh.set_phase(Phase::Idle);
        sh.pass_ended(self.swept);
        SweepStep::Done(self.swept)
    }

    /// Destroy every object that is not reachable from `roots` by following held references, and return how many that was. This is how cycles are reclaimed.
    /// `roots` must list every object that something outside the registry (a handle table) still refers to: **an omitted root is destroyed even though a handle
    /// to it exists** (the handle then fails with BAD_HANDLE, never with a wrong object). Runs the whole sweep at once (the slices of `begin` and `step`, back to
    /// back).
    pub fn sweep<T: Object>(&mut self, cx: &mut Cx<'_, T>, roots: &[ObjId]) -> usize {
        // (a sweep already running was started with an older set of roots: finish it, then sweep again with these; an in-flight collector's pass, OSP6,
        // is its owner's to finish: no sweep runs beside it)
        while matches!(cx.shared().phase(), Phase::Marking | Phase::Freeing) {
            self.step(cx, usize::MAX);
        }
        if !self.begin(cx.shared(), roots) {
            return 0;
        }
        loop {
            if let SweepStep::Done(n) = self.step(cx, usize::MAX) {
                return n;
            }
        }
    }

    /// The mark half of `step`: follow what the objects on the work list hold, up to `budget` of them. The budget left (each half a frame of its own: KT13).
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        clippy::expect_used
    )] // INVARIANT: ids come from the registry's own slot table and index it
    fn mark_some<T: Object>(&mut self, cx: &Cx<'_, T>, budget: usize) -> usize {
        let sh = cx.shared();
        let mut left = budget;
        while left > 0 {
            // (an object whose queue is partway through goes on first)
            let (id, from) = match self.resume.take() {
                Some((id, at)) => (id, Some(at)),
                None => match self.work.pop().or_else(|| self.next_grey(sh, &mut left)) {
                    Some(id) => (id, None),
                    None => break,
                },
            };
            left -= 1;
            if sh.cells().published(id.index()) != Some(id.gen()) {
                continue;
            }
            self.scan.clear();
            // (a slice's worth of room before the object's lock is taken: the capacity stays across slices)
            if !self.reserve_slice() {
                self.incomplete = true;
                continue;
            }
            // (the room first: an object that holds more references than the buffer has room for cannot be followed under memory pressure, and
            // an incomplete mark frees nothing; the references are read under the object's lock, one slice of them: a queue is not read whole)
            let (followed, looked, next) = Self::read_slice(sh, id, from, &mut self.scan);
            sh.held_visits_add(looked as u64);
            if !followed {
                self.incomplete = true;
                continue;
            }
            if let Some(at) = next {
                self.resume = Some((id, at));
            }
            for k in 0..self.scan.len() {
                if let Some(&r) = self.scan.get(k) {
                    self.mark(sh, r);
                }
            }
        }
        left
    }

    /// Room in the buffer for a slice's references (a frame of its own: KT13).
    #[inline(never)]
    fn reserve_slice(&mut self) -> bool {
        self.scan
            .try_reserve(crate::object::HELD_SLICE_REFS + abi::limits::MAX_MSG_HANDLES)
            .is_ok()
    }

    /// One slice of the references held by the object `id` (from `from`, if its queue is partway through), pushed on `refs` under the object's lock: whether all
    /// of them fit, the messages looked at, and where the next slice goes on (a frame of its own: KT13).
    #[inline(never)]
    fn read_slice<T: Object>(
        sh: &Shared<T>,
        id: ObjId,
        from: Option<u64>,
        refs: &mut ChunkVec<ObjId>,
    ) -> (bool, usize, Option<u64>) {
        let (mut looked, mut next) = (0usize, None);
        let mut room = true;
        let followed = at_in(sh.cells(), id.index(), |s| {
            if s.gen != id.gen() {
                return None;
            }
            s.obj.as_mut().map(|obj| {
                // (the most the slice gives: the room is made, the buffer's capacity being kept from slice to slice (`mark_some` reserved a slice's worth before the lock),
                // so a push never fails; only a first slice with more staged replies than that grows the buffer here)
                if refs.try_reserve(obj.held_slice_count(from)).is_err() {
                    return false;
                }
                (looked, next) = obj.held_slice(from, &mut |r| {
                    room &= refs.try_push(r).is_ok();
                });
                room
            })
        })
        .flatten()
        .unwrap_or(true);
        (followed, looked, next)
    }

    /// The next grey slot (shaded through [`Shared::shade`]), blackened, found from where the last search ended; each slot looked at costs a unit of
    /// `left`. None when there are no greys or the budget ran out first.
    fn next_grey<T: Object>(&mut self, sh: &Shared<T>, left: &mut usize) -> Option<ObjId> {
        let epoch = sh.epoch();
        let len = sh.cells().len();
        let mut lap = 0usize;
        // (at most one lap of the cells per call: a grey being shaded on another hart is counted before it is marked, and found by a later call)
        while *left > 0 && sh.greys() > 0 && lap < len {
            lap = lap.saturating_add(1);
            if self.grey_cursor >= len {
                self.grey_cursor = 0;
            }
            let i = self.grey_cursor as u32;
            self.grey_cursor = self.grey_cursor.saturating_add(1);
            *left = left.saturating_sub(1);
            if sh.blacken(i, epoch) {
                if let Some(gen) = sh.cells().published(i) {
                    *left = left.saturating_add(1); // (the unit is paid by the object's own follow)
                    return Some(ObjId::from_parts(i, gen));
                }
            }
        }
        None
    }

    /// The first slot from `from` (below `end`) that holds an object the sweep of `epoch` has not reached (a frame of its own: KT13).
    #[inline(never)]
    fn next_white<T: Object>(sh: &Shared<T>, from: usize, end: usize, epoch: u64) -> Option<usize> {
        (from..end).find(|&i| {
            let i = i as u32;
            sh.cells().published(i).is_some() && !sh.reached(i, epoch)
        })
    }

    /// The freeing half of `step`: doom the unmarked objects from the cursor on, up to `left` slots. Each doomed object's destruction begins on the dying
    /// list (ORG1: its peer told at once, the references it held paid by the list, so nothing here needs room and the sweep is never abandoned for want of
    /// memory).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the cursor is below the slot count when used
    fn free_some<T: Object>(&mut self, cx: &mut Cx<'_, T>, left: usize) {
        let end = cx
            .shared()
            .cells()
            .len()
            .min(self.cursor.saturating_add(left));
        let epoch = cx.shared().epoch();
        let mut index = self.cursor;
        while index < end {
            // (the next unmarked object, found a block at a time from where the last one was: a sweep passes every slot, and an index's
            // arithmetic per slot made the pass of a large registry several times a slice's, KT5)
            // (the published words, read with no lock: a slot is looked at under its lock only when it is to be doomed)
            let Some(next) = Self::next_white(cx.shared(), index, end, epoch) else {
                break;
            };
            index = next;
            self.swept += 1;
            cx.doom_slot(index as u32);
            index += 1;
        }
        self.cursor = end;
    }
}
