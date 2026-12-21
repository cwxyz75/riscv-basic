//! The jobs' side of STR6 (OD394): the count of dirty file pages each job pays for, where they are, and the stack of levels owed a wake (`crate::dirty` is the protocol; this is its state in the
//! job tree). All of it is read with no lock and written with atomics, except the lists, which are under the job lock (class `JOB`, one at a time, never two):
//!
//! * **The count** (`Level::paid`): [`Jobs::dirty_add`] and [`Jobs::dirty_sub`] move it on the payer and **each ancestor** (a walk of the chain, at most `JOB_DEPTH_MAX` atomics; a step of up to 64
//!   pages is one call). Not stocked.
//! * **Where**: [`Jobs::dirty_attach`] makes the job's entry for a VMO (one per (VMO, payer), by the VMO's uid) before the first page is recorded, **the only step that can refuse** (NO_MEMORY, nothing
//!   changed); the entry goes with the last page. [`Jobs::dirty_pick`] looks for a VMO to ask: the level's own entries first, else the children whose count is above 0 (the children of a
//!   job are read under its lock, a lock at a time; only a waiting writer does this, so no credit or charge takes a job's lock but the payer's own).
//! * **The wake**: a credit calls [`crate::dirty::Level::credited`] at each level it lowers; a level with a writer waiting goes on the stack of levels owed a wake ([`Jobs::dirty_wake_push`], one
//!   compare-and-swap), and [`Jobs::dirty_wake_pop`] takes the next. The kernel's memory worker pops, wakes the writers with the family's lock let go, and calls again.

use super::*;
use crate::dirty::Level;

/// The job-lock takes one search for a VMO to ask may make.
pub const DIRTY_SEARCH_STEPS: u32 = 1 << 16;

/// A VMO a writer's search has set aside, and, when the VMO had **ended** when it was asked (BAD_HANDLE), the job whose entry the writer picked: **one word** (KT13: the wait's frame is on the kernel's
/// deepest chain). The VMO's uid is in the low [`Aside::UID_BITS`] bits (a uid is a counter from 1: 2^35 VMOs are not made in a boot, and a uid beyond that is refused by [`Aside::new`]), the
/// job's slot index plus one in the rest (0: not ended).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Aside(u64);

impl Aside {
    /// Bits of the uid.
    pub const UID_BITS: u32 = 35;
    const UID_MASK: u64 = (1 << Self::UID_BITS) - 1;

    /// A VMO set aside (`ended`: the job whose entry it was, if the VMO had ended). `None`: the uid does not fit.
    pub fn new(uid: u64, ended: Option<JobId>) -> Option<Aside> {
        if uid > Self::UID_MASK {
            return None;
        }
        let job = ended.map_or(0, |j| u64::from(j.index()).saturating_add(1));
        Some(Aside(uid | (job << Self::UID_BITS)))
    }

    /// The VMO's uid.
    pub fn uid(self) -> u64 {
        self.0 & Self::UID_MASK
    }

    /// The slot index of the job whose entry the writer picked, if the VMO had ended.
    pub fn ended_job(self) -> Option<u32> {
        u32::try_from(self.0 >> Self::UID_BITS)
            .ok()
            .and_then(|j| j.checked_sub(1))
    }
}

/// What a search of a level's subtree for a VMO to ask found (`Jobs::dirty_search`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Search {
    /// A VMO (its place and uid) and the job whose entry it is.
    Found(u64, u64, JobId),
    /// Nothing that is not set aside: the whole subtree was looked at.
    None,
    /// The walk met its step bound before it had looked at the whole subtree.
    Capped,
}

impl Jobs {
    fn level(&self, i: u32) -> Option<&Level> {
        self.0.dir.slot(i).map(|s| &s.hot.lvl)
    }

    /// The count of dirty pages of pager's files that job `id` and the jobs below it pay for (0 for a job that is not there). One load.
    pub fn dirty_paid(&self, id: JobId) -> u64 {
        self.level(id.index()).map_or(0, Level::count)
    }

    /// Writers waiting at job `id`'s level now (a test's and a report's look).
    pub fn dirty_waiting(&self, id: JobId) -> u32 {
        self.level(id.index())
            .map_or(0, |l| l.waiting.load(Ordering::SeqCst))
    }

