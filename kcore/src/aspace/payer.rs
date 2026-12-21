//! Who pays for the pages of a pager's VMO (STR5, OD394; KERNEL-V1-SPEC amendment of 2026-12-20, item 6).
//!
//! A clean page of a pager's VMO is charged to the VMO's job. A page that a write made dirty is charged to the **job that wrote it first**, from then until it is written back, cut
//! away or dropped; a second writer pays nothing. The charge moves in one step of the ledger (`Jobs::transfer`) that counts no job twice, and the page records who paid in its leaf's
//! block of payers (`pagemap::PayerBlock`): entry 0 is the VMO's job, any other is a job's index plus one, and holds one use of that job so that it lives until the page's charge is
//! given back. The block is made when the first page of a leaf is charged to a writer (its bytes are the writer's kernel bytes) and goes with the last nonzero entry.
//!
//! * **Going dirty** (`Vmos::pay_core`, called in the section that applies a write and by a store's fault): a clean page whose payer is not the writer moves to the writer; a page a write
//!   grew is charged to the writer by `file_pages_charge` and only records it. The moves are made before the bytes are written, so a writer with no room is refused (`Quota`) with the
//!   file as it was; the blocks are made before the moves, so nothing the section needs after a refusal is left to allocate.
//! * **Going clean** (`Vmos::writeback_repay`, after `writeback_done` has marked the pages): the charge of each clean page returns to the VMO's job; a job with no room leaves the page with
//!   its payer, clean, and the page is counted as unpaid for the pager to drop.
//! * **Going away** (`Vmo::unpay`, `give_up`): every removal of a page of a pager's VMO credits the payer, not the VMO's job.
//!
//! `Vmo::charge` stays the number of pages the VMO is charged for **whoever pays**, so the frame ledger's audit (`charged_pages`) is unchanged by a move.

use super::*;
use crate::job::Jobs;
use crate::pagemap::{PayerBlock, Unpaid, CHUNK, PAYER_BYTES};

/// The job a payer entry (index plus one) names.
fn job_of(entry: u32) -> JobId {
    JobId::from_index(entry.saturating_sub(1))
}

/// The pages of one writer's that a step gives back in a row (STR6): each page's charge is credited at once, and the count of dirty pages the writer pays for ([`Jobs::dirty_sub`]: its chain's
/// atomics and the wake of a writer waiting) and the use of the job each page held are settled together, once for the run, **after** the credits and **before** the uses are given back (the job is
/// alive while a page holds one). A run is the same writer and the same VMO; another one settles the run before it.
pub(super) struct DirtyRun {
    /// The pages are those of a VMO that ends: every writer waiting is woken (`Jobs::dirty_sub_ending`).
    ending: bool,
    entry: u32,
    uid: u64,
    n: u64,
}

impl DirtyRun {
    pub(super) const fn new() -> DirtyRun {
        DirtyRun {
            ending: false,
            entry: 0,
            uid: 0,
            n: 0,
        }
    }

    /// A run of the pages of a VMO that ends.
    pub(super) const fn ending() -> DirtyRun {
        DirtyRun {
            ending: true,
            entry: 0,
            uid: 0,
            n: 0,
        }
    }

    /// Say whether the pages this run settles are the last of a VMO that ends (the drain's last slice): every writer waiting is woken then.
    pub(super) fn set_ending(&mut self, on: bool) {
        self.ending = on;
    }

    /// A page of VMO `uid` that the writer `entry` (index plus one) paid for goes: its charge is credited to the writer now.
    pub(super) fn give(&mut self, l: &Jobs, entry: u32, uid: u64) {
        if self.n > 0 && (self.entry != entry || self.uid != uid) {
            self.settle(l);
        }
        l.credit(job_of(entry), Resource::Pages, 1);
        self.entry = entry;
        self.uid = uid;
        self.n = self.n.saturating_add(1);
    }

