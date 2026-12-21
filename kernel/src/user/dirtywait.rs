//! A writer whose job is at its limit waits for its own dirty file pages to be written back (STR6; KERNEL-V1-SPEC amendment, item 6; the rules are `kcore::dirty`'s).
//!
//! **The wait** is the call's: `stream::write_call` releases its holds when a write that moved nothing is refused at a job's limit (`Wrote::Full`: the job that refused), asks [`DirtyWait::refused`]
//! what to do, and tries again. The node ([`kcore::dirty::DirtyWaiter`]) lives in the call's frame and is linked into the refusing job's list under that job's own lock
//! (`Jobs::dirty_with`), **after** a refusal and **before** the retry that is its look, so that a credit between the two finds the writer (`kcore::dirty::Level::arrive`, whose model is
//! `kcore/tests/dirty_wait.rs`). A writer whose retry is refused again asks the pager of a VMO that holds pages its job (or one below it) pays for to write them back
//! (`pagers::pager_wait_writeback`) and sleeps: with no lock, no hold, no deadline, ended by the credits of those pages (a wake), the death of the pager or a permanent failure of the write-back (its
//! status), or a kill or an interrupt. **A count of 0 fails the write QUOTA at once**; a wait never starts for the VMO's own job.
//!
//! **The wake** is the memory worker's (`deferred::DIRTY_WORK`, queued by a section's end that credited a level that has a writer waiting): [`wake_owed`] takes each level off the stack, takes the
//! writers off its list first come first served (as many as pages came back), and wakes them with no lock held. A writer woken that finds its own look succeeded passes the wake on
//! ([`DirtyWait`]'s exit), so that no page's wake is lost.

use super::*;
use kcore::dirty::{DirtyWaiter, Level};
use klock::waitlist::WaitList;

/// What a call does after a refused write that moved nothing.
pub(super) enum Next {
    /// Try the write again (the node is linked, or the room may be there).
    Retry,
    /// The call ends with this status.
    Fail(Status),
}

/// One call's wait: its node, and where it stands.
pub(super) struct DirtyWait {
    node: DirtyWaiter,
    /// The job whose list the node is on (or was).
    level: Option<JobId>,
    /// The node is on the level's list.
    linked: bool,
    /// A last look at the charge was made before QUOTA for a writer with no VMO left to ask (a VMO that ended may have been credited while it asked).
    looked: bool,
    /// A count of 0 was found once, and the write tried again.
    retried: bool,
}

