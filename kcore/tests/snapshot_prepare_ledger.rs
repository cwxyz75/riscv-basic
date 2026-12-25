//! T401: between `child_prepare` and `child_attach` of a SNAPSHOT, the pages the child paid ahead for its hidden node's frames (`hidden_frames_paid`)
//! are in the job's usage; the family's published `charged` must count them, or the frame ledger's L2 (`pages_used == charged + dma`) fails for any audit
//! that lands in that window (a refused attach holds the child, charged, across a wait).
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;

fn world() -> (Mm<FakeMem>, Vmos, Jobs, JobId, u64) {
    let mut mm = Mm {
        db: FrameDb::new(4000, 200),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_n(3).unwrap();
    let src = vmos
        .create_in(&mut jobs, 1, job, vmos.host_uids(1))
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[7u8; 4096])
        .unwrap();
    (mm, vmos, jobs, job, src.id)
}

fn agrees(vmos: &mut Vmos, jobs: &Jobs, job: JobId, what: &str) {
    let t = vmos.totals();
    assert_eq!(t, vmos.recount(), "{what}: totals agree with a recount");
    assert_eq!(t, vmos.recount_by_walks(), "{what}: and with the walks");
    assert_eq!(
        jobs.usage(job).unwrap().pages,
        t.charged,
        "{what}: the job's pages are what the VMOs are charged (L2)"
    );
}

#[test]
fn a_prepared_snapshot_child_is_charged_for_the_frames_it_paid_ahead() {
    let (_mm, mut vmos, mut jobs, job, src) = world();
    agrees(&mut vmos, &jobs, job, "before");
    let child = vmos
        .child_prepare(
            &mut jobs,
            src,
            0,
            1,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    agrees(&mut vmos, &jobs, job, "prepared, not attached");
    vmos.child_attach(&mut jobs, child.id, src, 0, 1, ChildMode::Snapshot);
    agrees(&mut vmos, &jobs, job, "attached");
}

#[test]
fn a_prepared_snapshot_child_released_unattached_gives_everything_back() {
    let (mut mm, mut vmos, mut jobs, job, src) = world();
    let child = vmos
        .child_prepare(
            &mut jobs,
            src,
            0,
            1,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    agrees(&mut vmos, &jobs, job, "prepared");
    let _ = vmos.release(&mut mm, &mut jobs, child.id);
    agrees(&mut vmos, &jobs, job, "released unattached");
}