    /// The run's count and uses are settled.
    pub(super) fn settle(&mut self, l: &Jobs) {
        let n = core::mem::take(&mut self.n);
        if n == 0 {
            return;
        }
        let j = job_of(self.entry);
        if self.ending {
            l.dirty_sub_ending(j, self.uid, n);
        } else {
            l.dirty_sub(j, self.uid, n);
        }
        for _ in 0..n {
            l.release(j);
        }
    }
}

impl Drop for DirtyRun {
    fn drop(&mut self) {
        debug_assert!(self.n == 0, "a run of a writer's pages was not settled");
    }
}

/// Give back a block's bytes to the job that was charged them, and the use of that job the block held.
pub(super) fn give_up_block(l: &Jobs, owner: u32) {
    let j = job_of(owner);
    l.credit(j, Resource::KernelBytes, PAYER_BYTES);
    l.release(j);
}

/// Give back what `PageMap::take_payer` took: the page's charge (into the step's run of the writer's pages, `uid` the VMO's), and the block's when the page held its last entry.
pub(super) fn give_up_taken(l: &Jobs, run: &mut DirtyRun, u: Unpaid, uid: u64) {
    run.give(l, u.payer, uid);
    if let Some(owner) = u.owner {
        give_up_block(l, owner);
    }
}

/// The page `page` of a dying VMO's index is about to be taken out by the drain: the writer that pays for it is credited, with its block if this was its last entry. 1 if a writer paid, else 0.
#[inline(never)]
pub(super) fn drain_unpay(
    committed: &mut crate::pagemap::PageMap,
    jobs: &mut dyn JobsAt,
    (page, uid): (u64, u64),
    run: &mut DirtyRun,
) -> u64 {
    match committed.take_payer(page) {
        Some(u) => {
            give_up_taken(jobs.ledger(), run, u, uid);
            1
        }
        None => 0,
    }
}

impl Vmo {
    /// The page at `page` is about to leave this VMO's index (a decommit, a cut, a reclaim): if a writer pays for it, the writer is credited now (`elsewhere` counts it, so that
    /// `credit_tracked` gives the VMO's own job back the rest), and its entry, with its block if it was the last, is gone before the leaf can be freed. A frame of its own (KT13).
    #[inline(never)]
    pub(super) fn unpay(&mut self, jobs: &mut dyn JobsAt, page: u64, run: &mut DirtyRun) {
        if self.pager.is_none() {
            return;
        }
        if let Some(u) = self.committed.take_payer(page) {
            give_up_taken(jobs.ledger(), run, u, self.uid);
            // (a step takes at most `RANGE_STEP` pages, so the count is far below the field's range, see the assertion below)
            self.holder.elsewhere = self.holder.elsewhere.saturating_add(1);
        }
    }

    /// The payer entry of a write by job `actor` into this VMO: 0 when it is the VMO's own job, else the job's index plus one.
    fn payer_entry(&self, actor: JobId) -> u32 {
        if actor == self.job {
            0
        } else {
            actor.index().saturating_add(1)
        }
    }

    /// The job a payer entry of this VMO names: the VMO's job for 0.
    fn payer_job(&self, entry: u32) -> JobId {
        if entry == 0 {
            self.job
        } else {
            job_of(entry)
        }
    }
}

/// What a write does to one page it covers (`Vmos::pay_core`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Nothing: the page is dirty or in transit (its first writer pays), or the write does not reach it.
    Skip,
    /// A page that holds a frame: if it is clean, it goes to the writer.
    Clean,
    /// A page the write made (its charge was taken from the writer, `file_pages_charge`): its payer is recorded.
    Fresh,
}

/// What the write of the plan `plan` (or a store's one page, `None`) does to its page `first + i` of `v`.
fn kind_at(v: &Vmo, plan: Option<&[Planned]>, (first, i): (u64, usize)) -> Kind {
    let page = first.saturating_add(i as u64);
    match plan.map(|p| p.get(i)) {
        Some(Some(Planned::Make(_))) => Kind::Fresh,
        Some(Some(Planned::Own)) | None => {
            if v.committed.state(page) == Some(PageState::Clean) {
                Kind::Clean
            } else {
                Kind::Skip
            }
        }
        Some(_) => Kind::Skip,
    }
}

