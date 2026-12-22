//! The jobs' side of the count of dirty file pages (STR6, OD394; `crate::dirty` says what the count is for). All of it is read with no lock and written with atomics:
//!
//! * **The count** (`Level::paid`): [`Jobs::dirty_add`] and [`Jobs::dirty_sub`] move it on the payer and **each ancestor** (a walk of the chain, at most `JOB_DEPTH_MAX` atomics; a step of up to 64
//!   pages is one call). Not stocked. [`Jobs::dirty_paid`] reads one level's.
//!
//! Nothing here takes a lock, keeps a list of the files the pages belong to, or wakes anyone: a call never waits for room (OD451), and a write refused at a limit reads the count once for its `a2`.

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

    /// `n` pages that job `id` pays for are recorded (a page a writer made, or a clean page that moved to the writer): its count and each ancestor's rise.
    pub fn dirty_add(&self, id: JobId, n: u64) {
        if n == 0 {
            return;
        }
        let mut cur = Some(id.index());
        while let Some(c) = cur {
            let Some(l) = self.level(c) else { break };
            l.paid.fetch_add(n, Ordering::SeqCst);
            cur = self.0.heads.parent(JobId(c)).map(JobId::index);
        }
    }

    /// `n` pages that job `id` paid for are gone from its count (written back and given back, cut away, dropped, or the VMO went): the count of the job and of each ancestor falls. Called after the
    /// ledger's credit, with the family's lock held. **The use of the job the page held is given back after this** (the job is alive here).
    pub fn dirty_sub(&self, id: JobId, n: u64) {
        if n == 0 {
            return;
        }
        let mut cur = Some(id.index());
        while let Some(c) = cur {
            let Some(l) = self.level(c) else { break };
            l.paid.fetch_sub(n, Ordering::SeqCst);
            cur = self.0.heads.parent(JobId(c)).map(JobId::index);
        }
    }
}
