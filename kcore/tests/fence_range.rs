//! NR2 (OD419): a VMO held by a range call (a decommit, a shrink, a memory-pressure drop) has one holder at a time, a walk's or a range call's, that names its
//! thread; a call it refuses posts the fence's need and sleeps on it (`kcore::fence`), and the hold's end bumps the VMO's own end counter and wakes exactly the
//! sleepers of that VMO. These run the real `Vmos` with the fence's own rules over its `Vec` list (`fence_model` runs the interleavings).
mod common;
use common::FakeMem;
use kcore::aspace::{VmoError, VmoRef, Vmos, FENCE_PAGER};
use kcore::fence::{collect, join, Join, VecSleepers};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;

fn world() -> (Mm<FakeMem>, Vmos, Jobs, JobId) {
    let jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    (
        Mm {
            db: FrameDb::new(6000, 3000),
            mem: FakeMem::default(),
        },
        Vmos::new(),
        jobs,
        job,
    )
}

fn make(vmos: &mut Vmos, jobs: &mut Jobs, job: JobId, pages: u64) -> VmoRef {
    vmos.create_with(jobs, pages, job, true, vmos.host_uids(1))
        .unwrap()
}

/// Run a refused call's side of the fence on `vmos`: the refusal's need, then the join in one hold. What the join did.
fn refused_and_joined(vmos: &mut Vmos, list: &mut VecSleepers, rec: usize, vmo: VmoRef) -> Join {
    let need = vmos.take_need().expect("the refusal posted a need");
    assert_eq!(need.pager, FENCE_PAGER);
    assert_eq!(need.vmo, vmo);
    join(list, rec, vmos.holder_view(need.vmo), need.page)
}

/// A decommit under way names its holder; the calls it refuses post a need for the VMO, join its sleepers lending to the holder's thread, and are woken by the
/// end of that VMO's hold and by no other's.
#[test]
fn a_range_holder_is_named_and_wakes_exactly_the_sleepers_of_its_vmo() {
    let (mut mm, mut vmos, mut jobs, job) = world();
    let (a, b) = (
        make(&mut vmos, &mut jobs, job, 300),
        make(&mut vmos, &mut jobs, job, 300),
    );
    vmos.set_resizable(a.id);
    vmos.set_logger(7);
    assert_eq!(vmos.range_begin(&mut jobs, a.id, 0, 300, None), Ok(true));
    // a walk over the other VMO of the family
    vmos.set_logger(8);
    vmos.protect_begin(b.id).unwrap();
    assert_eq!(vmos.holder_view(a).map(|v| v.1), Some(Some(Some(7))));
    assert_eq!(vmos.holder_view(b).map(|v| v.1), Some(Some(Some(8))));
    // the calls the decommit refuses post its need (a second decommit, a resize, a child, a walk of its own)
    let mut list = VecSleepers::default();
    let mut sleepers = Vec::new();
    for (i, what) in ["a second decommit", "a resize", "a walk"]
        .iter()
        .enumerate()
    {
        let r = match i {
            0 => vmos.range_begin(&mut jobs, a.id, 0, 10, None).map(|_| ()),
            1 => vmos
                .range_begin(&mut jobs, a.id, 10, 300, Some(10))
                .map(|_| ()),
            _ => vmos.protect_begin(a.id),
        };
        assert_eq!(r, Err(VmoError::Busy), "{what}");
        if i == 0 || i == 1 {
            // (the callers of `range_begin` post, as `ksys::range_begin` does)
            assert!(vmos.busy_for_call(a.id), "{what}");
        }
        let rec = list.make(10 + i as u64, a);
        sleepers.push(rec);
        assert_eq!(
            refused_and_joined(&mut vmos, &mut list, rec, a),
            Join::Joined(Some(7)),
            "{what}"
        );
    }
    // a sleeper of the other VMO
    assert!(vmos.busy_for_call(b.id));
    let rb = list.make(20, b);
    assert_eq!(
        refused_and_joined(&mut vmos, &mut list, rb, b),
        Join::Joined(Some(8))
    );
    // the decommit ends (the VMO's counter moves in the hold that lets go): its sleepers are collected, the other VMO's is not
    vmos.range_end(&mut mm, &mut jobs, a.id, true);
    let mut out = [0u64; 16];
    let n = collect(&mut list, &[a], &mut out);
    assert_eq!(n, 3);
    assert!(sleepers.iter().all(|&r| list.woken(r) && !list.linked(r)));
    assert!(
        list.linked(rb) && !list.woken(rb),
        "the other VMO's hold is up still"
    );
    // (the walk of the other VMO is not over: a sleeper arriving at a's end finds nothing to wait for)
    assert_eq!(vmos.holder_view(a).map(|v| v.1), Some(None));
    // a sleeper whose call was refused before the end and joins after it does not sleep
    let late = list.make(30, a);
    assert_eq!(
        join(&mut list, late, vmos.holder_view(a), 0),
        Join::Ended,
        "the counter moved since the refusal"
    );
    assert!(!list.linked(late));
    // and one that arrives with the counter as it is now, with nothing holding the VMO, is told so
    let (now, _) = vmos.holder_view(a).unwrap();
    assert_eq!(
        join(&mut list, late, vmos.holder_view(a), now),
        Join::NoWalk
    );
    // the walk's own end wakes the other
    vmos.protect_end(b.id);
    assert_eq!(collect(&mut list, &[b], &mut out), 1);
    assert!(list.woken(rb));
}