/// One run of clean pages of one payer that moves to the writer: (the payer's entry, the first page, how many).
type Move = (u32, u64, u64);

impl Vmos {
    /// STR5: the writer `actor` pays for the pages `first .. first + n` it is about to dirty in pager's VMO `id` (`n` is the plan's length, or 1 for a store's page): each page the plan made
    /// is recorded as the writer's, and each clean page whose payer is not the writer is moved to it, in runs of one payer. **Nothing is changed when a move is refused** (`Quota`): the runs before it are given back;
    /// only if giving one back is refused too (its old payer's job filled up meanwhile) do it and the runs before it stay with the writer, recorded, as clean pages (the next writeback or a drop gives them back).
    /// `NoMemory` for a block that cannot be made, also before any move. A VMO that is not a pager's, or a write with no actor, costs nothing. In the section that applies the plan,
    /// so no other job's write, writeback or cut comes between the look and the move.
    #[inline(never)]
    pub(super) fn pay_core(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        (plan, n, actor): (Option<&[Planned]>, usize, Option<JobId>),
    ) -> Result<(), VmoError> {
        let Some(v) = self.vmo(id).filter(|v| v.pager.is_some()) else {
            return Ok(());
        };
        // (only a VMO made with `WRITER_PAYS` has its writers pay)
        let Some(actor) = v.writer(actor) else {
            return Ok(());
        };
        let own = v.job == actor;
        let uid = v.uid;
        let (moves, fresh) = Self::plan_moves(v, (plan, first, n), v.payer_entry(actor))?;
        if moves.is_empty() && !fresh {
            return Ok(());
        }
        // (the blocks first: a refusal of one leaves no move to undo; STR6: and the writer's entry for this VMO, which the pages recorded below are counted under)
        if !own {
            self.pay_prepare(jobs, id, (plan, first, n), (actor, uid))?;
        }
        let done = self.pay_moves(jobs, id, &moves, actor);
        if done.is_ok() && fresh && !own {
            self.pay_fresh(jobs, id, (plan, first, n), actor);
        }
        self.drop_empty_blocks(jobs, id, (first, n));
        if done.is_err() && !own {
            // (a refused move that recorded nothing leaves the entry with no pages: it goes)
            jobs.counters().dirty_detach(actor, uid);
        }
        done
    }

    /// The writer's entry for the VMO (STR6: the one step of the count that can be refused, with nothing changed) and the blocks the pages it pays for need; both given back on a refusal. A frame of its own (KT13).
    #[inline(never)]
    fn pay_prepare(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        (plan, first, n): (Option<&[Planned]>, u64, usize),
        (actor, uid): (JobId, u64),
    ) -> Result<(), VmoError> {
        jobs.counters()
            .dirty_attach(actor, uid, id)
            .map_err(Self::refusal)?;
        if let Err(e) = self.pay_blocks(jobs, id, (plan, first, n), actor) {
            self.drop_empty_blocks(jobs, id, (first, n));
            jobs.counters().dirty_detach(actor, uid);
            return Err(e);
        }
        Ok(())
    }

    /// The runs of clean pages that move to the writer whose entry is `to`, and whether the write makes pages the writer pays for (nothing changed).
    #[inline(never)]
    fn plan_moves(
        v: &Vmo,
        (plan, first, n): (Option<&[Planned]>, u64, usize),
        to: u32,
    ) -> Result<(alloc::vec::Vec<Move>, bool), VmoError> {
        let mut moves: alloc::vec::Vec<Move> = alloc::vec::Vec::new();
        let mut fresh = false;
        for i in 0..n {
            let page = first.saturating_add(i as u64);
            match kind_at(v, plan, (first, i)) {
                Kind::Clean if v.committed.payer(page) != to => {
                    let cur = v.committed.payer(page);
                    match moves.last_mut() {
                        Some(run) if run.0 == cur && run.1.saturating_add(run.2) == page => {
                            run.2 = run.2.saturating_add(1);
                        }
                        _ => {
                            moves.try_reserve(1).map_err(|_| VmoError::NoMemory)?;
                            moves.push((cur, page, 1));
                        }
                    }
                }
                Kind::Fresh if to != 0 => fresh = true,
                _ => {}
            }
        }
        Ok((moves, fresh))
    }

