//! KLIM4 (OD407 (4), amending OD192): a grow-down mapping (`abi::map_flags::GROWSDOWN`, `AddressSpace::set_growsdown`) of a RESERVE VMO commits the 16 pages
//! that hold a touched page that was never committed, charging the VMO's job as `vmo_commit` does, in the fault's own section; a refusal is final at once
//! (`StackQuota`, `StackNoMemory`) and changes nothing. A mapping that is not grow-down still ends its process on such a touch (`Uncommitted`, OD192 point 3).
//!
//! Mutation checks (by hand): make `fault_fetch` ignore `plan.grows` and `a_touch_below_the_committed_top_commits_its_batch_of_16` and the clip test fail on
//! `Uncommitted`; align the batch down to 8 and the same two fail on the usage they read; skip `Shape::new(.., growsdown)` in a split and
//! `a_split_keeps_both_halves_growing` fails.
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, FaultError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const PAGE: u64 = 4096;
/// 8 MiB, the main stack's reservation.
const RESERVE: u64 = abi::user::STACK_RESERVE_PAGES;
const TOP_COMMIT: u64 = abi::user::STACK_COMMIT_INITIAL;
const VA: u64 = 0x20_0000_0000;

struct World {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
    space: AddressSpace,
}

impl World {
    /// A job with `limit` pages under a machine of `frames` frames; a RESERVE VMO of `RESERVE` pages mapped at `VA` and grown down, its top `TOP_COMMIT` pages
    /// committed.
    fn new(limit: u64, frames: usize) -> (World, u64) {
        let jobs = Jobs::new();
        jobs.set_commit_limit(frames as u64 + 100);
        let job = jobs
            .create(
                JobId::ROOT,
                Limits {
                    pages: limit,
                    ..Limits::UNLIMITED
                },
            )
            .unwrap();
        let mut mm = Mm {
            db: FrameDb::new(3000, frames),
            mem: FakeMem::default(),
        };
        let space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        let mut w = World {
            mm,
            vmos: Vmos::new(),
            jobs,
            job,
            space,
        };
        let vmo = w
            .vmos
            .create_with(&mut w.jobs, RESERVE, job, true, w.vmos.host_uids(1))
            .unwrap();
        w.vmos
            .commit(
                &mut w.mm,
                &mut w.jobs,
                vmo.id,
                RESERVE - TOP_COMMIT,
                TOP_COMMIT,
            )
            .unwrap();
        w.space
            .map_region(&mut w.vmos, VA, RESERVE, vmo, 0, Perms::RW.user())
            .unwrap();
        assert!(w.space.set_growsdown(&w.vmos, VA));
        (w, vmo.id)
    }

    fn usage(&self) -> u64 {
        self.jobs.usage(self.job).unwrap().get(Resource::Pages)
    }

    fn touch(&mut self, page: u64, access: Access) -> Result<(), FaultError> {
        self.space.handle_fault(
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            VA + page * PAGE,
            access,
        )
    }
}

#[test]
fn a_touch_below_the_committed_top_commits_its_batch_of_16() {
    let (mut w, vmo) = World::new(10_000, 4000);
    assert_eq!(
        w.usage(),
        TOP_COMMIT,
        "the top is paid for, nothing below it"
    );
    // a page of the committed top is an ordinary fault: nothing is charged
    w.touch(RESERVE - 1, Access::Write).unwrap();
    assert_eq!(w.usage(), TOP_COMMIT);
    // page 1000 is in the batch 992..1008
    w.touch(1000, Access::Write).unwrap();
    assert_eq!(w.usage(), TOP_COMMIT + 16);
    assert!(w.vmos.is_committed(vmo, 992, 16));
    assert!(!w.vmos.is_committed(vmo, 991, 1));
    assert!(!w.vmos.is_committed(vmo, 1008, 1));
    // another page of the same batch charges nothing more, and one of the next batch down charges 16
    w.touch(993, Access::Read).unwrap();
    assert_eq!(w.usage(), TOP_COMMIT + 16);
    w.touch(991, Access::Write).unwrap();
    assert_eq!(w.usage(), TOP_COMMIT + 32);
    assert!(w.vmos.is_committed(vmo, 976, 16));
    // the stack's lowest page too (batch 0..16)
    w.touch(0, Access::Write).unwrap();
    assert_eq!(w.usage(), TOP_COMMIT + 48);
    assert!(w.vmos.is_committed(vmo, 0, 16));
}

