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
    let id = vmos
        .create_in(&mut jobs, 64 * 20, job, vmos.host_uids(1))
        .unwrap();
    assert_eq!(kb(&jobs, job), 20 * LEAF_BYTES);
    for k in 0..20u64 {
        vmos.write(&mut mm, &mut jobs, id.id, k * 64 * PAGE, &[1])
            .unwrap();
        assert_eq!(
            kb(&jobs, job),
            20 * LEAF_BYTES,
            "leaf {k}: already paid for"
        );
    }
    assert_eq!(vmos.committed_pages(id.id), Some(20));
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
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
    assert_eq!(
        vmos.create_in(&mut jobs, 1, one, vmos.host_uids(1)),
        Err(VmoError::Quota)
    );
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
    let id = vmos
        .create_with(&mut jobs, 64 * 20, job, true, vmos.host_uids(1))
        .unwrap();
    assert_eq!(kb(&jobs, job), 0);
    assert_eq!(jobs.usage(job).unwrap().get(Resource::Pages), 0);
    let mut done = 0;
    for k in 0..16u64 {
        match vmos.commit(&mut mm, &mut jobs, id.id, k * 64, 1) {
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
        vmos.commit(&mut mm, &mut jobs, id.id, fit * 64, 1),
        Err(VmoError::Quota)
    );
    assert_eq!(
        (
            jobs.usage(job).unwrap().get(Resource::Pages),
            kb(&jobs, job),
            mm.db.free_count(),
            vmos.committed_pages(id.id)
        ),
        (pages, fit * LEAF_BYTES, free, Some(fit)),
        "a refused commit changed nothing"
    );
    // a page in a leaf that exists needs no new leaf
    vmos.commit(&mut mm, &mut jobs, id.id, 1, 1).unwrap();
    assert_eq!(kb(&jobs, job), fit * LEAF_BYTES);
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    assert_eq!(kb(&jobs, job), 0, "release credits every leaf");
    assert_eq!(jobs.usage(job).unwrap().get(Resource::Pages), 0);
}

/// A pager's VMO (STR22: a file VMO with four pages of content).
fn pager_vmo(
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    job: JobId,
    (pager, key): (u64, u64),
) -> kcore::aspace::VmoRef {
    vmos.reserve_one().unwrap();
    let uid = vmos.host_uids(1);
    vmos.create_pager_file_in(jobs, job, (pager, None), key, (4 * PAGE, 1), uid, 0)
        .unwrap()
}

#[test]
fn a_supply_moves_the_leaf_charge_and_a_refusal_leaves_the_source_whole() {
    let (mut mm, mut vmos, mut jobs) = world();
    let rich = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut lim = Limits::UNLIMITED;
    lim.pages = 1; // 512 kernel bytes: not even one leaf
    let poor = jobs.create(JobId::ROOT, lim).unwrap();
    let src = vmos
        .create_with(&mut jobs, 4, rich, true, vmos.host_uids(1))
        .unwrap();
    vmos.commit(&mut mm, &mut jobs, src.id, 0, 2).unwrap();
    assert_eq!(kb(&jobs, rich), LEAF_BYTES);
    assert_eq!(jobs.usage(rich).unwrap().get(Resource::Pages), 2);
    let pv = pager_vmo(&mut vmos, &mut jobs, poor, (7, 1));
    assert_eq!(
        vmos.supply(&mut mm, &mut jobs, pv.id, 0, 1, src.id, 0),
        Err((0, VmoError::Quota))
    );
    assert_eq!(vmos.committed_pages(src.id), Some(2), "the source is whole");
    assert_eq!((kb(&jobs, rich), kb(&jobs, poor)), (LEAF_BYTES, 0));
    assert_eq!(
        (
            jobs.usage(rich).unwrap().get(Resource::Pages),
            jobs.usage(poor).unwrap().get(Resource::Pages)
        ),
        (2, 0),
        "no page was charged for the supply that failed"
    );
    let pv2 = pager_vmo(&mut vmos, &mut jobs, rich, (8, 2));
    assert_eq!(
        vmos.supply(&mut mm, &mut jobs, pv2.id, 0, 2, src.id, 0),
        Ok(2)
    );
    assert_eq!(vmos.committed_pages(src.id), Some(0));
    assert_eq!(
        jobs.usage(rich).unwrap().get(Resource::Pages),
        2,
        "the pages are the pager VMO's now (OD192 point 5)"
    );
    vmos.release(&mut mm, &mut jobs, pv2.id).unwrap();
    vmos.release(&mut mm, &mut jobs, pv.id).unwrap();
    vmos.release(&mut mm, &mut jobs, src.id).unwrap();
    assert_eq!((kb(&jobs, rich), kb(&jobs, poor)), (0, 0));
    assert_eq!(jobs.usage(rich).unwrap().get(Resource::Pages), 0);
}

