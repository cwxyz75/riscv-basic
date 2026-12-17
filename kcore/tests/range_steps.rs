//! T207 PR 3a: a decommit or shrink goes a batch at a time (`range_begin`, `range_step`, `range_free`, `range_end`). Between two steps anything else
//! may run: the ledger is exact after every step, the VMO is busy to the calls that would race the cursor, a fault ahead of the cursor is taken
//! away later and one behind it stays, and what the one-shot call did the stepped call does.
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, VmoError, Vmos, RANGE_STEP};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagemap::LEAF_BYTES;
use kcore::Mm;

const PAGE: u64 = 4096;

fn world() -> (Mm<FakeMem>, Vmos, Jobs) {
    (
        Mm {
            db: FrameDb::new(6000, 3000),
            mem: FakeMem::default(),
        },
        Vmos::new(),
        Jobs::new(),
    )
}

fn used(jobs: &Jobs, job: JobId, r: Resource) -> u64 {
    jobs.usage(job).unwrap().get(r)
}

/// Make page `p` of a RESERVE VMO hold `v`: commit it (that is what charges it), then write.
fn put(mm: &mut Mm<FakeMem>, vmos: &mut Vmos, jobs: &mut Jobs, id: u64, p: u64, v: u8) {
    vmos.commit(mm, jobs, id, p, 1).unwrap();
    vmos.write(mm, jobs, id, p * PAGE, &[v]).unwrap();
}

/// The two ledger lines every step keeps exact: pages charged are the pages the VMOs are charged for (OD192), and kernel bytes are leaves held.
fn exact(vmos: &Vmos, jobs: &Jobs, job: JobId) {
    assert_eq!(used(jobs, job, Resource::Pages), vmos.charged_pages());
    assert_eq!(
        used(jobs, job, Resource::KernelBytes),
        vmos.index_bytes_of_job(job)
    );
}

/// Run the steps of a begun call, checking the ledger after each; `between` runs after every step but the last. Returns the steps taken.
fn run(
    mm: &mut Mm<FakeMem>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    job: JobId,
    id: u64,
    mut between: impl FnMut(&mut Mm<FakeMem>, &mut Vmos, &mut Jobs),
) -> usize {
    let mut batch = [0u64; RANGE_STEP];
    let mut steps = 0;
    loop {
        let st = vmos
            .range_step(jobs, id, &mut batch, &|_, _| false)
            .unwrap();
        assert!(st.n <= RANGE_STEP && st.next >= st.lo);
        vmos.range_free(mm, &batch[..st.n]);
        assert!(vmos.frames_held() <= vmos.charged_pages());
        steps += 1;
        exact(vmos, jobs, job);
        assert!(st.err.is_none());
        if st.done {
            vmos.range_end(mm, jobs, id, true);
            return steps;
        }
        between(mm, vmos, jobs);
    }
}

#[test]
fn a_big_decommit_takes_many_steps_and_the_ledger_is_exact_after_each() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_with(&mut jobs, 600, job, true, vmos.host_uids(1))
        .unwrap();
    for p in 0..600u64 {
        put(&mut mm, &mut vmos, &mut jobs, id.id, p, 1);
    }
    assert_eq!(vmos.range_begin(&mut jobs, id.id, 100, 500, None), Ok(true));
    let steps = run(&mut mm, &mut vmos, &mut jobs, job, id.id, |_, _, _| {});
    assert_eq!(steps, 400usize.div_ceil(RANGE_STEP));
    assert_eq!(used(&jobs, job, Resource::Pages), 200);
    assert!(!vmos.is_busy(id.id));
    let mut b = [9u8];
    vmos.read(&mut mm, id.id, 300 * PAGE, &mut b).unwrap();
    assert_eq!(b, [0], "a decommitted page reads zeros");
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    vmos.drain_all(&mut mm, &mut jobs);
    assert_eq!(used(&jobs, job, Resource::Pages), 0);
    assert_eq!(used(&jobs, job, Resource::KernelBytes), 0);
}