    /// The blocks the pages a write will record as the writer's need: each leaf that has such a page (a fresh page, or a clean page that moves) and no block gets one, its bytes charged to
    /// the writer (`Quota`) and one use of the writer held for it. Each is made whole or not at all.
    #[inline(never)]
    fn pay_blocks(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        (plan, first, n): (Option<&[Planned]>, u64, usize),
        actor: JobId,
    ) -> Result<(), VmoError> {
        let to = actor.index().saturating_add(1);
        let mut at_key = u64::MAX;
        for i in 0..n {
            let page = first.saturating_add(i as u64);
            let v = self.vmo(id).ok_or(VmoError::Gone)?;
            let needs = match kind_at(v, plan, (first, i)) {
                Kind::Fresh => true,
                Kind::Clean => v.committed.payer(page) != to,
                Kind::Skip => false,
            };
            if !needs || page / CHUNK == at_key || v.committed.has_payer_block(page) {
                continue;
            }
            at_key = page / CHUNK;
            let block = Self::make_block(jobs, actor)?;
            let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
            if v.committed.install_payer_block(page, block, to).is_err() {
                // (not reached: the leaf holds the page that needs it, and has no block)
                debug_assert!(false, "a block for a leaf that has one or is not there");
                give_up_block(jobs.counters(), to);
                return Err(VmoError::NoMemory);
            }
        }
        Ok(())
    }

    /// A block of payers for the writer `actor`: its bytes charged to it and one use of its job held for the block (given back with it).
    #[inline(never)]
    fn make_block(jobs: &mut dyn JobsAt, actor: JobId) -> Result<PayerBlock, VmoError> {
        let l = jobs.counters();
        // (not counted as a charge of a fault: a store's fault may have to make the block, `Jobs::charge_unnoted`)
        l.charge_unnoted(actor, Resource::KernelBytes, PAYER_BYTES)
            .map_err(Self::refusal)?;
        let Ok(block) = PayerBlock::try_new([0u32; CHUNK as usize]) else {
            l.credit(actor, Resource::KernelBytes, PAYER_BYTES);
            return Err(VmoError::NoMemory);
        };
        l.retain(actor);
        Ok(block)
    }

    /// The moves of `pay_core`: each run is one `transfer`, and its pages are recorded as the writer's (the entry a page had gives its use back, the writer's is taken, and a page the VMO's
    /// own job pays for again has no entry and, if it was the block's last, no block).
    #[inline(never)]
    fn pay_moves(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        moves: &[Move],
        actor: JobId,
    ) -> Result<(), VmoError> {
        // (all the transfers first; a refusal gives the earlier ones back, so that the file and the ledger are as they were: V2)
        let mut done = 0usize;
        let mut failed = None;
        for &(cur, _, count) in moves {
            let from = self.vmo(id).ok_or(VmoError::Gone)?.payer_job(cur);
            match jobs.counters().transfer_lvl(from, actor, count) {
                Ok(()) => done = done.saturating_add(1),
                Err((e, _)) => {
                    failed = Some(Self::refusal(e));
                    break;
                }
            }
        }
        let mut kept = done;
        if failed.is_some() {
            // (best effort, last run first: a run whose way back is refused, because the old payer's job filled up meanwhile, stays with the writer with every run before it, recorded: a legal state)
            kept = 0;
            for (k, &(cur, _, count)) in moves.iter().enumerate().take(done).rev() {
                let from = self.vmo(id).ok_or(VmoError::Gone)?.payer_job(cur);
                if jobs.counters().transfer(actor, from, count).is_err() {
                    kept = k.saturating_add(1);
                    break;
                }
            }
        }
        self.record_moves(jobs, id, moves.get(..kept).unwrap_or(moves), actor)?;
        failed.map_or(Ok(()), Err)
    }

