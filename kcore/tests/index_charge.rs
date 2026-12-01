//! T249: the sparse page index is charged to the VMO's job as kernel bytes, one `LEAF_BYTES` per leaf, exactly. A refused charge changes nothing
//! (`NoMemory`), a pager's supply moves the charge with the pages, a merge or a release credits every leaf (holes included), a shrink drops the
//! holes past the end, and a DMA run pays for its leaves with its pages.
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagemap::LEAF_BYTES;
use kcore::Mm;

const PAGE: u64 = 4096;

fn world() -> (Mm<FakeMem>, Vmos, Jobs) {
    (
        Mm {
            db: FrameDb::new(3000, 300),
            mem: FakeMem::default(),
        },
        Vmos::new(),
        Jobs::new(),
    )
}

fn kb(jobs: &Jobs, job: JobId) -> u64 {
    jobs.usage(job).unwrap().get(Resource::KernelBytes)
}

#[test]
fn an_ordinary_vmos_leaves_are_paid_for_when_it_is_made_and_a_touch_charges_nothing_more() {
    let (mut mm, mut vmos, mut jobs) = world();
    let mut lim = Limits::UNLIMITED;
    lim.pages = 1400;
    let job = jobs.create(JobId::ROOT, lim).unwrap();
    // the whole index the VMO can need (one leaf for every 64 pages) is charged by the call that makes it (OD192): a touch never meets a refusal
    let id = vmos.create_in(&mut jobs, 64 * 20, job).unwrap();
    assert_eq!(kb(&jobs, job), 20 * LEAF_BYTES);
    for k in 0..20u64 {
        vmos.write(&mut mm, &mut jobs, id, k * 64 * PAGE, &[1])
            .unwrap();
        assert_eq!(
            kb(&jobs, job),
            20 * LEAF_BYTES,
            "leaf {k}: already paid for"
        );
    }
    assert_eq!(vmos.committed_pages(id), Some(20));
    vmos.release(&mut mm, &mut jobs, id).unwrap();
    assert_eq!(kb(&jobs, job), 0, "release credits every leaf");
    // a job whose kernel-byte allowance cannot pay the leaves refuses the VMO, and keeps nothing
    let one = Limits {
        pages: 1,
        ..Limits::UNLIMITED
    };
    let one = jobs.create(JobId::ROOT, one).unwrap();
    // (a leaf costs more than the 512 bytes a one-page job has)
    const _: () = assert!(LEAF_BYTES > 512);
    let free = mm.db.free_count();
    assert_eq!(vmos.create_in(&mut jobs, 1, one), Err(VmoError::Quota));
    assert_eq!(jobs.usage(one).unwrap().get(Resource::Pages), 0);
    assert_eq!((kb(&jobs, one), mm.db.free_count()), (0, free));
}

#[test]
fn a_reserve_vmos_commit_that_needs_a_leaf_the_job_cannot_pay_is_refused_and_changes_nothing() {
    let (mut mm, mut vmos, mut jobs) = world();
    let mut lim = Limits::UNLIMITED;
    lim.pages = 16; // 16 x 512 kernel bytes: as many whole leaves as fit, and the next does not
    let job = jobs.create(JobId::ROOT, lim).unwrap();
    let fit = 16 * 512 / LEAF_BYTES;
    assert!(
        fit < 16,
        "the job runs out of kernel bytes before it runs out of pages"
    );
    // a RESERVE VMO charges nothing when it is made: its leaves are paid for as `vmo_commit` makes them
    let id = vmos.create_with(&mut jobs, 64 * 20, job, true).unwrap();
    assert_eq!(kb(&jobs, job), 0);
    assert_eq!(jobs.usage(job).unwrap().get(Resource::Pages), 0);
    let mut done = 0;
    for k in 0..16u64 {
        match vmos.commit(&mut mm, &mut jobs, id, k * 64, 1) {
            Ok(()) => done += 1,
            Err(e) => {
                assert_eq!(e, VmoError::Quota);
                break;
            }
        }
        assert_eq!(kb(&jobs, job), done * LEAF_BYTES);
    }
    assert_eq!(done, fit, "the leaves that fit in 8192 bytes");
    let (pages, free) = (
        jobs.usage(job).unwrap().get(Resource::Pages),
        mm.db.free_count(),
    );
    assert_eq!(pages, fit, "the commit is charged page by page");
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, id, fit * 64, 1),
        Err(VmoError::Quota)
    );
    assert_eq!(
        (
            jobs.usage(job).unwrap().get(Resource::Pages),
            kb(&jobs, job),
            mm.db.free_count(),
            vmos.committed_pages(id)
        ),
        (pages, fit * LEAF_BYTES, free, Some(fit)),
        "a refused commit changed nothing"
    );
    // a page in a leaf that exists needs no new leaf
    vmos.commit(&mut mm, &mut jobs, id, 1, 1).unwrap();
    assert_eq!(kb(&jobs, job), fit * LEAF_BYTES);
    vmos.release(&mut mm, &mut jobs, id).unwrap();
    assert_eq!(kb(&jobs, job), 0, "release credits every leaf");
    assert_eq!(jobs.usage(job).unwrap().get(Resource::Pages), 0);
}