#[test]
fn a_busy_vmo_refuses_what_would_race_the_cursor_and_the_end_frees_it() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_with(&mut jobs, 300, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    for p in 0..300u64 {
        put(&mut mm, &mut vmos, &mut jobs, id.id, p, 1);
    }
    assert_eq!(vmos.range_begin(&mut jobs, id.id, 0, 300, None), Ok(true));
    assert!(vmos.is_busy(id.id));
    assert_eq!(
        vmos.range_begin(&mut jobs, id.id, 0, 10, None),
        Err(VmoError::Busy)
    );
    assert_eq!(
        vmos.range_begin(&mut jobs, id.id, 10, 300, Some(10)),
        Err(VmoError::Busy)
    );
    assert_eq!(
        vmos.child_prepare(
            &mut jobs,
            id.id,
            0,
            10,
            job,
            ChildMode::Private,
            vmos.host_uids(2)
        ),
        Err(VmoError::Busy)
    );
    // (a refusal changed nothing: the size is still 300)
    assert_eq!(vmos.pages(id.id), Some(300));
    // one step, then the caller ends the call (an error elsewhere): the VMO is free and what went stays gone
    let mut batch = [0u64; RANGE_STEP];
    let st = vmos
        .range_step(&mut jobs, id.id, &mut batch, &|_, _| false)
        .unwrap();
    vmos.range_free(&mut mm, &batch[..st.n]);
    vmos.range_end(&mut mm, &mut jobs, id.id, true);
    assert!(!vmos.is_busy(id.id));
    exact(&vmos, &jobs, job);
    assert_eq!(used(&jobs, job, Resource::Pages), 300 - RANGE_STEP as u64);
    assert_eq!(vmos.range_begin(&mut jobs, id.id, 0, 10, None), Ok(true));
    vmos.range_end(&mut mm, &mut jobs, id.id, true);
}

#[test]
fn a_fault_ahead_of_the_cursor_goes_with_the_rest_and_one_behind_stays() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_with(&mut jobs, 400, job, true, vmos.host_uids(1))
        .unwrap();
    for p in 0..200u64 {
        put(&mut mm, &mut vmos, &mut jobs, id.id, p, 1);
    }
    assert_eq!(vmos.range_begin(&mut jobs, id.id, 0, 400, None), Ok(true));
    let mut n = 0;
    run(
        &mut mm,
        &mut vmos,
        &mut jobs,
        job,
        id.id,
        |mm, vmos, jobs| {
            n += 1;
            if n == 1 {
                // (the cursor is at 64: page 0 is behind it, page 390 far ahead)
                put(mm, vmos, jobs, id.id, 0, 7);
                put(mm, vmos, jobs, id.id, 390, 8);
            }
        },
    );
    let mut b = [0u8];
    vmos.read(&mut mm, id.id, 0, &mut b).unwrap();
    assert_eq!(b, [7], "behind the cursor the refault stays");
    vmos.read(&mut mm, id.id, 390 * PAGE, &mut b).unwrap();
    assert_eq!(b, [0], "ahead of it the page was taken with the range");
    assert_eq!(used(&jobs, job, Resource::Pages), 1);
}

#[test]
fn a_sparse_range_gives_every_leaf_back_exactly() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_with(&mut jobs, 64 * 40, job, true, vmos.host_uids(1))
        .unwrap();
    for k in 0..40u64 {
        put(&mut mm, &mut vmos, &mut jobs, id.id, k * 64, 1);
    }
    assert_eq!(used(&jobs, job, Resource::KernelBytes), 40 * LEAF_BYTES);
    assert_eq!(
        vmos.range_begin(&mut jobs, id.id, 64 * 5, 64 * 35, None),
        Ok(true)
    );
    let steps = run(&mut mm, &mut vmos, &mut jobs, job, id.id, |_, _, _| {});
    assert!(steps >= 30 / RANGE_STEP.min(30));
    assert_eq!(used(&jobs, job, Resource::KernelBytes), 10 * LEAF_BYTES);
    assert_eq!(used(&jobs, job, Resource::Pages), 10);
}

#[test]
fn a_child_window_decommit_in_steps_makes_holes_that_read_zeros() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = vmos
        .create_in(&mut jobs, 300, job, vmos.host_uids(1))
        .unwrap();
    for p in 0..300u64 {
        vmos.write(&mut mm, &mut jobs, src.id, p * PAGE, &[5])
            .unwrap();
    }
    let c = vmos
        .child_prepare(
            &mut jobs,
            src.id,
            0,
            300,
            job,
            ChildMode::Private,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src.id, 0, 300, ChildMode::Private);
    assert_eq!(vmos.range_begin(&mut jobs, c.id, 10, 290, None), Ok(true));
    let steps = run(&mut mm, &mut vmos, &mut jobs, job, c.id, |_, _, _| {});
    assert!(steps >= 280 / RANGE_STEP);
    let mut b = [1u8];
    vmos.read(&mut mm, c.id, 100 * PAGE, &mut b).unwrap();
    assert_eq!(b, [0], "a hole shadows the parent's page");
    vmos.read(&mut mm, c.id, 5 * PAGE, &mut b).unwrap();
    assert_eq!(b, [5], "outside the range the parent still shows");
    // the parent's pages are untouched
    vmos.read(&mut mm, src.id, 100 * PAGE, &mut b).unwrap();
    assert_eq!(b, [5]);
}