    /// The runs of `moves` have been transferred: their pages are recorded as the writer's (the entry a page had gives its use back, the writer's is taken, and a page the VMO's own job pays for
    /// again has no entry and, if it was the block's last, no block). A frame of its own (KT13).
    #[inline(never)]
    fn record_moves(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        moves: &[Move],
        actor: JobId,
    ) -> Result<(), VmoError> {
        let (to, uid) = {
            let v = self.vmo(id).ok_or(VmoError::Gone)?;
            (v.payer_entry(actor), v.uid)
        };
        for &(cur, page, count) in moves {
            let from = self.vmo(id).ok_or(VmoError::Gone)?.payer_job(cur);
            let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
            let l = jobs.counters();
            // (STR6: the writers' counts move with the run: the new payer's rises, the old one's falls (before the uses its pages held are given back below))
            if to != 0 {
                l.dirty_add(actor, uid, count);
            }
            if cur != 0 {
                l.dirty_sub_to(from, uid, count, Some(actor));
            }
            for p in page..page.saturating_add(count) {
                if to != 0 {
                    l.retain(actor);
                    v.committed.set_payer(p, to);
                } else if let Some(Unpaid {
                    owner: Some(owner), ..
                }) = v.committed.take_payer(p)
                {
                    give_up_block(l, owner);
                }
                if cur != 0 {
                    l.release(from);
                }
            }
        }
        Ok(())
    }

    /// The pages a write made are recorded as the writer's (their charge was taken from the writer already, `file_pages_charge`).
    #[inline(never)]
    fn pay_fresh(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        (plan, first, n): (Option<&[Planned]>, u64, usize),
        actor: JobId,
    ) {
        let to = actor.index().saturating_add(1);
        let mut recorded = 0u64;
        let mut uid = 0u64;
        for i in 0..n {
            let page = first.saturating_add(i as u64);
            if !self
                .vmo(id)
                .is_some_and(|v| v.is_file_pager() && kind_at(v, plan, (first, i)) == Kind::Fresh)
            {
                continue;
            }
            if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
                jobs.counters().retain(actor);
                v.committed.set_payer(page, to);
                uid = v.uid;
                recorded = recorded.saturating_add(1);
            }
        }
        // (STR6: the pages the write made are counted as the writer's, once)
        jobs.counters().dirty_add(actor, uid, recorded);
    }

    /// The empty blocks of the leaves of `first .. first + n` are given back (a block made for pages that did not move after all).
    #[inline(never)]
    fn drop_empty_blocks(&mut self, jobs: &mut dyn JobsAt, id: u64, (first, n): (u64, usize)) {
        let mut key = u64::MAX;
        for i in 0..n {
            let page = first.saturating_add(i as u64);
            if page / CHUNK == key {
                continue;
            }
            key = page / CHUNK;
            let owner = Self::vmo_in(&mut self.slots, id)
                .and_then(|mut v| v.committed.drop_empty_block(page));
            if let Some(owner) = owner {
                give_up_block(jobs.counters(), owner);
            }
        }
    }
}

/// The pages of a window `Vmos::writeback_repay` is given at most (the caller works a long range in pieces of this many, with its section ended between them: KW1).
pub const REPAY_PAGES: u64 = 64;