#[test]
fn a_supply_moves_the_leaf_charge_and_a_refusal_leaves_the_source_whole() {
    let (mut mm, mut vmos, mut jobs) = world();
    let rich = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut lim = Limits::UNLIMITED;
    lim.pages = 1; // 512 kernel bytes: not even one leaf
    let poor = jobs.create(JobId::ROOT, lim).unwrap();
    let src = vmos.create_with(&mut jobs, 4, rich, true).unwrap();
    vmos.commit(&mut mm, &mut jobs, src, 0, 2).unwrap();
    assert_eq!(kb(&jobs, rich), LEAF_BYTES);
    assert_eq!(jobs.usage(rich).unwrap().get(Resource::Pages), 2);
    let pv = vmos.create_pager_in(&mut jobs, 4, poor, 7, 1);
    assert_eq!(
        vmos.supply(&mut mm, &mut jobs, pv, 0, 1, src, 0),
        Err((0, VmoError::Quota))
    );
    assert_eq!(vmos.committed_pages(src), Some(2), "the source is whole");
    assert_eq!((kb(&jobs, rich), kb(&jobs, poor)), (LEAF_BYTES, 0));
    assert_eq!(
        (
            jobs.usage(rich).unwrap().get(Resource::Pages),
            jobs.usage(poor).unwrap().get(Resource::Pages)
        ),
        (2, 0),
        "no page was charged for the supply that failed"
    );
    let pv2 = vmos.create_pager_in(&mut jobs, 4, rich, 8, 2);
    assert_eq!(vmos.supply(&mut mm, &mut jobs, pv2, 0, 2, src, 0), Ok(2));
    assert_eq!(vmos.committed_pages(src), Some(0));
    assert_eq!(
        jobs.usage(rich).unwrap().get(Resource::Pages),
        2,
        "the pages are the pager VMO's now (OD192 point 5)"
    );
    vmos.release(&mut mm, &mut jobs, pv2).unwrap();
    vmos.release(&mut mm, &mut jobs, pv).unwrap();
    vmos.release(&mut mm, &mut jobs, src).unwrap();
    assert_eq!((kb(&jobs, rich), kb(&jobs, poor)), (0, 0));
    assert_eq!(jobs.usage(rich).unwrap().get(Resource::Pages), 0);
}

#[test]
fn a_family_with_holes_gives_every_leaf_back() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = vmos.create_in(&mut jobs, 200, job).unwrap();
    for p in [0u64, 70, 130, 199] {
        vmos.write(&mut mm, &mut jobs, src, p * PAGE, &[p as u8 + 1])
            .unwrap();
    }
    let c = vmos
        .child_prepare(&mut jobs, src, 0, 200, job, ChildMode::Private)
        .unwrap();
    vmos.child_attach(&mut jobs, c, src, 0, 200, ChildMode::Private);
    // decommit in the child over an inherited window makes holes (and leaves)
    vmos.decommit(&mut mm, &mut jobs, c, 60, 100).unwrap();
    let want = vmos.index_bytes_of_job(job);
    assert_eq!(kb(&jobs, job), want);
    assert!(want > 0);
    // the parent goes first: the child merges what it needs
    vmos.release(&mut mm, &mut jobs, src).unwrap();
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
    vmos.release(&mut mm, &mut jobs, c).unwrap();
    assert_eq!(kb(&jobs, job), 0);
    assert_eq!(jobs.usage(job).unwrap().get(Resource::Pages), 0);
}