#[test]
fn a_hole_in_a_child_needs_no_charge_because_the_children_index_was_paid_for_when_it_was_made() {
    let (mut mm, mut vmos, mut jobs) = world();
    let mut lim = Limits::UNLIMITED;
    lim.pages = 64 * 30 * 2 + 40; // the source and the child, each charged whole (OD192), and a little over
    let job = jobs.create(JobId::ROOT, lim).unwrap();
    let src = vmos
        .create_in(&mut jobs, 64 * 30, job, vmos.host_uids(1))
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[1]).unwrap();
    let c = vmos
        .child_prepare(
            &mut jobs,
            src.id,
            0,
            64 * 30,
            job,
            ChildMode::Private,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src.id, 0, 64 * 30, ChildMode::Private);
    let before = (
        used(&jobs, job, Resource::Pages),
        used(&jobs, job, Resource::KernelBytes),
    );
    assert_eq!(
        vmos.range_begin(&mut jobs, c.id, 0, 64 * 30, None),
        Ok(true)
    );
    let mut batch = [0u64; RANGE_STEP];
    loop {
        let st = vmos
            .range_step(&mut jobs, c.id, &mut batch, &|_, _| false)
            .unwrap();
        vmos.range_free(&mut mm, &batch[..st.n]);
        exact(&vmos, &jobs, job);
        assert_eq!(
            st.err, None,
            "a hole is never refused: its leaf is paid for"
        );
        if st.done {
            break;
        }
    }
    vmos.range_end(&mut mm, &mut jobs, c.id, true);
    assert!(!vmos.is_busy(c.id));
    assert_eq!(
        (
            used(&jobs, job, Resource::Pages),
            used(&jobs, job, Resource::KernelBytes)
        ),
        before,
        "holes changed no charge"
    );
}

#[test]
fn a_shrink_in_steps_sets_the_size_at_once_and_clears_the_tail() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_with(&mut jobs, 400, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    for p in 0..400u64 {
        put(&mut mm, &mut vmos, &mut jobs, id.id, p, 1);
    }
    assert_eq!(
        vmos.range_begin(&mut jobs, id.id, 100, 400, Some(100)),
        Ok(true)
    );
    assert_eq!(vmos.pages(id.id), Some(100), "the new size holds at once");
    let mut b = [0u8];
    assert!(vmos.read(&mut mm, id.id, 200 * PAGE, &mut b).is_err());
    run(&mut mm, &mut vmos, &mut jobs, job, id.id, |_, _, _| {});
    assert_eq!(used(&jobs, job, Resource::Pages), 100);
    // growing: no busy, the size changes
    assert_eq!(
        vmos.range_begin(&mut jobs, id.id, 100, 100, Some(300)),
        Ok(false)
    );
    assert_eq!(vmos.pages(id.id), Some(300));
    assert!(!vmos.is_busy(id.id));
}

#[test]
fn the_stepped_call_equals_the_one_shot_call() {
    for (first, end) in [(0u64, 700u64), (3, 4), (60, 200), (64, 128), (699, 700)] {
        let mut out = Vec::new();
        for stepped in [false, true] {
            let (mut mm, mut vmos, mut jobs) = world();
            let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
            let id = vmos
                .create_with(&mut jobs, 700, job, true, vmos.host_uids(1))
                .unwrap();
            for p in (0..700u64).step_by(3) {
                put(&mut mm, &mut vmos, &mut jobs, id.id, p, 1);
            }
            if stepped {
                assert_eq!(
                    vmos.range_begin(&mut jobs, id.id, first, end, None),
                    Ok(true)
                );
                run(&mut mm, &mut vmos, &mut jobs, job, id.id, |_, _, _| {});
            } else {
                vmos.decommit(&mut mm, &mut jobs, id.id, first, end - first)
                    .unwrap();
            }
            out.push((
                used(&jobs, job, Resource::Pages),
                used(&jobs, job, Resource::KernelBytes),
                mm.db.free_count(),
            ));
        }
        assert_eq!(out[0], out[1], "range {first}..{end}");
    }
}