    /// Make job `id`'s entry for the VMO `uid` (placed at `place`) if it has none, so that the pages recorded for it afterwards need nothing allocated. `NoCommit` (NO_MEMORY) when the kernel has no room
    /// for the entry; nothing changed then. One hold of the job's lock.
    pub fn dirty_attach(&self, id: JobId, uid: u64, place: u64) -> Result<(), JobError> {
        self.locked(id, |b| {
            if b.dirty_vmos.contains_key(&uid) {
                return Ok(());
            }
            b.dirty_vmos
                .try_insert(uid, (place, 0))
                .map(|_| ())
                .map_err(|_| JobError::NoCommit)
        })
        .unwrap_or(Err(JobError::NoSuchJob))
    }

    /// Take back an entry `dirty_attach` made that no page was recorded for (the write was refused after it).
    pub fn dirty_detach(&self, id: JobId, uid: u64) {
        let _ = self.locked(id, |b| {
            if b.dirty_vmos.get(&uid).is_some_and(|e| e.1 == 0) {
                b.dirty_vmos.remove(&uid);
            }
        });
    }

    /// `n` pages of VMO `uid` are recorded as paid for by job `id` (its entry was made by `dirty_attach`): its count and each ancestor's rise.
    pub fn dirty_add(&self, id: JobId, uid: u64, n: u64) {
        if n == 0 {
            return;
        }
        let _ = self.locked(id, |b| {
            if let Some(e) = b.dirty_vmos.get_mut(&uid) {
                e.1 = e.1.saturating_add(n);
            } else {
                debug_assert!(false, "pages recorded for a VMO with no entry");
            }
        });
        let mut cur = Some(id.index());
        while let Some(c) = cur {
            let Some(l) = self.level(c) else { break };
            l.paid.fetch_add(n, Ordering::SeqCst);
            cur = self.0.heads.parent(JobId(c)).map(JobId::index);
        }
    }

    /// `n` pages of VMO `uid` that job `id` paid for are gone from its count (written back and given back, cut away, dropped, or the VMO went): the count of the job and of each ancestor
    /// falls, its entry goes with its last page, and each level that has a writer waiting is owed a wake (a count that reaches 0 wakes them all). Called after the ledger's credit, with the
    /// family's lock held: the wake itself is the memory worker's (`dirty_wake_pop`). **The use of the job the page held is given back after this** (the job is alive here).
    pub fn dirty_sub(&self, id: JobId, uid: u64, n: u64) {
        self.dirty_sub_to(id, uid, n, None);
    }

    /// [`Jobs::dirty_sub`] for pages whose charge **moved to job `to`** (a repay to the VMO's job, a move to another writer): the count falls all the way up, but the levels at and above the common
    /// ancestor of the two jobs are not credited (no room came back there: nothing of theirs is woken for it).
    pub fn dirty_sub_to(&self, id: JobId, uid: u64, n: u64, to: Option<JobId>) {
        self.dirty_sub_core(id, uid, n, (to, false));
    }

    /// [`Jobs::dirty_sub`] for the pages of a VMO that **ends** (its drain): every writer linked at each level is owed a wake, not as many as pages came back, because a writer that picked this VMO
    /// and was ended by its end (BAD_HANDLE) sleeps for this credit alone, and a first-come-first-served wake of fewer might pass it by.
    pub fn dirty_sub_ending(&self, id: JobId, uid: u64, n: u64) {
        self.dirty_sub_core(id, uid, n, (None, true));
    }