#[test]
fn a_family_with_holes_gives_every_leaf_back() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = vmos
        .create_in(&mut jobs, 200, job, vmos.host_uids(1))
        .unwrap();
    for p in [0u64, 70, 130, 199] {
        vmos.write(&mut mm, &mut jobs, src.id, p * PAGE, &[p as u8 + 1])
            .unwrap();
    }
    let c = vmos
        .child_prepare(
            &mut jobs,
            src.id,
            0,
            200,
            job,
            ChildMode::Private,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src.id, 0, 200, ChildMode::Private);
    // decommit in the child over an inherited window makes holes (and leaves)
    vmos.decommit(&mut mm, &mut jobs, c.id, 60, 100).unwrap();
    let want = vmos.index_bytes_of_job(job);
    assert_eq!(kb(&jobs, job), want);
    assert!(want > 0);
    // the parent goes first: the child merges what it needs
    vmos.release(&mut mm, &mut jobs, src.id).unwrap();
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
    vmos.release(&mut mm, &mut jobs, c.id).unwrap();
    assert_eq!(kb(&jobs, job), 0);
    assert_eq!(jobs.usage(job).unwrap().get(Resource::Pages), 0);
}

#[test]
fn a_shrink_drops_the_holes_past_the_end_with_their_leaves() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = vmos
        .create_in(&mut jobs, 200, job, vmos.host_uids(1))
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[1]).unwrap();
    let c = vmos
        .child_prepare(
            &mut jobs,
            src.id,
            0,
            200,
            job,
            ChildMode::Private,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src.id, 0, 200, ChildMode::Private);
    vmos.set_resizable(c.id);
    vmos.decommit(&mut mm, &mut jobs, c.id, 150, 10).unwrap(); // holes in a far leaf
    let with_holes = kb(&jobs, job);
    assert_eq!(with_holes, vmos.index_bytes_of_job(job));
    // (a child with no children of its own can shrink)
    vmos.set_size(&mut mm, &mut jobs, c.id, 100).unwrap();
    assert!(kb(&jobs, job) < with_holes, "the far leaf went");
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
    vmos.release(&mut mm, &mut jobs, c.id).unwrap();
    vmos.release(&mut mm, &mut jobs, src.id).unwrap();
    assert_eq!(kb(&jobs, job), 0);
}