#[test]
fn a_shrink_drops_the_holes_past_the_end_with_their_leaves() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = vmos.create_in(&mut jobs, 200, job).unwrap();
    vmos.write(&mut mm, &mut jobs, src, 0, &[1]).unwrap();
    let c = vmos
        .child_prepare(&mut jobs, src, 0, 200, job, ChildMode::Private)
        .unwrap();
    vmos.child_attach(&mut jobs, c, src, 0, 200, ChildMode::Private);
    vmos.set_resizable(c);
    vmos.decommit(&mut mm, &mut jobs, c, 150, 10).unwrap(); // holes in a far leaf
    let with_holes = kb(&jobs, job);
    assert_eq!(with_holes, vmos.index_bytes_of_job(job));
    // (a child with no children of its own can shrink)
    vmos.set_size(&mut mm, &mut jobs, c, 100).unwrap();
    assert!(kb(&jobs, job) < with_holes, "the far leaf went");
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
    vmos.release(&mut mm, &mut jobs, c).unwrap();
    vmos.release(&mut mm, &mut jobs, src).unwrap();
    assert_eq!(kb(&jobs, job), 0);
}

#[test]
fn a_dma_run_pays_for_its_leaves_with_its_pages() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos.create_dma_in(&mut mm, &mut jobs, 3, job).unwrap();
    assert_eq!(kb(&jobs, job), LEAF_BYTES);
    assert_eq!(vmos.index_leaves(id), Some(1));
    vmos.release(&mut mm, &mut jobs, id).unwrap();
    assert_eq!(kb(&jobs, job), 0);
    // a job with no room for the leaf refuses the run and keeps nothing
    let mut lim = Limits::UNLIMITED;
    lim.pages = 1;
    let poor = jobs.create(JobId::ROOT, lim).unwrap();
    let free = mm.db.free_count();
    assert_eq!(
        vmos.create_dma_in(&mut mm, &mut jobs, 1, poor),
        Err(VmoError::Quota)
    );
    assert_eq!(
        (
            kb(&jobs, poor),
            jobs.usage(poor).unwrap().get(Resource::Pages),
            mm.db.free_count()
        ),
        (0, 0, free)
    );
}

/// OD228: every byte of index the VMOs promise (`Vmos::promised_bytes`, which the heap keeps headroom for) was granted by the call that made the
/// promise (`Jobs::heap_grant`, the commit's frames for it), call by call: a create, a SNAPSHOT that makes a hidden node and raises a RESERVE
/// source's floor (the child, the node and the source each promise their map), and a grow of a VMO that promised nothing. Each over many sizes,
/// so that a call's rounding up to a frame cannot hide a map left out. Touches build what was promised and grant nothing.
#[test]
fn every_promised_byte_of_index_was_granted_when_it_was_promised() {
    use kcore::pagemap::promise_frames;
    // what the call promised (bytes) is within what it granted (frames)
    fn covered(before: (u64, u64), vmos: &Vmos, jobs: &Jobs, what: &str) {
        let promised = vmos.promised_bytes().saturating_sub(before.0);
        let granted = jobs.heap_grant() - before.1;
        assert!(
            promise_frames(promised) <= granted,
            "{what}: {promised} bytes promised, {granted} frames granted"
        );
    }
    for k in 1..=48u64 {
        let (mut mm, mut vmos, mut jobs) = world();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let at = |vmos: &Vmos, jobs: &Jobs| (vmos.promised_bytes(), jobs.heap_grant());
        let b = at(&vmos, &jobs);
        let a = vmos.create_in(&mut jobs, 64 * k, job).unwrap();
        covered(b, &vmos, &jobs, &format!("a create of {k} leaves"));
        // a RESERVE source with a page committed (so the snapshot makes a hidden node), its floor raised by the snapshot
        let r = vmos.create_with(&mut jobs, 64 * k, job, true).unwrap();
        vmos.commit(&mut mm, &mut jobs, r, 0, 1).unwrap();
        vmos.reserve_n(2).unwrap();
        let b = at(&vmos, &jobs);
        let c = vmos
            .child_prepare(&mut jobs, r, 0, 64 * k, job, ChildMode::Snapshot)
            .unwrap();
        vmos.child_attach(&mut jobs, c, r, 0, 64 * k, ChildMode::Snapshot);
        covered(b, &vmos, &jobs, &format!("a snapshot of {k} leaves"));
        // a grow of a VMO made empty, which promised no map before
        let g = vmos.create_in(&mut jobs, 0, job).unwrap();
        vmos.set_resizable(g);
        let b = at(&vmos, &jobs);
        vmos.set_size(&mut mm, &mut jobs, g, 64 * k).unwrap();
        covered(b, &vmos, &jobs, &format!("a grow to {k} leaves"));
        // touches build what was promised: the promise falls, the grant does not move
        let granted = jobs.heap_grant();
        let promised = vmos.promised_bytes();
        for p in 0..k {
            vmos.write(&mut mm, &mut jobs, a, p * 64 * PAGE, &[1])
                .unwrap();
        }
        assert!(vmos.promised_bytes() < promised, "the touches built leaves");
        assert_eq!(jobs.heap_grant(), granted);
    }
}