#[test]
fn a_shrink_that_stops_short_gives_the_size_back() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_with(&mut jobs, 300, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    for p in 0..300u64 {
        put(&mut mm, &mut vmos, &mut jobs, id.id, p, 1);
    }
    assert_eq!(
        vmos.range_begin(&mut jobs, id.id, 100, 300, Some(100)),
        Ok(true)
    );
    let mut batch = [0u64; RANGE_STEP];
    let st = vmos
        .range_step(&mut jobs, id.id, &mut batch, &|_, _| false)
        .unwrap();
    vmos.range_free(&mut mm, &batch[..st.n]);
    vmos.range_end(&mut mm, &mut jobs, id.id, false); // (the next step found no memory for its locks)
    assert_eq!(
        vmos.pages(id.id),
        Some(300),
        "no tail is left past the size"
    );
    exact(&vmos, &jobs, job);
    // a repeat finishes the job
    vmos.set_size(&mut mm, &mut jobs, id.id, 100).unwrap();
    assert_eq!(vmos.pages(id.id), Some(100));
    assert_eq!(used(&jobs, job, Resource::Pages), 100);
    vmos.set_size(&mut mm, &mut jobs, id.id, 300).unwrap();
    let mut b = [9u8];
    vmos.read(&mut mm, id.id, 250 * PAGE, &mut b).unwrap();
    assert_eq!(b, [0]);
}

#[test]
fn the_last_close_of_a_big_vmo_drains_in_batches_with_the_ledger_exact_at_each() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_in(&mut jobs, 400, job, vmos.host_uids(1))
        .unwrap();
    for p in 0..400u64 {
        vmos.write(&mut mm, &mut jobs, id.id, p * PAGE, &[1])
            .unwrap();
    }
    let free = mm.db.free_count();
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    assert!(!vmos.exists(id.id), "the id is invalid at once");
    assert_eq!(vmos.count(), 0);
    // nothing was credited yet, and the frames are still held: the ledger says exactly that
    assert_eq!(used(&jobs, job, Resource::Pages), 400);
    exact(&vmos, &jobs, job);
    let mut batches = 0;
    while vmos.drain_dying(&mut mm, &mut jobs, RANGE_STEP) {
        batches += 1;
        exact(&vmos, &jobs, job);
        assert!(used(&jobs, job, Resource::Pages) < 400);
    }
    assert!(batches >= 5, "{batches} batches");
    exact(&vmos, &jobs, job);
    assert_eq!(used(&jobs, job, Resource::Pages), 0);
    assert_eq!(used(&jobs, job, Resource::KernelBytes), 0);
    assert!(mm.db.free_count() > free);
}

/// OMM4: a release that leaves a VMO dying counts one range queued (`DRAINS_QUEUED`), and the drain step that gives its last page back counts it done
/// (`DRAINS_DONE`); a small VMO's release counts neither. (The counts are the machine's and only grow; other tests of this binary move them too, so the
/// checks are lower bounds.)
#[test]
fn a_dying_vmo_counts_one_range_queued_and_done() {
    use core::sync::atomic::Ordering::SeqCst;
    use kcore::aspace::{DRAINS_DONE, DRAINS_QUEUED};
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let big = vmos
        .create_in(&mut jobs, 400, job, vmos.host_uids(1))
        .unwrap();
    let small = vmos
        .create_in(&mut jobs, 4, job, vmos.host_uids(1))
        .unwrap();
    for p in 0..400u64 {
        vmos.write(&mut mm, &mut jobs, big.id, p * PAGE, &[1])
            .unwrap();
    }
    vmos.write(&mut mm, &mut jobs, small.id, 0, &[1]).unwrap();
    let (q0, d0) = (DRAINS_QUEUED.load(SeqCst), DRAINS_DONE.load(SeqCst));
    vmos.release(&mut mm, &mut jobs, big.id).unwrap();
    assert!(
        DRAINS_QUEUED.load(SeqCst) > q0,
        "a big VMO's release queues a range"
    );
    vmos.release(&mut mm, &mut jobs, small.id).unwrap();
    let mut steps = 0;
    while vmos.drain_dying(&mut mm, &mut jobs, RANGE_STEP) {
        steps += 1;
    }
    assert!(steps >= 5, "{steps} steps");
    assert!(
        DRAINS_DONE.load(SeqCst) > d0,
        "its last step counts it done"
    );
    exact(&vmos, &jobs, job);
}