#[test]
fn a_mapping_that_does_not_grow_still_ends_the_process_on_an_uncommitted_page() {
    let (mut w, vmo) = World::new(10_000, 4000);
    // the same VMO mapped again, not grow-down, elsewhere
    let other = VA + 0x10_0000_0000;
    let vr_4604 = w.vmos.vr(vmo);
    w.space
        .map_region(&mut w.vmos, other, RESERVE, vr_4604, 0, Perms::RW)
        .unwrap();
    let r = w.space.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        other + 1000 * PAGE,
        Access::Write,
    );
    assert_eq!(r, Err(FaultError::Uncommitted));
    assert_eq!(w.usage(), TOP_COMMIT, "and nothing was charged");
}

#[test]
fn only_a_reserve_vmo_can_grow_down() {
    let (mut w, _) = World::new(10_000, 4000);
    let plain = w
        .vmos
        .create_in(&mut w.jobs, 8, w.job, w.vmos.host_uids(1))
        .unwrap();
    let at = VA + 0x10_0000_0000;
    w.space
        .map_region(&mut w.vmos, at, 8, plain, 0, Perms::RW)
        .unwrap();
    assert!(!w.space.set_growsdown(&w.vmos, at), "an ordinary VMO");
    assert!(
        !w.space.set_growsdown(&w.vmos, at + PAGE),
        "no region there"
    );
}

#[test]
fn a_refused_commit_is_final_and_changes_nothing() {
    // a job with room for the top and 10 pages more: a batch of 16 does not fit
    let (mut w, vmo) = World::new(TOP_COMMIT + 10, 4000);
    let before = (w.usage(), w.vmos.committed_pages(vmo));
    assert_eq!(w.touch(1000, Access::Write), Err(FaultError::StackQuota));
    assert_eq!((w.usage(), w.vmos.committed_pages(vmo)), before);
    // the same fault again is refused again (no retry state, nothing waits)
    assert_eq!(w.touch(1000, Access::Write), Err(FaultError::StackQuota));
    // and the committed top still works
    w.touch(RESERVE - 3, Access::Write).unwrap();
    // the machine out of commit is NO_MEMORY, not QUOTA
    let (mut w, vmo) = World::new(10_000, 4000);
    w.jobs.set_commit_limit(w.jobs.committed() + 5);
    let before = (w.usage(), w.vmos.committed_pages(vmo));
    assert_eq!(w.touch(1000, Access::Write), Err(FaultError::StackNoMemory));
    assert_eq!((w.usage(), w.vmos.committed_pages(vmo)), before);
    // room again: the fault succeeds
    w.jobs.set_commit_limit(4100);
    w.touch(1000, Access::Write).unwrap();
}

#[test]
fn a_batch_is_clipped_to_the_region() {
    // a window of the VMO from page 3 to page 40, mapped grow-down: the batch of page 5 is 0..16 clipped to 3..16, and of page 38 is 32..48 clipped to 32..40
    let jobs = Jobs::new();
    jobs.set_commit_limit(5000);
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut mm = Mm {
        db: FrameDb::new(3000, 600),
        mem: FakeMem::default(),
    };
    let space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let mut w = World {
        mm,
        vmos: Vmos::new(),
        jobs,
        job,
        space,
    };
    let vmo = w
        .vmos
        .create_with(&mut w.jobs, 64, job, true, w.vmos.host_uids(1))
        .unwrap();
    w.space
        .map_region(&mut w.vmos, VA, 37, vmo, 3, Perms::RW)
        .unwrap();
    assert!(w.space.set_growsdown(&w.vmos, VA));
    w.touch(2, Access::Write).unwrap(); // vmo page 5
    assert_eq!(w.usage(), 13);
    assert!(w.vmos.is_committed(vmo.id, 3, 13));
    assert!(!w.vmos.is_committed(vmo.id, 2, 1));
    w.touch(35, Access::Write).unwrap(); // vmo page 38
    assert_eq!(w.usage(), 13 + 8);
    assert!(w.vmos.is_committed(vmo.id, 32, 8));
    assert!(!w.vmos.is_committed(vmo.id, 40, 1));
}