    fn dirty_sub_core(&self, id: JobId, uid: u64, n: u64, (to, all): (Option<JobId>, bool)) {
        if n == 0 {
            return;
        }
        let stop = to.and_then(|t| self.0.ledger.common_ancestor_of(id, t));
        let mut credit = true;
        let removed = self
            .locked(id, |b| {
                if let Some(e) = b.dirty_vmos.get_mut(&uid) {
                    e.1 = e.1.saturating_sub(n);
                    if e.1 == 0 {
                        b.dirty_vmos.remove(&uid);
                        return true;
                    }
                }
                false
            })
            .unwrap_or(false);
        // (an ending credit owes everyone a wake **only where it removes the (VMO, payer) entry**: that removal is exactly the event a writer that picked the entry and found the VMO ended sleeps for, and it
        // happens once per entry, in whichever slice of the drain takes the payer's last page)
        let all = all && removed;
        let mut cur = Some(id.index());
        while let Some(c) = cur {
            let Some(l) = self.level(c) else { break };
            let old = l.paid.fetch_sub(n, Ordering::SeqCst);
            debug_assert!(old >= n, "a count of dirty pages falls below 0");
            let now = old.saturating_sub(n);
            // (STR6 review: the levels at and above the common ancestor of a transfer's two jobs have no room more: they are not credited)
            if credit && Some(c) == stop {
                credit = false;
            }
            // (a count that reaches 0 wakes every writer even where no room came: none has a page left to wait for, and each finds QUOTA at its next look)
            if (credit || now == 0 || all)
                && l.credited(if credit { n } else { 0 }, now == 0 || all)
            {
                self.dirty_wake_push(c);
            }
            cur = self.0.heads.parent(JobId(c)).map(JobId::index);
        }
    }

    /// A VMO (its place and uid) that holds dirty pages that job `id` or a job below it pays for, not one of `skip`: the level's own first entry, else the first such VMO among the children whose count
    /// is above 0, depth first, a job's lock at a time (the children are read under their parent's lock; the level is left before the next is taken). `None` when the search finds none (the count
    /// may be above 0 for the moment a page is being recorded, or all that is left is in the VMOs of `skip`).
    pub fn dirty_pick(&self, id: JobId, skip: &[u64]) -> Option<(u64, u64)> {
        match self.dirty_walk(id, &|u| skip.contains(&u), DIRTY_SEARCH_STEPS) {
            Search::Found(place, uid, _) => Some((place, uid)),
            Search::None | Search::Capped => None,
        }
    }

    /// [`Jobs::dirty_pick`] over the VMOs a writer has set aside ([`Aside`]), that says **why** it found none: the subtree holds nothing to ask (`None`), or the walk met `max_steps` job-lock takes
    /// first (`Capped`: the writer never looked at the rest) , and which job's entry it found.
    pub fn dirty_search(&self, id: JobId, skip: &[Aside], max_steps: u32) -> Search {
        self.dirty_walk(id, &|u| skip.iter().any(|a| a.uid() == u), max_steps)
    }

    /// Is the entry of any set-aside VMO that had **ended** still its payer's (one lock take each, no walk)? A writer with no VMO left to ask sleeps only if so: the removal of that entry, in a step of
    /// the VMO's drain, wakes it.
    pub fn any_entry_held(&self, aside: &[Aside]) -> bool {
        aside.iter().any(|a| {
            a.ended_job()
                .is_some_and(|j| self.dirty_entry_held_at(j, a.uid()))
        })
    }

    /// Does job `id` still hold an entry with pages for VMO `uid` (one lock take)? A writer that asked a VMO that ended checks the entry it picked before it sleeps for its removal: the VMO's uid is dead,
    /// so a job index that was reused cannot hold it.
    pub fn dirty_entry_held(&self, id: JobId, uid: u64) -> bool {
        self.dirty_entry_held_at(id.index(), uid)
    }

    /// [`Jobs::dirty_entry_held`] for the job's slot index.
    pub fn dirty_entry_held_at(&self, index: u32, uid: u64) -> bool {
        self.locked(JobId(index), |b| {
            b.dirty_vmos.get(&uid).is_some_and(|e| e.1 > 0)
        })
        .unwrap_or(false)
    }