#[test]
fn a_dma_run_pays_for_its_leaves_with_its_pages() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_dma_in(&mut mm, &mut jobs, 3, job, vmos.host_uids(1))
        .unwrap();
    assert_eq!(kb(&jobs, job), LEAF_BYTES);
    assert_eq!(vmos.index_leaves(id.id), Some(1));
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    assert_eq!(kb(&jobs, job), 0);
    // a job with no room for the leaf refuses the run and keeps nothing
    let mut lim = Limits::UNLIMITED;
    lim.pages = 1;
    let poor = jobs.create(JobId::ROOT, lim).unwrap();
    let free = mm.db.free_count();
    assert_eq!(
        vmos.create_dma_in(&mut mm, &mut jobs, 1, poor, vmos.host_uids(1)),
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
        let a = vmos
            .create_in(&mut jobs, 64 * k, job, vmos.host_uids(1))
            .unwrap();
        covered(b, &vmos, &jobs, &format!("a create of {k} leaves"));
        // a RESERVE source with a page committed (so the snapshot makes a hidden node), its floor raised by the snapshot
        let r = vmos
            .create_with(&mut jobs, 64 * k, job, true, vmos.host_uids(1))
            .unwrap();
        vmos.commit(&mut mm, &mut jobs, r.id, 0, 1).unwrap();
        vmos.reserve_n(2).unwrap();
        let b = at(&vmos, &jobs);
        let c = vmos
            .child_prepare(
                &mut jobs,
                r.id,
                0,
                64 * k,
                job,
                ChildMode::Snapshot,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, c.id, r.id, 0, 64 * k, ChildMode::Snapshot);
        covered(b, &vmos, &jobs, &format!("a snapshot of {k} leaves"));
        // a grow of a VMO made empty, which promised no map before
        let g = vmos
            .create_in(&mut jobs, 0, job, vmos.host_uids(1))
            .unwrap();
        vmos.set_resizable(g.id);
        let b = at(&vmos, &jobs);
        vmos.set_size(&mut mm, &mut jobs, g.id, 64 * k).unwrap();
        covered(b, &vmos, &jobs, &format!("a grow to {k} leaves"));
        // touches build what was promised: the promise falls, the grant does not move
        let granted = jobs.heap_grant();
        let promised = vmos.promised_bytes();
        for p in 0..k {
            vmos.write(&mut mm, &mut jobs, a.id, p * 64 * PAGE, &[1])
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
    let id = vmos
        .create_in(&mut jobs, 64 * 4, job, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    for k in 0..4u64 {
        vmos.write(&mut mm, &mut jobs, id.id, k * 64 * PAGE, &[1])
            .unwrap();
    }
    let built = (
        vmos.promised_bytes(),
        vmos.index_leaves(id.id),
        kb(&jobs, job),
    );
    assert_eq!(built, (0, Some(4), 4 * LEAF_BYTES), "every leaf built");
    // the whole of leaf 2 decommitted: its pages go, its leaf stays, nothing is promised again
    vmos.decommit(&mut mm, &mut jobs, id.id, 2 * 64, 64)
        .unwrap();
    assert_eq!(vmos.committed_pages(id.id), Some(3));
    assert_eq!(
        (
            vmos.promised_bytes(),
            vmos.index_leaves(id.id),
            kb(&jobs, job)
        ),
        built,
        "a decommit below the floor re-promised the leaf"
    );
    // the touch after finds its leaf: nothing built, nothing promised, nothing charged
    vmos.write(&mut mm, &mut jobs, id.id, 2 * 64 * PAGE + 5 * PAGE, &[2])
        .unwrap();
    assert_eq!(
        (
            vmos.promised_bytes(),
            vmos.index_leaves(id.id),
            kb(&jobs, job)
        ),
        built
    );
    // decommitted again and shrunk past it: the empty leaf goes with its charge
    vmos.decommit(&mut mm, &mut jobs, id.id, 2 * 64, 128)
        .unwrap();
    assert_eq!(vmos.index_leaves(id.id), Some(4), "kept, empty");
    vmos.set_size(&mut mm, &mut jobs, id.id, 64 * 2).unwrap();
    assert_eq!(vmos.index_leaves(id.id), Some(2));
    assert_eq!(kb(&jobs, job), 2 * LEAF_BYTES);
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
    assert_eq!(vmos.promised_bytes(), 0);
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    assert_eq!(kb(&jobs, job), 0);
    // a RESERVE VMO has no floor: its emptied leaf goes, and its charge with it
    let r = vmos
        .create_with(&mut jobs, 64 * 2, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.commit(&mut mm, &mut jobs, r.id, 64, 1).unwrap();
    assert_eq!(vmos.index_leaves(r.id), Some(1));
    vmos.decommit(&mut mm, &mut jobs, r.id, 64, 1).unwrap();
    assert_eq!((vmos.index_leaves(r.id), kb(&jobs, job)), (Some(0), 0));
}

/// OD229 (review of #700): the keep counts leaves, as the promise does. A RESERVE VMO whose floor a SNAPSHOT raised, grown, with a page
/// committed and decommitted in a leaf past the floor's number: the emptied leaf stays while the VMO holds no more leaves than its floor, so
/// the promise does not rise again (a leaf kept by number only would have gone and been promised again, with no grant for it). A shrink then
/// cuts the floor to the leaves the VMO can still have, so it promises none it cannot build.
#[test]
fn a_raised_floor_keeps_leaves_by_count_and_a_shrink_promises_none_it_cannot_build() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let r = vmos
        .create_with(&mut jobs, 64 * 4, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(r.id);
    vmos.commit(&mut mm, &mut jobs, r.id, 0, 1).unwrap();
    vmos.reserve_n(2).unwrap();
    let c = vmos
        .child_prepare(
            &mut jobs,
            r.id,
            0,
            64 * 4,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, r.id, 0, 64 * 4, ChildMode::Snapshot);
    vmos.release(&mut mm, &mut jobs, c.id).unwrap();
    vmos.set_size(&mut mm, &mut jobs, r.id, 64 * 8).unwrap();
    vmos.commit(&mut mm, &mut jobs, r.id, 6 * 64, 1).unwrap();
    let (promised, granted) = (vmos.promised_bytes(), jobs.heap_grant());
    let leaves = vmos.index_leaves(r.id).unwrap();
    assert!(promised > 0, "the raised floor promised leaves");
    vmos.decommit(&mut mm, &mut jobs, r.id, 6 * 64, 1).unwrap();
    assert_eq!(
        (
            vmos.promised_bytes(),
            jobs.heap_grant(),
            vmos.index_leaves(r.id)
        ),
        (promised, granted, Some(leaves)),
        "a decommit past the floor's number re-promised a leaf"
    );
    // a shrink to one leaf: the floor is cut to what the VMO can still hold, and the promise does not rise
    vmos.set_size(&mut mm, &mut jobs, r.id, 64).unwrap();
    assert!(
        vmos.promised_bytes() <= promised,
        "a shrink promised leaves the VMO cannot build: {} > {promised}",
        vmos.promised_bytes()
    );
    assert_eq!(vmos.promised_bytes(), 0, "one leaf, built");
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
    vmos.release(&mut mm, &mut jobs, r.id).unwrap();
    assert_eq!((vmos.promised_bytes(), kb(&jobs, job)), (0, 0));
}

/// OD230 (re-reviews of #700): a shrink sheds every empty leaf past its new end and credits each (counted after the shed, a kept leaf
/// counted above a RESERVE VMO's raised floor stayed charged after the release). What the VMO promises again for the leaves it shed, which
/// it built, is granted at the call's start. A touch inside the new size is still free and never refused (a leaf kept past the end would
/// have taken a floor place it needs).
#[test]
fn a_shrink_credits_the_kept_leaves_it_sheds_and_grants_what_it_promises_again() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let r = vmos
        .create_with(&mut jobs, 64 * 4, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(r.id);
    vmos.commit(&mut mm, &mut jobs, r.id, 0, 1).unwrap();
    vmos.reserve_n(2).unwrap();
    let c = vmos
        .child_prepare(
            &mut jobs,
            r.id,
            0,
            64 * 4,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, r.id, 0, 64 * 4, ChildMode::Snapshot);
    vmos.release(&mut mm, &mut jobs, c.id).unwrap();
    vmos.set_size(&mut mm, &mut jobs, r.id, 64 * 8).unwrap();
    vmos.commit(&mut mm, &mut jobs, r.id, 6 * 64, 1).unwrap();
    vmos.decommit(&mut mm, &mut jobs, r.id, 6 * 64, 1).unwrap();
    for k in 1..4u64 {
        vmos.commit(&mut mm, &mut jobs, r.id, k * 64, 1).unwrap();
    }
    assert_eq!(vmos.index_leaves(r.id), Some(5));
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
    vmos.set_size(&mut mm, &mut jobs, r.id, 64 * 4).unwrap();
    assert_eq!(
        vmos.index_leaves(r.id),
        Some(4),
        "the kept leaf past the end shed"
    );
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
    assert_eq!(vmos.promised_bytes(), 0);
    vmos.release(&mut mm, &mut jobs, r.id).unwrap();
    assert_eq!((kb(&jobs, job), vmos.promised_bytes()), (0, 0));
    // an ordinary VMO, leaves 0 and 3 built (or 3 alone), shrunk to 3 leaves: what the promise rises by was granted
    for touched in [&[0u64, 3][..], &[3]] {
        let id = vmos
            .create_in(&mut jobs, 64 * 4, job, vmos.host_uids(1))
            .unwrap();
        vmos.set_resizable(id.id);
        for &k in touched {
            vmos.write(&mut mm, &mut jobs, id.id, k * 64 * PAGE, &[1])
                .unwrap();
        }
        let (promised, granted) = (vmos.promised_bytes(), jobs.heap_grant());
        vmos.set_size(&mut mm, &mut jobs, id.id, 64 * 3).unwrap();
        let rose = vmos.promised_bytes().saturating_sub(promised);
        assert!(
            kcore::pagemap::promise_frames(rose) <= jobs.heap_grant() - granted,
            "leaves {touched:?} built, a shrink to 3 leaves promised {rose} bytes more with {} frames granted",
            jobs.heap_grant() - granted
        );
        assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
        assert_eq!(kb(&jobs, job), 3 * LEAF_BYTES);
        vmos.release(&mut mm, &mut jobs, id.id).unwrap();
        assert_eq!((kb(&jobs, job), vmos.promised_bytes()), (0, 0));
    }
}

/// OD230 (re-review of #700): leaves 2 and 3 built, shrunk to 2 leaves, then leaves 0 and 1 touched with the job's kernel bytes full:
/// each touch builds from the floor, charges nothing and is not refused.
#[test]
fn a_touch_after_a_shrink_charges_nothing_with_the_kernel_bytes_full() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: 4 * LEAF_BYTES,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let id = vmos
        .create_in(&mut jobs, 64 * 4, job, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    for k in [2u64, 3] {
        vmos.write(&mut mm, &mut jobs, id.id, k * 64 * PAGE, &[1])
            .unwrap();
    }
    vmos.set_size(&mut mm, &mut jobs, id.id, 64 * 2).unwrap();
    assert_eq!(
        kb(&jobs, job),
        2 * LEAF_BYTES,
        "the leaves past the end credited"
    );
    // the rest of the job's kernel bytes taken by two one-page VMOs
    for _ in 0..2 {
        vmos.create_in(&mut jobs, 1, job, vmos.host_uids(1))
            .unwrap();
    }
    assert_eq!(kb(&jobs, job), 4 * LEAF_BYTES, "the limit is full");
    for k in [0u64, 1] {
        vmos.write(&mut mm, &mut jobs, id.id, k * 64 * PAGE, &[1])
            .unwrap();
        assert_eq!(kb(&jobs, job), 4 * LEAF_BYTES, "a touch charged");
    }
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
}

/// OD230: over random sequences of creates (ordinary and RESERVE), touches, commits, decommits, grows, shrinks, SNAPSHOTs and releases, the
/// index charge is the VMOs' leaves after every call (J1), the promise rises only by what the call granted for it, and a touch of an
/// ordinary VMO (or a writable child) succeeds and charges nothing.
#[test]
fn random_calls_keep_the_index_charge_exact_and_never_promise_without_a_grant() {
    use kcore::pagemap::promise_frames;
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _round in 0..200 {
        let (mut mm, mut vmos, mut jobs) = world();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut live: Vec<(u64, u64, bool)> = Vec::new(); // (id, size in pages, RESERVE)
        for step in 0..120 {
            let (promised, granted) = (vmos.promised_bytes(), jobs.heap_grant());
            let op = next(8);
            let what;
            if live.is_empty() || op == 0 {
                let pages = 64 * (1 + next(8));
                let reserve = next(2) == 0;
                let id = if reserve {
                    vmos.create_with(&mut jobs, pages, job, true, vmos.host_uids(1))
                        .unwrap()
                } else {
                    vmos.create_in(&mut jobs, pages, job, vmos.host_uids(1))
                        .unwrap()
                };
                vmos.set_resizable(id.id);
                live.push((id.id, pages, reserve));
                what = "create";
            } else {
                let at = next(live.len() as u64) as usize;
                let (id, pages, reserve) = live[at];
                let page = next(pages);
                match op {
                    1 => {
                        let _ = vmos.commit(&mut mm, &mut jobs, id, page, 1);
                        what = "commit";
                    }
                    2 => {
                        let before = kb(&jobs, job);
                        let r = vmos.write(&mut mm, &mut jobs, id, page * PAGE, &[1]);
                        if !reserve {
                            assert!(
                                r.is_ok(),
                                "step {step}: a touch of an ordinary VMO refused: {r:?}"
                            );
                            assert_eq!(
                                kb(&jobs, job),
                                before,
                                "step {step}: a touch of an ordinary VMO charged"
                            );
                        }
                        what = "touch";
                    }
                    3 => {
                        let n = 1 + next(128);
                        let _ = vmos.decommit(&mut mm, &mut jobs, id, page, n.min(pages - page));
                        what = "decommit";
                    }
                    4 => {
                        // (a whole number of leaves, or an end that cuts a leaf)
                        let to = 64 * (1 + next(12)) - if next(2) == 0 { 0 } else { 1 + next(63) };
                        if vmos.set_size(&mut mm, &mut jobs, id, to).is_ok() {
                            live[at].1 = to;
                        }
                        what = "resize";
                    }
                    5 => {
                        vmos.reserve_n(2).unwrap();
                        if let Ok(c) = vmos.child_prepare(
                            &mut jobs,
                            id,
                            0,
                            pages,
                            job,
                            ChildMode::Snapshot,
                            vmos.host_uids(2),
                        ) {
                            vmos.child_attach(&mut jobs, c.id, id, 0, pages, ChildMode::Snapshot);
                            if next(2) == 0 {
                                vmos.release(&mut mm, &mut jobs, c.id).unwrap();
                            } else {
                                vmos.set_resizable(c.id);
                                live.push((c.id, pages, false));
                            }
                        }
                        what = "snapshot";
                    }
                    _ => {
                        vmos.release(&mut mm, &mut jobs, id).unwrap();
                        live.swap_remove(at);
                        what = "release";
                    }
                }
            }
            assert_eq!(
                kb(&jobs, job),
                vmos.index_bytes_of_job(job),
                "step {step}, {what}: the index charge is not the VMOs' leaves"
            );
            let rose = vmos.promised_bytes().saturating_sub(promised);
            let grant = jobs.heap_grant().saturating_sub(granted);
            assert!(
                rose == 0 || promise_frames(rose) <= grant,
                "step {step}, {what}: the promise rose {rose} bytes, {grant} frames granted"
            );
        }
        for (id, _, _) in live {
            vmos.release(&mut mm, &mut jobs, id).unwrap();
        }
        assert_eq!((kb(&jobs, job), vmos.promised_bytes()), (0, 0));
    }
}

/// OD230 (third review of #700): a shrink whose new end cuts a leaf with no entry below the end grants for that leaf going too. A RESERVE
/// VMO with a raised floor, grown, holds more leaves than its floor; shrunk to 65 pages, the step that clears page 100 empties leaf 1 and
/// frees it (the VMO then holds more than its floor), and the shed takes leaf 5: it ends with one leaf of a floor of two, and promised again
/// what the call granted.
#[test]
fn a_shrink_that_cuts_a_leaf_grants_for_it_going() {
    use kcore::pagemap::promise_frames;
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let r = vmos
        .create_with(&mut jobs, 64 * 2, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(r.id);
    vmos.commit(&mut mm, &mut jobs, r.id, 0, 1).unwrap();
    vmos.reserve_n(2).unwrap();
    let c = vmos
        .child_prepare(
            &mut jobs,
            r.id,
            0,
            64 * 2,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, r.id, 0, 64 * 2, ChildMode::Snapshot);
    vmos.release(&mut mm, &mut jobs, c.id).unwrap();
    vmos.set_size(&mut mm, &mut jobs, r.id, 64 * 8).unwrap();
    for page in [0u64, 100, 320] {
        vmos.commit(&mut mm, &mut jobs, r.id, page, 1).unwrap();
    }
    let (promised, granted) = (vmos.promised_bytes(), jobs.heap_grant());
    vmos.set_size(&mut mm, &mut jobs, r.id, 65).unwrap();
    let rose = vmos.promised_bytes().saturating_sub(promised);
    assert!(rose > 0, "the shrink freed the cut leaf and shed leaf 5");
    assert!(
        promise_frames(rose) <= jobs.heap_grant() - granted,
        "the promise rose {rose} bytes, {} frames granted",
        jobs.heap_grant() - granted
    );
    assert_eq!(kb(&jobs, job), vmos.index_bytes_of_job(job));
}
