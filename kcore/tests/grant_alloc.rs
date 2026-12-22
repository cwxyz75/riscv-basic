//! STR2: `pager_attach_grants` makes the room for its "gone" note (`reserve_gone`) before it changes the VMO: with the allocation failing, `attach_grants` answers `NoMemory` and the VMO is
//! as it was (no granter, no limit); with memory it then succeeds. Evidence for the `NO_MEMORY` row of `pager_attach_grants` in `docs/reference/syscall-tests.tsv`.
use kcore::aspace::{FileAt, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::object::ObjId;
use kcore::Mm;

mod common;
use common::FakeMem;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

#[test]
fn an_attach_that_cannot_make_its_note_room_changes_nothing() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 600),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut vmos = Vmos::new();
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_in(&mut jobs, 4, j, vmos.host_uids(1))
        .unwrap()
        .id;
    vmos.set_resizable(id);
    let mut at = FileAt::NEW;
    while !vmos
        .set_content_size_step(&mut mm, &mut jobs, id, 100, 1, &mut at)
        .unwrap()
    {}
    let mut n = 1;
    loop {
        failalloc::start(n);
        failalloc::arm();
        let r = vmos.attach_grants(id, (1, ObjId::NONE), (5, &mut 1));
        let reached = failalloc::disarm() >= n;
        failalloc::start(0);
        match r {
            Err(VmoError::NoMemory) => {
                assert_eq!(vmos.granter_of(id), None, "failure {n}: no granter");
                assert_eq!(vmos.file_limit(id), Some(u64::MAX), "failure {n}: no limit");
                assert!(
                    !vmos.has_file(id),
                    "failure {n}: no file record (STR18: the attach makes it)"
                );
            }
            Ok(()) => {
                assert!(
                    !reached,
                    "an attach that reached the failing allocation succeeded"
                );
                assert_eq!(vmos.file_limit(id), Some(4096));
                assert!(vmos.has_file(id));
                break;
            }
            Err(e) => panic!("failure {n}: {e:?}"),
        }
        n += 1;
        assert!(n < 50);
    }
    assert!(n > 1, "the attach allocates: the test saw a failure");
}

/// STR4: the leaf a grant of a trapped file builds is the only allocation of `pager_grant`; with it failing the call answers `NoMemory`, charges nothing and grants nothing, and with memory it succeeds. Evidence
/// for the `NO_MEMORY` row of `pager_grant`.
#[test]
fn a_trapped_grant_that_cannot_build_its_leaf_grants_nothing_and_charges_nothing() {
    let mut jobs = Jobs::new();
    let mut vmos = Vmos::new();
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_pager_file_in(
            &mut jobs,
            j,
            (7, None),
            1,
            (8 * 4096, 1),
            vmos.host_uids(1),
            0,
        )
        .unwrap()
        .id;
    assert!(vmos.set_trap_dirty(id));
    let held = |jobs: &Jobs| {
        jobs.usage(j)
            .unwrap()
            .get(kcore::job::Resource::KernelBytes)
    };
    let base = held(&jobs);
    let mut n = 1;
    loop {
        failalloc::start(n);
        failalloc::arm();
        let r = vmos.trap_grant(&mut jobs, id, 7, (300, 301));
        let reached = failalloc::disarm() >= n;
        failalloc::start(0);
        match r {
            Err(VmoError::NoMemory) => {
                assert_eq!(vmos.granted_pages(id), 0, "failure {n}: nothing granted");
                assert_eq!(held(&jobs), base, "failure {n}: nothing charged");
            }
            Ok(1) => {
                assert!(
                    !reached,
                    "a grant that reached the failing allocation succeeded"
                );
                assert_eq!(vmos.granted_pages(id), 1);
                break;
            }
            other => panic!("failure {n}: {other:?}"),
        }
        n += 1;
        assert!(n < 50);
    }
    assert!(n > 1, "the grant allocates: the test saw a failure");
}