/// Run `f` on job `level`'s level and its list of waiters, under the job's lock. `None`: the job is gone.
fn with_level<R>(
    level: JobId,
    f: impl FnOnce(&Level, &mut WaitList<'_, DirtyWaiter>) -> R,
) -> Option<R> {
    let mut g = kmem::jobs();
    g.jobs().dirty_with(level, |l, head| {
        // SAFETY: `head` is the job's own list, under the job's lock (this runs in its hold), and every node linked through it is a `DirtyWaiter` in the frame of a call in `DirtyWait`, which never lets
        // the frame go while the node is linked: its exit unlinks the node under this same lock (`leave`), or sees it taken off by a wake first.
        let mut q = unsafe { WaitList::<DirtyWaiter>::new(head) };
        f(l, &mut q)
    })
}

impl DirtyWait {
    pub(super) fn new() -> DirtyWait {
        DirtyWait {
            node: DirtyWaiter::new(thread::current()),
            level: None,
            linked: false,
            looked: false,
            retried: false,
        }
    }

    /// The write was refused at job `level` with nothing moved (and the call's holds are let go): what next. The steps, as the model's writer: a node not linked is linked (`arrive`), and the write
    /// tried again as the look; a node linked and a refusal again is the wait itself.
    #[inline(never)]
    pub(super) fn refused(&mut self, level: JobId) -> Next {
        // (a kill or an interrupt that came between two tries ends the call: a writer refused again and again at levels with nothing to wait for does not loop past one)
        if super::lifecycle::killed_now().is_some() || super::lifecycle::take_interrupt() {
            self.leave();
            return Next::Fail(Status::Interrupted);
        }
        if self.level != Some(level) {
            self.leave();
            self.level = Some(level);
            self.looked = false;
            self.retried = false;
        }
        if !self.linked {
            return self.arrive(level);
        }
        self.sleep(level)
    }

    /// Link the node at `level` (the count read in the same hold says whether anything can ever be credited), and try again.
    #[inline(never)]
    fn arrive(&mut self, level: JobId) -> Next {
        let id = WaitList::id_of(&self.node);
        match with_level(level, |l, q| l.arrive(q, id)) {
            Some(true) => {
                self.linked = true;
                self.retried = false;
                Next::Retry
            }
            // (the count is 0: nothing will be credited. The room may have come between the refusal and this look, so once more; then QUOTA)
            Some(false) if !self.retried => {
                self.retried = true;
                Next::Retry
            }
            Some(false) | None => Next::Fail(Status::Quota),
        }
    }

    /// The refused again, the node linked: ask the pager of a VMO below the level to write back, and sleep. A VMO that has nothing to give (nothing dirty or in transit, its pager gone, or it went) is
    /// set aside and the next one is asked; the writer fails QUOTA only when none is left (the count is above 0 then only in pages a write-back cannot give back).
    #[inline(never)]
    fn sleep(&mut self, level: JobId) -> Next {
        let mut tried = [0u64; 8];
        let mut n = 0usize;
        // (bit `i`: the VMO set aside in `tried[i]` had ended when it was asked)
        let mut ended = 0u8;
        loop {
            if kcore::dirty::window_before_pick(n) {
                // (a search is a walk of the level's subtree: the interrupts get their turn between two)
                crate::irq::window();
            }
            let found = kmem::jobs().jobs().dirty_search(
                level,
                tried.get(..n).unwrap_or(&[]),
                kcore::job::DIRTY_SEARCH_STEPS,
            );
            let (id, uid) = match found {
                kcore::job::Search::Found(id, uid) => (id, uid),
                kcore::job::Search::None => {
                    return self.none_left(level, (tried.get(..n).unwrap_or(&[]), ended))
                }
                // (the walk did not look at the whole subtree: a sleep for a credit would be a guess, and no request was made)
                kcore::job::Search::Capped => {
                    self.leave();
                    return Next::Fail(Status::Quota);
                }
            };
            let r = super::pagers::pager_wait_writeback(
                Some(kcore::aspace::VmoRef { id, uid }),
                &self.node,
            );
            match r {
                super::pagers::WbEnd::Woken => return self.woken(level),
                super::pagers::WbEnd::Again => return Next::Retry,
                // (nothing in that VMO can be written back, its pager is gone or it ended: the next one)
                super::pagers::WbEnd::Nothing
                | super::pagers::WbEnd::Pager(Status::PeerClosed | Status::BadHandle) => {
                    // (a VMO that ended: its drain credits the pages the writer paid for, and wakes it)
                    match tried.get_mut(n) {
                        Some(slot) => {
                            *slot = uid;
                            if r == super::pagers::WbEnd::Pager(Status::BadHandle) {
                                ended |= 1u8.checked_shl(n as u32).unwrap_or(0);
                            }
                            n = n.saturating_add(1);
                        }
                        // (eight VMOs set aside and a ninth found: the rule is QUOTA, as with none left; SYSCALLS, ST8)
                        None => return self.none_left(level, (&tried, ended)),
                    }
                }
                super::pagers::WbEnd::Pager(s) => {
                    self.leave();
                    return Next::Fail(s);
                }
                super::pagers::WbEnd::Stopped => return self.stopped(),
            }
        }
    }

    /// No VMO is left to ask (`tried` set aside, `ended` of them a VMO that ended): the wake that came, QUOTA, or a sleep for the credit that is certain. A frame of its own (KT13).
    #[inline(never)]
    fn none_left(&mut self, level: JobId, (tried, ended): (&[u64], u8)) -> Next {
        match kcore::dirty::none_found(self.node.is_woken(), tried.len(), ended != 0) {
            kcore::dirty::NoPick::Woken => self.woken(level),
            kcore::dirty::NoPick::Quota if !self.looked => {
                // (a VMO that ended before it was asked may have been credited meanwhile: one more look at the charge, then QUOTA)
                self.looked = true;
                Next::Retry
            }
            kcore::dirty::NoPick::Quota => {
                self.leave();
                Next::Fail(Status::Quota)
            }
            // (the credit that follows is certain: the writer sleeps for it alone)
            kcore::dirty::NoPick::Sleep
                if ended != 0 && !self.ended_entry_held(level, (tried, ended)) =>
            {
                // (the entry the writer saw was removed by an ordinary credit (a repay) before it asked, and the VMO's end had nothing left to credit: no event is coming for it; the charge is looked at again)
                Next::Retry
            }
            kcore::dirty::NoPick::Sleep => {
                match super::pagers::pager_wait_writeback(None, &self.node) {
                    super::pagers::WbEnd::Woken => self.woken(level),
                    _ => self.stopped(),
                }
            }
        }
    }

    /// Does the level's subtree still hold an entry for one of the VMOs that had ended (the drain's removal of it wakes the writer), or is that not known (a capped walk)? A frame of its own (KT13).
    #[inline(never)]
    fn ended_entry_held(&self, level: JobId, (tried, ended): (&[u64], u8)) -> bool {
        tried.iter().enumerate().any(|(i, &uid)| {
            ended & 1u8.checked_shl(i as u32).unwrap_or(0) != 0
                && !matches!(
                    kmem::jobs().jobs().dirty_holds(level, uid),
                    kcore::job::Search::None
                )
        })
    }

    /// A wake took the node off the list: it is the writer's own, and it is linked again at the back if the room is not there (it never jumps the queue). A wake that comes with a kill or an interrupt is passed on.
    #[inline(never)]
    fn woken(&mut self, level: JobId) -> Next {
        self.linked = false;
        self.node.rearm();
        // (`looked` is per wake: a writer woken and refused again looks once more before QUOTA, as `arrive`'s `retried` does)
        self.looked = false;
        if super::lifecycle::killed_now().is_some() || super::lifecycle::take_interrupt() {
            self.pass_on(level);
            return Next::Fail(Status::Interrupted);
        }
        Next::Retry
    }

    /// A kill or an interrupt ended the wait: the node leaves the list (a wake that had taken it is passed on) and the call is interrupted.
    #[inline(never)]
    fn stopped(&mut self) -> Next {
        self.leave();
        if super::lifecycle::killed_now().is_none() {
            super::lifecycle::take_interrupt();
        }
        Next::Fail(Status::Interrupted)
    }

    /// The node is off the list: taken off under the job's lock if it is still on it; a wake that had taken it off, and that nobody used, is passed on.
    #[inline(never)]
    fn leave(&mut self) {
        if !self.linked {
            return;
        }
        self.linked = false;
        let Some(level) = self.level else { return };
        let id = WaitList::id_of(&self.node);
        if with_level(level, |l, q| l.leave(q, id)) == Some(false) {
            self.pass_on(level);
        }
    }

    /// A page's wake that this writer will not use is given to the next one.
    fn pass_on(&self, level: JobId) {
        kmem::jobs().jobs().dirty_pass_on(level);
        wake_owed();
    }
}

impl Drop for DirtyWait {
    /// The call's exit, whatever it was: the node is off every list before its frame goes.
    fn drop(&mut self) {
        self.leave();
    }
}

/// Wake the writers of every level owed a wake (the memory worker's `DIRTY_WORK`, and a writer that passes a wake on), with no lock held.
#[inline(never)]
pub(crate) fn wake_owed() {
    loop {
        let level = kmem::jobs().jobs().dirty_wake_pop();
        let Some(level) = level else { break };
        wake_level(level);
    }
}

/// The writers of `level` that the pages credited there are owed: taken off the list under the job's lock, a few at a time, and woken with it let go.
#[inline(never)]
fn wake_level(level: JobId) {
    loop {
        let mut out: [Tid; 8] = [0; 8];
        let Some((n, more)) = with_level(level, |l, q| l.wake(q, &mut out)) else {
            break;
        };
        if let Some(t) = out.get(..n).filter(|t| !t.is_empty()) {
            super::wake::wake_ids(t);
        }
        if !more {
            break;
        }
    }
}
