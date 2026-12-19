//! OMM2: the walker of a fenced VMO is set in the hold that puts the fence up, from the section's logger (the thread the section runs for), and goes only
//! when the thread that set it clears it: a second walk that took the VMO over keeps its own.
use kcore::aspace::Vmos;
use kcore::job::{JobId, Jobs, Limits};

fn two_vmos() -> (Vmos, u64, u64) {
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_n(2).unwrap();
    let a = vmos
        .create_in(&mut jobs, 4, job, vmos.host_uids(1))
        .unwrap();
    let b = vmos
        .create_in(&mut jobs, 4, job, vmos.host_uids(1))
        .unwrap();
    (vmos, a.id, b.id)
}

#[test]
fn the_fence_up_sets_the_sections_thread_as_walker_and_its_end_clears_it() {
    let (mut vmos, a, b) = two_vmos();
    assert_eq!(vmos.walker(vmos.vr(a)), None);
    // a section nobody set a logger for (a host store) puts up no walker
    vmos.protect_begin(a).unwrap();
    assert_eq!(vmos.walker(vmos.vr(a)), None);
    vmos.protect_end(a);
    // the section runs for thread 7: its fence's walker is 7
    vmos.set_logger(7);
    vmos.protect_begin(a).unwrap();
    assert_eq!(vmos.walker(vmos.vr(a)), Some(7));
    assert_eq!(vmos.walker(vmos.vr(b)), None, "only the fenced VMO");
    vmos.protect_end(a);
    // the walk ended: its walker stays until its end has collected the sleepers and clears it; another thread's clear does nothing
    assert_eq!(vmos.walker(vmos.vr(a)), Some(7));
    vmos.clear_walker(vmos.vr(a), 8);
    assert_eq!(vmos.walker(vmos.vr(a)), Some(7));
    // a second walk, thread 9's, takes the VMO over before 7's end clears: 7's clear leaves 9's walker
    vmos.set_logger(9);
    vmos.protect_begin(a).unwrap();
    assert_eq!(vmos.walker(vmos.vr(a)), Some(9));
    vmos.clear_walker(vmos.vr(a), 7);
    assert_eq!(vmos.walker(vmos.vr(a)), Some(9));
    vmos.protect_end(a);
    vmos.clear_walker(vmos.vr(a), 9);
    assert_eq!(vmos.walker(vmos.vr(a)), None);
    // `set_walker` for a holder that puts a fence up another way
    vmos.set_walker(b, 11);
    assert_eq!(vmos.walker(vmos.vr(b)), Some(11));
    vmos.clear_walker(vmos.vr(b), 11);
    assert_eq!(vmos.walker(vmos.vr(b)), None);
}

/// VID1 review: a ref whose id names another VMO (the place made again, VID2) has no walker, and its clear leaves the other's alone.
#[test]
fn a_ref_of_another_uid_has_no_walker_and_clears_none() {
    let (mut vmos, a, _b) = two_vmos();
    vmos.set_walker(a, 7);
    let live = vmos.vr(a);
    let stale = kcore::aspace::VmoRef {
        id: a,
        uid: live.uid + 1_000_000,
    };
    assert_eq!(vmos.walker(live), Some(7));
    assert_eq!(vmos.walker(stale), None, "the uid is not the place's");
    vmos.clear_walker(stale, 7);
    assert_eq!(
        vmos.walker(live),
        Some(7),
        "a stale clear leaves the walker"
    );
    vmos.clear_walker(live, 7);
    assert_eq!(vmos.walker(live), None);
}