/// A range call and a walk exclude each other, and a refused walk's begin posts the need: one holder at a time.
#[test]
fn a_range_call_and_a_walk_exclude_each_other() {
    let (mut mm, mut vmos, mut jobs, job) = world();
    let a = make(&mut vmos, &mut jobs, job, 300);
    vmos.set_logger(5);
    vmos.protect_begin(a.id).unwrap();
    assert_eq!(
        vmos.range_begin(&mut jobs, a.id, 0, 300, None),
        Err(VmoError::Busy),
        "a range call is refused by a walk"
    );
    vmos.protect_end(a.id);
    assert_eq!(vmos.range_begin(&mut jobs, a.id, 0, 300, None), Ok(true));
    assert_eq!(
        vmos.protect_begin(a.id),
        Err(VmoError::Busy),
        "a walk's begin is refused by a range call"
    );
    let need = vmos
        .take_need()
        .expect("a refused begin posts the fence's need");
    assert_eq!((need.pager, need.vmo), (FENCE_PAGER, a));
    vmos.range_end(&mut mm, &mut jobs, a.id, true);
    vmos.protect_begin(a.id).unwrap();
    vmos.protect_end(a.id);
}

/// A range holder that is the idle hart's pass names no thread (`set_range_unlendable`): a waiter joins it with nobody to lend to.
#[test]
fn an_idle_passes_hold_is_slept_on_without_a_thread_to_lend_to() {
    let (mut mm, mut vmos, mut jobs, job) = world();
    let a = make(&mut vmos, &mut jobs, job, 300);
    vmos.set_logger(3);
    assert_eq!(vmos.range_begin(&mut jobs, a.id, 0, 64, None), Ok(true));
    vmos.set_range_unlendable(a.id);
    assert_eq!(vmos.holder_view(a).map(|v| v.1), Some(Some(None)));
    assert!(vmos.busy_for_call(a.id));
    let mut list = VecSleepers::default();
    let rec = list.make(4, a);
    assert_eq!(
        refused_and_joined(&mut vmos, &mut list, rec, a),
        Join::Joined(None)
    );
    vmos.range_end(&mut mm, &mut jobs, a.id, true);
    let mut out = [0u64; 16];
    assert_eq!(collect(&mut list, &[a], &mut out), 1);
}

/// A hold that frees its VMO at its end still wakes its sleepers: the sleepers are keyed by the `VmoRef`, which outlives the VMO, and a sleeper that comes
/// after the VMO went finds it gone, which is an end.
#[test]
fn a_hold_that_frees_its_vmo_at_the_end_still_wakes_its_sleepers() {
    let (mut mm, mut vmos, mut jobs, job) = world();
    let a = make(&mut vmos, &mut jobs, job, 300);
    vmos.set_logger(6);
    assert_eq!(vmos.range_begin(&mut jobs, a.id, 0, 300, None), Ok(true));
    // the creator's handle goes while the call is under way: the call's own reference keeps the VMO
    vmos.release(&mut mm, &mut jobs, a.id).unwrap();
    assert!(vmos.holder_view(a).is_some());
    assert!(vmos.busy_for_call(a.id));
    let mut list = VecSleepers::default();
    let rec = list.make(1, a);
    assert_eq!(
        refused_and_joined(&mut vmos, &mut list, rec, a),
        Join::Joined(Some(6))
    );
    // the end drops the last reference: the VMO is gone
    vmos.range_end(&mut mm, &mut jobs, a.id, true);
    assert_eq!(vmos.holder_view(a), None, "the VMO went with its hold");
    let mut out = [0u64; 16];
    assert_eq!(
        collect(&mut list, &[a], &mut out),
        1,
        "its sleeper is still found, by the ref"
    );
    let late = list.make(2, a);
    assert_eq!(
        join(&mut list, late, vmos.holder_view(a), 0),
        Join::Ended,
        "a sleeper that comes after finds the VMO gone"
    );
}

/// A refusal posted in a later hold than the one that judged it (a supply's sides) posts even when the hold has ended between: the join then answers at once and the
/// call is made again, and the user never sees the RETRY (`Vmos::post_for_call`); a VMO that is gone posts nothing.
#[test]
fn a_refusal_posted_after_its_hold_ended_still_posts_and_the_join_answers_at_once() {
    let (mut mm, mut vmos, mut jobs, job) = world();
    let a = make(&mut vmos, &mut jobs, job, 300);
    vmos.set_logger(7);
    assert_eq!(vmos.range_begin(&mut jobs, a.id, 0, 300, None), Ok(true));
    // (the hold ends between the judging and the posting)
    vmos.range_end(&mut mm, &mut jobs, a.id, true);
    vmos.post_for_call(a.id);
    let need = vmos
        .take_need()
        .expect("posted although the hold had ended");
    let mut list = VecSleepers::default();
    let rec = list.make(10, a);
    let j = join(&mut list, rec, vmos.holder_view(need.vmo), need.page);
    assert!(
        matches!(j, Join::NoWalk | Join::Ended),
        "no sleeper for a hold that is over: {j:?}"
    );
    vmos.post_for_call(a.id + 1000);
    assert!(vmos.take_need().is_none(), "no VMO, no need");
}
