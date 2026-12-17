//! VID4 (OD418 (3)): the walks that finished in one hold are counted (`CHAIN_ONE_HOLDS`, `debug_stat` 395). In a process of its own: the counter is global. A walk
//! that no change interrupts is a count of 0 holds of its own (the slices' ends are not holds); one that is interrupted twice is one hold; and a caller that never slices (`Vmos::shows`, `Vmos::read`) is not counted.
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, Resume, Vmos, CHAIN_ONE_HOLDS};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;
use std::sync::atomic::Ordering::Relaxed;

#[test]
fn only_a_walk_that_restarted_twice_is_counted_as_a_hold() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 60_000),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_one().unwrap();
    let root = vmos
        .create_in(&mut jobs, 2, job, vmos.host_uids(1))
        .unwrap();
    vmos.write(&mut mm, &mut jobs, root.id, 0, &[1]).unwrap();
    let mut bottom = root;
    for _ in 0..300 {
        vmos.reserve_n(2).unwrap();
        let c = vmos
            .child_prepare(
                &mut jobs,
                bottom.id,
                0,
                2,
                job,
                ChildMode::Private,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, c.id, bottom.id, 0, 2, ChildMode::Private);
        bottom = c;
    }
    // (no change between the slices: three slices, no hold)
    let before = CHAIN_ONE_HOLDS.load(Relaxed);
    let mut rs = Resume::NEW;
    while vmos.shows_step(bottom.id, 0, &mut rs).is_none() {}
    assert_eq!(rs.restarts(), 0);
    assert_eq!(
        CHAIN_ONE_HOLDS.load(Relaxed),
        before,
        "a walk that was not interrupted is no hold"
    );
    // (a change after each of the first two slices: the third finishes in one hold)
    let mut rs = Resume::NEW;
    loop {
        if vmos.shows_step(bottom.id, 0, &mut rs).is_some() {
            break;
        }
        vmos.reserve_n(2).unwrap();
        let c = vmos
            .child_prepare(
                &mut jobs,
                bottom.id,
                0,
                2,
                job,
                ChildMode::Private,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, c.id, bottom.id, 0, 2, ChildMode::Private);
    }
    assert_eq!(rs.restarts(), 2);
    assert_eq!(
        CHAIN_ONE_HOLDS.load(Relaxed),
        before + 1,
        "the interrupted walk is one hold"
    );
    // (review S3: the callers that never slice, a read in one hold and a fresh `shows`, are not the count of walks the family's changes made hold)
    let mid = CHAIN_ONE_HOLDS.load(Relaxed);
    let _ = vmos.shows(bottom.id, 0);
    let mut out = [0u8; 1];
    vmos.read(&mut mm, bottom.id, 0, &mut out).unwrap();
    assert_eq!(
        CHAIN_ONE_HOLDS.load(Relaxed),
        mid,
        "an unsliced caller is no hold of the count"
    );
}