impl Vmos {
    /// STR5, the end of a writeback: of the pages `first .. first + count` of pager's VMO `id`, which `writeback_done` has just made clean (and any that was clean before), each whose charge a
    /// writer holds returns to the VMO's job (`Jobs::transfer`), in runs of one writer. **A job with no room does not get the page back**: the page stays clean and with its writer, and is
    /// counted: the number returned is how many pages of the window are clean and still a writer's, for the pager to drop (`vmo_decommit`, which credits the writer). No limit is passed and
    /// nothing waits. A page dirty or in transit again is left alone (its first writer still pays). `count` is at most [`REPAY_PAGES`]: `OutOfRange` otherwise, nothing changed.
    pub fn writeback_repay(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        count: u64,
    ) -> Result<u64, VmoError> {
        let v = self.vmo(id).ok_or(VmoError::Gone)?;
        let end = Self::pager_window(v, first, count)?;
        if count > REPAY_PAGES {
            return Err(VmoError::OutOfRange);
        }
        let (job, uid) = (v.job, v.uid);
        let (mut at, mut unpaid) = (first, 0u64);
        loop {
            let Some((page, who, run)) = self.vmo(id).and_then(|v| Self::repay_run(v, at, end))
            else {
                return Ok(unpaid);
            };
            let from = job_of(who);
            // (the run in one move; a job with no room for the whole run may have room for some pages of it)
            let whole = jobs.counters().transfer(from, job, run).is_ok();
            // (a refusal of one page is a refusal of the rest of the run: the job is full; they are counted, not asked again: the pages that went back are a prefix of the run)
            let mut ok = if whole { run } else { 0 };
            if !whole {
                for _ in 0..run {
                    if jobs.counters().transfer(from, job, 1).is_err() {
                        break;
                    }
                    ok = ok.saturating_add(1);
                }
            }
            unpaid = unpaid.saturating_add(run.saturating_sub(ok));
            // (STR6: the writer's count falls by the pages that went back, and a writer waiting for them is owed a wake, before the uses those pages held are given back)
            jobs.counters().dirty_sub_to(from, uid, ok, Some(job));
            for p in page..page.saturating_add(ok) {
                self.repaid(jobs, id, p, from);
            }
            at = page.saturating_add(run);
        }
    }

    /// The next run of clean pages from `at` (before `end`) that one writer pays for: its first page, the writer's entry and its length. `None` when there is none.
    fn repay_run(v: &Vmo, at: u64, end: u64) -> Option<(u64, u32, u64)> {
        let mut from = at;
        loop {
            let (page, who) = v.committed.next_payer(from, end)?;
            if v.committed.state(page) != Some(PageState::Clean) {
                from = page.saturating_add(1);
                continue;
            }
            let mut run = 1u64;
            while page.saturating_add(run) < end
                && v.committed.payer(page.saturating_add(run)) == who
                && v.committed.state(page.saturating_add(run)) == Some(PageState::Clean)
            {
                run = run.saturating_add(1);
            }
            return Some((page, who, run));
        }
    }

    /// The charge of `page` went back to the VMO's job: its entry is gone, the use of the writer it held with it, and the block if it was the last.
    fn repaid(&mut self, jobs: &mut dyn JobsAt, id: u64, page: u64, from: JobId) {
        let taken =
            Self::vmo_in(&mut self.slots, id).and_then(|mut v| v.committed.take_payer(page));
        let l = jobs.ledger();
        if let Some(u) = taken {
            if let Some(owner) = u.owner {
                give_up_block(l, owner);
            }
            l.release(from);
        }
    }

    /// The job that pays for page `page` of VMO `id` now (the VMO's own job unless a writer does): for the host tests and the audit.
    pub fn payer_of(&self, id: u64, page: u64) -> Option<JobId> {
        let v = self.vmo(id)?;
        Some(v.payer_job(v.committed.payer(page)))
    }

    /// How many pages of VMO `id` a job other than its own pays for, and how many blocks of payers it holds (a leak check).
    pub fn payer_counts(&self, id: u64) -> Option<(u64, u64)> {
        Some(self.vmo(id)?.committed.payer_counts())
    }
}

// (`Holder::elsewhere` is a byte: a step's window is at most `RANGE_STEP` pages)
const _: () = assert!(super::RANGE_STEP <= 255);
