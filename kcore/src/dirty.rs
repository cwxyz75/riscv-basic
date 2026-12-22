//! The count of dirty file pages a job pays for (STR6, OD394; KERNEL-V1-SPEC amendment of 2026-12-20, item 6, as the amendment of 2026-12-21 (eighth) changes it: OD451).
//!
//! Every job has a [`Level`]: `paid`, the number of pages of pager's files that the job **and every job below it** pays for (`Jobs::dirty_paid`: a page whose payer is a job other than its VMO's).
//! So 0 means nothing a writer of this subtree could ask a pager to write back. The count is **not stocked** (a stocked counter reads above 0 with nothing dirty); it moves with the batches of STR5
//! (`Jobs::dirty_add`, `Jobs::dirty_sub`), on the payer and each ancestor.
//!
//! **What it is for.** A stream write refused at a job's limit with nothing moved answers QUOTA at once (the kernel waits for nothing: CONCURRENCY rule 4), and its `a2` says whether the count of
//! the job that refused is above 0: whether pages of files that are not written back yet hold the room, so that the writer can ask for them to be written. One load, no lock.

use crate::sync::{AtomicU64, Ordering};

/// One job's count (a word, no lock): see the module comment.
#[derive(Debug, Default)]
pub struct Level {
    /// Pages of pager's files this job and every job below it pays for. Not stocked.
    pub paid: AtomicU64,
}

impl Level {
    /// A level with nothing counted.
    pub fn new() -> Level {
        Level {
            paid: AtomicU64::new(0),
        }
    }

    /// The count: pages this job and the jobs below it pay for.
    pub fn count(&self) -> u64 {
        self.paid.load(Ordering::SeqCst)
    }
}
