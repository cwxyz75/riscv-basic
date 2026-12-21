//! The jobs' side of STR6 (OD394): the count of dirty file pages each job pays for, where they are, and the stack of levels owed a wake (`crate::dirty` is the protocol; this is its state in the
//! job tree). All of it is read with no lock and written with atomics, except the lists, which are under the job lock (class `JOB`, one at a time, never two):
//!
//! * **The count** (`Level::paid`): [`Jobs::dirty_add`] and [`Jobs::dirty_sub`] move it on the payer and **each ancestor** (a walk of the chain, at most `JOB_DEPTH_MAX` atomics; a step of up to 64
//!   pages is one call). Not stocked.
//! * **Where**: [`Jobs::dirty_attach`] makes the job's entry for a VMO (one per (VMO, payer), by the VMO's uid) before the first page is recorded, **the only step that can refuse** (NO_MEMORY, nothing
//!   changed); the entry goes with the last page. A job whose count rises from 0 is linked in its parent's list of children that have dirty pages, and one whose count falls to 0 leaves it
//!   (decided under the parent's lock from the count read there, so a rise and a fall racing leave the list as the count says). [`Jobs::dirty_pick`] descends it: the first VMO of the level's own list,
//!   else the first child on the "has dirty" list, a lock at a time, at most `JOB_DEPTH_MAX` of them.
//! * **The wake**: a credit calls [`crate::dirty::Level::credited`] at each level it lowers; a level with a writer waiting goes on the stack of levels owed a wake ([`Jobs::dirty_wake_push`], one
//!   compare-and-swap), and [`Jobs::dirty_wake_pop`] takes the next. The kernel's memory worker pops, wakes the writers with the family's lock let go, and calls again.

use super::*;
use crate::dirty::Level;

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
            if l.paid.fetch_add(n, Ordering::SeqCst) == 0 {
                self.dirty_kid_settle(c);
            }
            cur = self.0.heads.parent(JobId(c)).map(JobId::index);
        }
    }

    /// `n` pages of VMO `uid` that job `id` paid for are gone from its count (written back and given back, cut away, dropped, or the VMO went): the count of the job and of each ancestor
    /// falls, its entry goes with its last page, and each level that has a writer waiting is owed a wake (a count that reaches 0 wakes them all). Called after the ledger's credit, with the
    /// family's lock held: the wake itself is the memory worker's (`dirty_wake_pop`). **The use of the job the page held is given back after this** (the job is alive here).
    pub fn dirty_sub(&self, id: JobId, uid: u64, n: u64) {
        if n == 0 {
            return;
        }
        let _ = self.locked(id, |b| {
            if let Some(e) = b.dirty_vmos.get_mut(&uid) {
                e.1 = e.1.saturating_sub(n);
                if e.1 == 0 {
                    b.dirty_vmos.remove(&uid);
                }
            }
        });
        let mut cur = Some(id.index());
        while let Some(c) = cur {
            let Some(l) = self.level(c) else { break };
            let now = l.paid.fetch_sub(n, Ordering::SeqCst).saturating_sub(n);
            if now == 0 {
                self.dirty_kid_settle(c);
            }
            if l.credited(n, now == 0) {
                self.dirty_wake_push(c);
            }
            cur = self.0.heads.parent(JobId(c)).map(JobId::index);
        }
    }

    /// Job `c`'s place in its parent's list of children with dirty pages is made to match its count (read under the parent's lock: a rise and a fall racing each settle by what the count is when
    /// they look, so the last to run leaves it right). The root has no parent.
    fn dirty_kid_settle(&self, c: u32) {
        let Some(p) = self.0.heads.parent(JobId(c)) else {
            return;
        };
        let _ = self.locked(p, |b| {
            let (Some(me), Some(l)) = (self.0.dir.slot(c), self.level(c)) else {
                return;
            };
            let want = l.count() > 0;
            let is = me.hot.kid_in.load(Ordering::Relaxed);
            if want && !is {
                // (linked at the front: the first of the list is the one the wait looks in first)
                let first = b.dirty_kids;
                me.hot.kid_prev.store(0, Ordering::Relaxed);
                me.hot.kid_next.store(first, Ordering::Relaxed);
                if let Some(f) = first.checked_sub(1).and_then(|f| self.0.dir.slot(f)) {
                    f.hot.kid_prev.store(c.saturating_add(1), Ordering::Relaxed);
                }
                b.dirty_kids = c.saturating_add(1);
                me.hot.kid_in.store(true, Ordering::Relaxed);
            } else if !want && is {
                let (prev, next) = (
                    me.hot.kid_prev.load(Ordering::Relaxed),
                    me.hot.kid_next.load(Ordering::Relaxed),
                );
                match prev.checked_sub(1).and_then(|x| self.0.dir.slot(x)) {
                    Some(pr) => pr.hot.kid_next.store(next, Ordering::Relaxed),
                    None => b.dirty_kids = next,
                }
                if let Some(nx) = next.checked_sub(1).and_then(|x| self.0.dir.slot(x)) {
                    nx.hot.kid_prev.store(prev, Ordering::Relaxed);
                }
                me.hot.kid_prev.store(0, Ordering::Relaxed);
                me.hot.kid_next.store(0, Ordering::Relaxed);
                me.hot.kid_in.store(false, Ordering::Relaxed);
            }
        });
    }

    /// A VMO (its place and uid) that holds dirty pages that job `id` or a job below it pays for, found by descending: the level's own first entry, else the first child on its "has dirty"
    /// list, a job's lock at a time (the level is left before the next is taken). `None` when the descent finds no entry (the count may be above 0 for the moment a page is being recorded).
    pub fn dirty_pick(&self, id: JobId) -> Option<(u64, u64)> {
        let mut cur = id;
        for _ in 0..=JOB_DEPTH_MAX {
            let step = self.locked(cur, |b| {
                if let Some((uid, e)) = b.dirty_vmos.iter().find(|(_, e)| e.1 > 0) {
                    return Err((e.0, *uid));
                }
                Ok(b.dirty_kids)
            })?;
            match step {
                Err(found) => return Some(found),
                Ok(0) => return None,
                Ok(kid) => cur = JobId(kid.saturating_sub(1)),
            }
        }
        None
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