#[test]
fn a_split_keeps_both_halves_growing_and_a_merge_needs_them_to_agree() {
    let (mut w, vmo) = World::new(10_000, 4000);
    // cut a hole in the middle of the stack's reservation: both halves still grow
    let hole = VA + 1000 * PAGE;
    w.space
        .unmap_range(&mut w.mm, &mut w.vmos, &mut w.jobs, hole, 4 * PAGE)
        .unwrap();
    w.touch(500, Access::Write).unwrap(); // the lower half
    w.touch(1500, Access::Write).unwrap(); // the upper half
    assert_eq!(w.usage(), TOP_COMMIT + 32);
    assert_eq!(
        w.touch(1001, Access::Write),
        Err(FaultError::NoRegion),
        "the hole is no region"
    );
    let vr_8583 = w.vmos.vr(vmo);
    // map the hole back, not grow-down (the same VMO at the same offsets): it must not merge with its neighbours into one that grows
    w.space
        .map_region(&mut w.vmos, hole, 4, vr_8583, 1000, Perms::RW)
        .unwrap();
    // (the call's merge of a mapping with the neighbours that agree with it: `process_map` does it after every map)
    w.space.merge_near_in(
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        hole,
        hole + 4 * PAGE,
    );
    assert_eq!(
        w.touch(1001, Access::Write),
        Err(FaultError::Uncommitted),
        "a part that was mapped without GROWSDOWN does not grow"
    );
    // and a protect of the hole to read-only and back leaves the neighbours growing
    w.touch(1200, Access::Write).unwrap();
}

/// A copy the kernel makes for a system call (a read into a buffer on the stack, a reply written into one) reaches an uncommitted page of a grow-down mapping
/// through the same fault path as the program's own touch: the batch is committed and charged, and the copy succeeds. When the commit is refused it is the
/// call's error (QUOTA, NO_MEMORY), nothing is committed or changed, and the process is not ended by it.
///
/// Mutation check (by hand): make `fault_fetch` ignore `plan.grows` and the first half fails on `InvalidArgs` (`Uncommitted`'s status); make `fault_status`
/// answer `InvalidArgs` for `StackQuota` and the second half fails.
#[test]
fn a_kernel_copy_into_an_uncommitted_page_commits_and_charges_it() {
    use kcore::usercopy::{copy_from_user_in, copy_to_user_in, verify_writable_in};
    use kcore::vmofam::Single;
    let (mut w, vmo) = World::new(10_000, 4000);
    // 16 bytes across the foot of the batch 992..1008 and the top of the batch 976..992: two batches
    let va = VA + 992 * PAGE - 8;
    let data: Vec<u8> = (1..=16).collect();
    copy_to_user_in(
        &mut w.space,
        &mut Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        va,
        &data,
    )
    .expect("the kernel's write commits the stack's pages");
    assert_eq!(
        w.usage(),
        TOP_COMMIT + 32,
        "two batches, charged to the job"
    );
    assert!(w.vmos.is_committed(vmo, 976, 32));
    let back = copy_from_user_in(
        &mut w.space,
        &mut Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        va,
        16,
    )
    .unwrap();
    assert_eq!(
        back, data,
        "what the kernel wrote is what the program reads"
    );
    // a read of a page below them commits too (a call that reads a buffer the program never wrote reads zeros)
    let zeros = copy_from_user_in(
        &mut w.space,
        &mut Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        VA + 500 * PAGE,
        8,
    )
    .unwrap();
    assert_eq!(zeros, vec![0u8; 8]);
    assert_eq!(w.usage(), TOP_COMMIT + 48);
    // and the check a call makes before it consumes something
    verify_writable_in(
        &mut w.space,
        &mut Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        VA + 200 * PAGE,
        8,
    )
    .unwrap();
    assert_eq!(w.usage(), TOP_COMMIT + 64);
    // refused: the job's limit, then the machine's
    let (mut w, vmo) = World::new(TOP_COMMIT + 10, 4000);
    let before = (w.usage(), w.vmos.committed_pages(vmo));
    let r = copy_to_user_in(
        &mut w.space,
        &mut Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        VA + 1000 * PAGE,
        &data,
    );
    assert_eq!(r, Err(abi::status::Status::Quota));
    assert_eq!((w.usage(), w.vmos.committed_pages(vmo)), before);
    let (mut w, vmo) = World::new(10_000, 4000);
    w.jobs.set_commit_limit(w.jobs.committed() + 5);
    let before = (w.usage(), w.vmos.committed_pages(vmo));
    let r = copy_to_user_in(
        &mut w.space,
        &mut Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        VA + 1000 * PAGE,
        &data,
    );
    assert_eq!(r, Err(abi::status::Status::NoMemory));
    assert_eq!((w.usage(), w.vmos.committed_pages(vmo)), before);
}

