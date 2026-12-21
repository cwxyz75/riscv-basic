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
        let r = vmos.attach_grants(id, (1, ObjId::NONE), 5);
        let reached = failalloc::disarm() >= n;
        failalloc::start(0);
        match r {
            Err(VmoError::NoMemory) => {
                assert_eq!(vmos.granter_of(id), None, "failure {n}: no granter");
                assert_eq!(vmos.file_limit(id), Some(u64::MAX), "failure {n}: no limit");
            }
            Ok(()) => {
                assert!(
                    !reached,
                    "an attach that reached the failing allocation succeeded"
                );
                assert_eq!(vmos.file_limit(id), Some(4096));
                break;
            }
            Err(e) => panic!("failure {n}: {e:?}"),
        }
        n += 1;
        assert!(n < 50);
    }
    assert!(n > 1, "the attach allocates: the test saw a failure");
}