/// OD229: a decommit that empties a leaf of the floor keeps the leaf (empty), so the VMO never promises it again and the touch after
/// builds nothing: the heap's frames for it are never needed twice (which, freed and re-promised, an ordinary allocation could have taken in
/// between). A shrink past it gives the leaf back with its charge; a RESERVE VMO (no floor) frees its leaves as before.
#[test]
fn a_decommit_below_the_floor_keeps_the_leaf_and_promises_nothing_again() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos.create_in(&mut jobs, 64 * 4, job).unwrap();
    vmos.set_resizable(id);
    for k in 0..4u64 {
        vmos.write(&mut mm, &mut jobs, id, k * 64 * PAGE, &[1])
            .unwrap();
    }
    let built = (vmos.promised_bytes(), vmos.index_leaves(id), kb(&jobs, job));
    assert_eq!(built, (0, Some(4), 4 * LEAF_BYTES), "every leaf built");
    // the whole of leaf 2 decommitted: its pages go, its leaf stays, nothing is promised again
    vmos.decommit(&mut mm, &mut jobs, id, 2 * 64, 64).unwrap();
    assert_eq!(vmos.committed_pages(id), Some(3));
    assert_eq!(
        (vmos.promised_bytes(), vmos.index_leaves(id), kb(&jobs, job)),
        built,
        "a decommit below the floor re-promised the leaf"
    );
    // the touch after finds its leaf: nothing built, nothing promised, nothing charged
    vmos.write(&mut mm, &mut jobs, id, 2 * 64 * PAGE + 5 * PAGE, &[2])
        .unwrap();
    assert_eq!(
        (vmos.promised_bytes(), vmos.index_leaves(id), kb(&jobs, job)),
        built
    );
    // decommitted again and shrunk past it: the empty leaf goes with its charge
    vmos.decommit(&mut mm, &mut jobs, id, 2 * 64, 128).unwrap();
    assert_eq!(vmos.index_leaves(id), Some(4), "kept, empty");
    vmos.set_size(&mut mm, &mut jobs, id, 64 * 2).unwrap();
    assert_eq!(vmos.index_leaves(id), Some(2));
    assert_eq!(kb(&jobs, job), 2 * LEAF_BYTES);
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
    assert_eq!(vmos.promised_bytes(), 0);
    vmos.release(&mut mm, &mut jobs, id).unwrap();
    assert_eq!(kb(&jobs, job), 0);
    // a RESERVE VMO has no floor: its emptied leaf goes, and its charge with it
    let r = vmos.create_with(&mut jobs, 64 * 2, job, true).unwrap();
    vmos.commit(&mut mm, &mut jobs, r, 64, 1).unwrap();
    assert_eq!(vmos.index_leaves(r), Some(1));
    vmos.decommit(&mut mm, &mut jobs, r, 64, 1).unwrap();
    assert_eq!((vmos.index_leaves(r), kb(&jobs, job)), (Some(0), 0));
}