#[test]
fn a_dying_vmos_slot_is_not_reused_until_it_is_empty_and_an_exhausted_one_wraps() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.set_first_generation(u32::MAX);
    let big = vmos
        .create_in(&mut jobs, 200, job, vmos.host_uids(1))
        .unwrap();
    for p in 0..200u64 {
        vmos.write(&mut mm, &mut jobs, big.id, p * PAGE, &[1])
            .unwrap();
    }
    vmos.release(&mut mm, &mut jobs, big.id).unwrap();
    // a new VMO must not land on the dying slot
    let other = vmos
        .create_in(&mut jobs, 1, job, vmos.host_uids(1))
        .unwrap();
    assert_ne!(other.id & 0xffff_ffff, big.id & 0xffff_ffff);
    vmos.drain_all(&mut mm, &mut jobs);
    // the exhausted slot wraps (VID2): the next VMO takes it, at generation 0, and the old id stays gone
    let third = vmos
        .create_in(&mut jobs, 1, job, vmos.host_uids(1))
        .unwrap();
    assert_eq!(third.id & 0xffff_ffff, big.id & 0xffff_ffff);
    assert_eq!(third.id >> 32, 0, "generation 0 after the last");
    assert!(!vmos.exists(big.id));
    assert_eq!(vmos.uid(third.id), Some(third.uid));
}

#[test]
fn frames_taken_but_not_freed_are_detached_and_the_ledger_counts_them() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_with(&mut jobs, 200, job, true, vmos.host_uids(1))
        .unwrap();
    for p in 0..200u64 {
        put(&mut mm, &mut vmos, &mut jobs, id.id, p, 1);
    }
    assert_eq!(vmos.range_begin(&mut jobs, id.id, 0, 200, None), Ok(true));
    let mut batch = [0u64; RANGE_STEP];
    let st = vmos
        .range_step(&mut jobs, id.id, &mut batch, &|_, _| false)
        .unwrap();
    // between the parts: out of the index and already credited (a RESERVE VMO is charged for what it commits), the frames still counted as taken
    assert_eq!(st.n, RANGE_STEP);
    assert_eq!(used(&jobs, job, Resource::Pages), 200 - RANGE_STEP as u64);
    exact(&vmos, &jobs, job);
    vmos.range_free(&mut mm, &batch[..st.n]);
    exact(&vmos, &jobs, job);
    assert_eq!(used(&jobs, job, Resource::Pages), 200 - RANGE_STEP as u64);
    vmos.range_end(&mut mm, &mut jobs, id.id, true);
}

#[test]
fn the_last_close_between_two_steps_does_not_lose_the_credit_of_the_frames_taken() {
    // (the locks drop between the steps: a close on another hart may take the last handle in the gap; the call holds the VMO until it ends)
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_with(&mut jobs, 300, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.commit(&mut mm, &mut jobs, id.id, 0, 300).unwrap();
    assert_eq!(vmos.range_begin(&mut jobs, id.id, 0, 300, None), Ok(true));
    let mut batch = [0u64; RANGE_STEP];
    let st = vmos
        .range_step(&mut jobs, id.id, &mut batch, &|_, _| false)
        .unwrap();
    // the last handle goes now: the VMO stays (the call holds it), nothing is freed or lost
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    vmos.range_free(&mut mm, &batch[..st.n]);
    exact(&vmos, &jobs, job);
    assert_eq!(used(&jobs, job, Resource::Pages), 300 - st.n as u64);
    vmos.range_end(&mut mm, &mut jobs, id.id, true);
    vmos.drain_all(&mut mm, &mut jobs);
    assert_eq!(
        used(&jobs, job, Resource::Pages),
        0,
        "every page was credited"
    );
    assert_eq!(vmos.frames_held(), 0);
    assert_eq!(mm.db.free_count(), 3000);
}

#[test]
fn a_step_covers_at_most_the_span_however_sparse_the_vmo_is() {
    // (B scans the mappings' page tables over the span of a step: a sparse VMO must not give it all of the range at once)
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_with(&mut jobs, 10_000, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.commit(&mut mm, &mut jobs, id.id, 9_999, 1).unwrap();
    assert_eq!(
        vmos.range_begin(&mut jobs, id.id, 0, 10_000, None),
        Ok(true)
    );
    let mut batch = [0u64; RANGE_STEP];
    let (mut steps, mut freed) = (0, 0);
    loop {
        let st = vmos
            .range_step(&mut jobs, id.id, &mut batch, &|_, _| false)
            .unwrap();
        assert!(
            st.next - st.lo <= kcore::aspace::RANGE_SPAN,
            "a step of {} pages",
            st.next - st.lo
        );
        vmos.range_free(&mut mm, &batch[..st.n]);
        freed += st.n;
        steps += 1;
        if st.done {
            break;
        }
    }
    vmos.range_end(&mut mm, &mut jobs, id.id, true);
    assert_eq!(freed, 1);
    assert_eq!(
        steps,
        10_000usize.div_ceil(kcore::aspace::RANGE_SPAN as usize)
    );
    exact(&vmos, &jobs, job);
}
