//! KLIM1 (OD406, OD407 (1)): the job table grows. Jobs have no count of their own: the table is made of chunks that never move, up to the machine's
//! objects backstop; the tree is at most 16 deep (the root is level 1); a freed job's slot is used again only after the collector's unlink took it out of
//! its parent's child list; and every walk over the slots moves 256 at a time.

use kcore::job::{JobError, JobId, Jobs, Limits};

/// A job below `parent` (every limit unset).
fn make(jobs: &Jobs, parent: JobId) -> Result<JobId, JobError> {
    jobs.create(parent, Limits::UNLIMITED)
}

/// 10,000 live jobs below the root (50 below the root, 50 below each of those, and the rest below the third level), in a table that holds 16,384: no
/// `create` is refused below the capacity. Before KLIM1 the 257th was `TooManyJobs`.
#[test]
fn ten_thousand_jobs() {
    let jobs = Jobs::new();
    let mut made = 0usize;
    let mut level = std::vec![JobId::ROOT];
    for _ in 0..3 {
        let mut next = std::vec::Vec::new();
        'level: for &p in &level {
            for _ in 0..50 {
                if made == 10_000 {
                    break 'level;
                }
                next.push(make(&jobs, p).expect("a job below the capacity is made"));
                made += 1;
            }
        }
        level = next;
    }
    assert_eq!(made, 10_000);
    assert_eq!(jobs.live(), 10_001, "the root and the 10,000");
    assert!(jobs.is_within(*level.last().unwrap(), JobId::ROOT));
}

/// SCHED-SMP-SPEC 3.11, OD407 (1): the tree is at most 16 deep, the root being level 1. A chain of 15 jobs below the root (levels 2 to 16) is made, and the
/// next `create`, whose job would be the 17th level, is refused with NO_MEMORY (`TooDeep`), changing nothing. Before KLIM1 the chain went on.
#[test]
fn the_17th_level_is_no_memory() {
    let jobs = Jobs::new();
    let mut at = JobId::ROOT;
    assert_eq!(jobs.depth(at), 1, "the root is level 1");
    for level in 2..=16u64 {
        at = make(&jobs, at).expect("a job at most 16 deep is made");
        assert_eq!(jobs.depth(at), level);
    }
    let live = jobs.live();
    let usage = jobs.usage(JobId::ROOT).unwrap();
    let e = make(&jobs, at).unwrap_err();
    assert_eq!(e, JobError::TooDeep);
    assert_eq!(e.status(), abi::status::Status::NoMemory);
    assert_eq!(jobs.live(), live, "nothing changed");
    assert_eq!(jobs.usage(JobId::ROOT).unwrap(), usage, "nothing charged");
    // (a job beside the deepest, one level up, is made)
    assert!(make(&jobs, jobs.parent(at).unwrap()).is_ok());
}

/// A freed job's slot is not used again until the collector's unlink took the job out of its parent's child list (`Jobs::unlink_pending`): a `create` meanwhile
/// takes another slot, or is refused when none is left; after the unlink the old slot comes back.
#[test]
fn a_slot_is_reused_only_after_unlink() {
    let jobs = Jobs::new();
    let a = make(&jobs, JobId::ROOT).unwrap();
    let b = make(&jobs, JobId::ROOT).unwrap();
    jobs.release(a);
    assert_eq!(jobs.live(), 2, "the record is free at once");
    assert!(jobs.unlinks_pending());
    let c = make(&jobs, JobId::ROOT).unwrap();
    assert_ne!(
        c.index(),
        a.index(),
        "a's slot is still in the root's child list"
    );
    assert_eq!(jobs.unlink_pending(usize::MAX), 1);
    assert!(!jobs.unlinks_pending());
    let d = make(&jobs, JobId::ROOT).unwrap();
    assert_eq!(d.index(), a.index(), "after the unlink the slot comes back");
    let _ = b;

    // (with the pool otherwise empty, the refusal is at once, unless a dead slot waits: the call's own bounded unlink then ends it)
    let jobs = Jobs::with_capacity(3);
    let a = make(&jobs, JobId::ROOT).unwrap();
    let _b = make(&jobs, JobId::ROOT).unwrap();
    assert_eq!(make(&jobs, JobId::ROOT), Err(JobError::TooManyJobs));
    jobs.release(a);
    assert!(jobs.unlinks_pending());
    // (the refused creation unlinks the dead slot itself, a bounded pass, and has it)
    assert_eq!(make(&jobs, JobId::ROOT).unwrap().index(), a.index());
    assert!(!jobs.unlinks_pending());
    assert_eq!(make(&jobs, JobId::ROOT), Err(JobError::TooManyJobs));
}

/// The unlink goes up a chain of dead jobs in one call (each parent is freed when its last child's use goes), and gives no more slots back than its budget.
#[test]
fn the_unlink_follows_a_chain_and_keeps_its_budget() {
    let jobs = Jobs::new();
    let mut chain = std::vec![make(&jobs, JobId::ROOT).unwrap()];
    for _ in 0..5 {
        chain.push(make(&jobs, *chain.last().unwrap()).unwrap());
    }
    // (each job's creator lets go of its use, leaves first: a parent is held by its child's use until the unlink)
    for &j in chain.iter().rev() {
        jobs.release(j);
    }
    assert_eq!(
        jobs.live(),
        6,
        "only the leaf's record is free: the others are held by their children"
    );
    assert_eq!(jobs.unlink_pending(2), 2, "the budget");
    assert!(jobs.unlinks_pending(), "the rest went back on the stack");
    assert_eq!(jobs.unlink_pending(usize::MAX), 4);
    assert!(!jobs.unlinks_pending());
    assert_eq!(jobs.live(), 1);
}

/// KW1: a walk over the slots moves its cursor at most 256 slots a step, over 10,000 jobs that list nothing.
#[test]
fn walk_budget() {
    use kcore::job::{PressureCursor, JOB_WALK_BUDGET};
    let jobs = Jobs::new();
    let mut ids = std::vec::Vec::new();
    for _ in 0..10_000 {
        ids.push(make(&jobs, JobId::ROOT).unwrap());
    }
    let mut cursor = PressureCursor::start();
    let mut out = [kcore::object::ObjId::from_words([0, 0]).unwrap(); 8];
    let mut steps = 0usize;
    let mut last = cursor.slot();
    while !cursor.ended() {
        assert_eq!(
            jobs.pressure_next(&mut cursor, &mut out),
            0,
            "nothing is listed"
        );
        assert!(
            cursor.slot() - last <= JOB_WALK_BUDGET as u32,
            "a step moved the cursor {} slots",
            cursor.slot() - last
        );
        last = cursor.slot();
        steps += 1;
        assert!(steps < 1_000, "the walk ends");
    }
    assert!(
        steps >= 10_001 / JOB_WALK_BUDGET,
        "{steps} steps over 10,001 slots"
    );
    assert!(last as usize >= 10_001);
    // (the pagers' walk and the live walk have the same bound)
    let mut cursor = PressureCursor::start();
    let mut last = 0;
    while !cursor.ended() {
        jobs.pager_next(&mut cursor, &mut out);
        assert!(cursor.slot() - last <= JOB_WALK_BUDGET as u32);
        last = cursor.slot();
    }
    let mut at = 0u32;
    let mut seen = 0usize;
    let mut steps = 0usize;
    while jobs.live_step(&mut at, JOB_WALK_BUDGET, |_| seen += 1) {
        steps += 1;
    }
    assert_eq!(seen, 10_001);
    assert!(steps >= 10_001 / JOB_WALK_BUDGET);
}