    fn dirty_walk(&self, id: JobId, skip: &dyn Fn(u64) -> bool, max_steps: u32) -> Search {
        enum Step {
            Found(u64, u64, u32),
            Child(u32),
            Done,
        }
        // (the job, the next child slot to look at, the job's own entries looked at)
        let mut stack = [(u32::MAX, 0u32, false); JOB_DEPTH_MAX as usize + 2];
        stack[0] = (id.index(), 0, false);
        let mut sp = 1usize;
        let mut steps = 0u32;
        while sp > 0 {
            steps = steps.saturating_add(1);
            if steps > max_steps {
                return Search::Capped;
            }
            let Some(&(node, from, looked)) = stack.get(sp.saturating_sub(1)) else {
                return Search::None;
            };
            let step = self.locked(JobId(node), |b| {
                if !looked {
                    if let Some((uid, e)) = b.dirty_vmos.iter().find(|(u, e)| e.1 > 0 && !skip(**u))
                    {
                        return Step::Found(e.0, *uid, node);
                    }
                }
                let mut f = from;
                while let Some(&c) = b.children.range(f..).next() {
                    if self.level(c).is_some_and(|l| l.count() > 0) {
                        return Step::Child(c);
                    }
                    match c.checked_add(1) {
                        Some(n) => f = n,
                        None => break,
                    }
                }
                Step::Done
            });
            match step {
                Some(Step::Found(place, uid, job)) => return Search::Found(place, uid, JobId(job)),
                Some(Step::Child(c)) => {
                    if let Some(top) = stack.get_mut(sp.saturating_sub(1)) {
                        *top = (node, c.saturating_add(1), true);
                    }
                    if let Some(slot) = stack.get_mut(sp) {
                        *slot = (c, 0, false);
                        sp = sp.saturating_add(1);
                    }
                }
                Some(Step::Done) | None => sp = sp.saturating_sub(1),
            }
        }
        Search::None
    }

    /// Run `f` on job `id`'s level and the head of its list of waiting writers, **under the job's lock** (the kernel turns the head into a list of `DirtyWaiter` nodes; nothing else is taken).
    /// `None` for a job that is not there.
    pub fn dirty_with<R>(
        &self,
        id: JobId,
        f: impl FnOnce(&Level, &mut crate::pager::WaitHead) -> R,
    ) -> Option<R> {
        let l = self.level(id.index())?;
        self.locked(id, |b| f(l, &mut b.dirty_waiters))
    }

    /// Level `i` has writers waiting and pages owed: it goes on the stack of levels owed a wake, once at a time. One compare-and-swap, any hart, any lock held.
    fn dirty_wake_push(&self, i: u32) {
        let Some(h) = self.hot(JobId(i)) else { return };
        if h.dqueued.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut top = self.0.dwake.load(Ordering::Relaxed);
        loop {
            h.dwake_next.store(top as u32, Ordering::Relaxed);
            let new = (top & !u64::from(u32::MAX)) | u64::from(i);
            match self
                .0
                .dwake
                .compare_exchange_weak(top, new, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => {
                    crate::dirty::note_owed();
                    return;
                }
                Err(now) => top = now,
            }
        }
    }

    /// The next level owed a wake, taken off the stack (the caller wakes its writers with [`Level::wake`] under [`Jobs::dirty_with`] and calls again until `None`). Any number of consumers at once.
    pub fn dirty_wake_pop(&self) -> Option<JobId> {
        let mut top = self.0.dwake.load(Ordering::Acquire);
        loop {
            let first = top as u32;
            if first == UNLINK_NIL {
                return None;
            }
            let h = self.hot(JobId(first))?;
            let next = h.dwake_next.load(Ordering::Relaxed);
            let new = ((top >> 32).wrapping_add(1) << 32) | u64::from(next);
            match self
                .0
                .dwake
                .compare_exchange_weak(top, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    // (cleared after the pop: a credit that comes after this pushes the level again, and the wake that follows sees what it added)
                    h.dqueued.store(false, Ordering::SeqCst);
                    return Some(JobId(first));
                }
                Err(now) => top = now,
            }
        }
    }

    /// A wake that nobody used (a writer woken that found its room taken by its own look, or was stopped) is passed on: one page is credited again at job `id`'s level, and the level is owed a wake if a
    /// writer is waiting. The caller then wakes the owed levels (`dirty_wake_pop`).
    pub fn dirty_pass_on(&self, id: JobId) {
        if self.level(id.index()).is_some_and(|l| l.credited(1, false)) {
            self.dirty_wake_push(id.index());
        }
    }

    /// Is a level owed a wake? One load: the kernel's section end asks it to leave the wake to the memory worker.
    pub fn dirty_wake_pending(&self) -> bool {
        self.0.dwake.load(Ordering::Acquire) as u32 != UNLINK_NIL
    }

    /// The VMO uids job `id` has an entry for, and their pages (a test's and a leak check's copy).
    pub fn dirty_entries(&self, id: JobId) -> Vec<(u64, u64)> {
        self.locked(id, |b| {
            b.dirty_vmos.iter().map(|(k, e)| (*k, e.1)).collect()
        })
        .unwrap_or_default()
    }
}