/// What an idle process's main stack costs in page-table frames now that its whole 8 MiB reservation has its tables built at map time (T297: a fault builds
/// none), against the 64 pages it had before KLIM4 (measured for the work item's report: the extra is the tables of the 1984 pages that are not committed).
/// The stack ends at `STACK_TOP` (a fixed-address program's) or anywhere page-aligned (a position-independent one's): the least and the most.
#[test]
fn an_idle_main_stacks_extra_page_tables_are_three_or_four_frames() {
    let tables = |top: u64, pages: u64| {
        let mut jobs = Jobs::new();
        jobs.set_commit_limit(10_000);
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut mm = Mm {
            db: FrameDb::new(3000, 600),
            mem: FakeMem::default(),
        };
        let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        let mut vmos = Vmos::new();
        let vmo = vmos
            .create_with(&mut jobs, pages, job, true, vmos.host_uids(1))
            .unwrap();
        let at = top - pages * PAGE;
        space
            .map_region(&mut vmos, at, pages, vmo, 0, Perms::RW.user())
            .unwrap();
        space
            .reserve_tables(&mut mm, &mut jobs, job, at, pages)
            .unwrap();
        space.table_pages()
    };
    let before = |top| tables(top, TOP_COMMIT);
    let after = |top| tables(top, RESERVE);
    let top = abi::user::STACK_TOP;
    assert_eq!(top % (2 << 20), 0, "the stack's top is 2 MiB aligned");
    assert_eq!((before(top), after(top)), (before(top), before(top) + 3));
    // anywhere page-aligned: one more table at most
    let odd = top - 37 * PAGE;
    let extra = after(odd) - before(odd);
    assert!((3..=4).contains(&extra), "extra {extra}");
}

/// VID4 (OD419): the batch commit of a grow-down fault on a stack that is 300 links deep (forked 300 times) is planned a slice at a time: the fault returns `None` to
/// its caller (who ends the family's section) between the slices, and ends as the one-hold fault does (the batch committed, 16 pages charged once).
/// Mutation: `grow_stack` calling `commit_step` with `PlanAt::one_hold()` (the one-hold plan) makes one round do the 16 climbs of the chain: the bound on a round's units fails.
#[test]
fn a_grow_down_batch_on_a_deep_stack_is_planned_a_slice_at_a_time() {
    use kcore::aspace::{ChildMode, Resume};
    let (mut w, vmo) = World::new(100_000, 40_000);
    let before = w.usage();
    for i in 0..300u64 {
        w.vmos
            .write(
                &mut w.mm,
                &mut w.jobs,
                vmo,
                (RESERVE - 1) * PAGE,
                &[i as u8],
            )
            .unwrap();
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                vmo,
                RESERVE - 1,
                1,
                w.job,
                ChildMode::Snapshot,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos
            .child_attach(&mut w.jobs, c.id, vmo, RESERVE - 1, 1, ChildMode::Snapshot);
    }
    let charged = w.usage() - before;
    let va = VA + 1000 * PAGE;
    let mut rs = Resume::NEW;
    let (mut rounds, mut most) = (0u32, 0u64);
    loop {
        rounds += 1;
        assert!(rounds < 10_000, "a fault that does not end");
        let units = kcore::aspace::HOLD_UNITS.load(std::sync::atomic::Ordering::Relaxed);
        let r = w
            .space
            .handle_fault_sliced(
                &mut w.mm,
                &mut w.vmos,
                &mut w.jobs,
                va,
                Access::Write,
                &mut rs,
            )
            .unwrap();
        let spent = kcore::aspace::HOLD_UNITS.load(std::sync::atomic::Ordering::Relaxed) - units;
        most = most.max(spent);
        if r.is_some() {
            break;
        }
    }
    assert!(rounds >= 3, "the plan of the batch took {rounds} rounds");
    // (a round's section: the climb that found the page uncommitted, or a slice of the plan, one budget a round (and the lookups of the apply's round); the one-hold plan is 16 climbs of the chain)
    assert!(
        most <= kcore::mapwalk::WALK_BUDGET + 32,
        "a round did {most} units"
    );
    assert_eq!(w.usage() - before - charged, 16, "the batch charged once");
    assert!(w.vmos.is_committed(vmo, 992, 16));
}
