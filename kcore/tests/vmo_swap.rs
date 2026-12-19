//! T323 (PIN1, PIN4): the VMO layer over a page that is out on swap or whose frame is pinned. A page out on swap is committed and has no frame: a read, a write
//! and a commit of it fail closed (never zeros, never a new frame), a decommit gives it back as zeros with the charge, and a merge of a hidden node keeps it;
//! a decommit keeps a pinned page (and the call says so) and credits nothing for it; swap-out refuses a pinned page. Every loop here is bounded by the pages
//! it makes.
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, VmoError, Vmos, RANGE_STEP};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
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

fn exact(vmos: &Vmos, jobs: &Jobs, job: JobId) {
    assert_eq!(used(jobs, job, Resource::Pages), vmos.charged_pages());
}

/// A RESERVE VMO of `pages` pages, each committed and written with `v`.
fn reserve(
    mm: &mut Mm<FakeMem>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    job: JobId,
    pages: u64,
    v: u8,
) -> u64 {
    let id = vmos
        .create_with(jobs, pages, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.commit(mm, jobs, id.id, 0, pages).unwrap();
    for p in 0..pages {
        vmos.write(mm, jobs, id.id, p * PAGE, &[v]).unwrap();
    }
    id.id
}

/// Take page `p` of `id` out to slot `slot`, as the swap-out path will: the frame is freed here.
fn swap_out(mm: &mut Mm<FakeMem>, vmos: &mut Vmos, id: u64, p: u64, slot: u64) {
    let pfn = vmos
        .swap_out_page(id, p, slot, &|f| mm.db.is_pinned(f))
        .unwrap();
    mm.db.dec(pfn).unwrap();
}

/// Decommit `lo..hi` of `id` in steps with the pin predicate, as `vmo_decommit` does; returns whether the call kept a page (BAD_STATE).
fn decommit(
    mm: &mut Mm<FakeMem>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    id: u64,
    lo: u64,
    hi: u64,
) -> bool {
    assert_eq!(vmos.range_begin(jobs, id, lo, hi, None), Ok(true));
    let mut batch = [0u64; RANGE_STEP];
    for _ in 0..(hi - lo + 1) {
        let st = vmos
            .range_step(jobs, id, &mut batch, &|p, own| {
                mm.db.pins(p).is_some_and(|n| n > own)
            })
            .unwrap();
        vmos.range_free(mm, &batch[..st.n]);
        assert!(st.err.is_none());
        if st.done {
            return vmos.range_end(mm, jobs, id, true);
        }
    }
    panic!(
        "a decommit of {} pages did not end in that many steps",
        hi - lo
    );
}

#[test]
fn a_swapped_page_fails_closed_on_read_write_and_commit() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = reserve(&mut mm, &mut vmos, &mut jobs, job, 4, 7);
    let frames = vmos.frames_held();
    swap_out(&mut mm, &mut vmos, id, 2, 41);
    assert!(
        vmos.is_committed(id, 0, 4),
        "a page out on swap is committed"
    );
    assert_eq!(vmos.frames_held(), frames - 1, "the slot is no frame");
    let mut b = [9u8];
    assert_eq!(
        vmos.read(&mut mm, id, 2 * PAGE, &mut b),
        Err(VmoError::NeedPager)
    );
    assert_eq!(b, [9], "nothing was copied: not zeros");
    // (T324: the page is asked of the swap pager the slot names, as a pager's page is)
    let need = vmos.take_need().expect("a need was posted");
    assert_eq!((need.vmo.id, need.page), (id, 2));
    assert_eq!(
        vmos.write(&mut mm, &mut jobs, id, 2 * PAGE, &[1]),
        Err(VmoError::NeedPager)
    );
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, id, 2, 1),
        Err(VmoError::NeedPager)
    );
    assert_eq!(vmos.frames_held(), frames - 1, "no frame was made for it");
    exact(&vmos, &jobs, job);
    // the pages around it read and write as ever
    vmos.read(&mut mm, id, 3 * PAGE, &mut b).unwrap();
    assert_eq!(b, [7]);
    // and it comes back with its slot
    let pfn = mm.db.alloc().unwrap();
    assert_eq!(vmos.swap_in_page(id, 2, pfn), Some(41));
    vmos.read(&mut mm, id, 2 * PAGE, &mut b).unwrap();
}

#[test]
fn a_decommit_of_a_swapped_page_reads_zeros_and_gives_its_charge_back() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = reserve(&mut mm, &mut vmos, &mut jobs, job, 4, 7);
    swap_out(&mut mm, &mut vmos, id, 1, 5);
    assert_eq!(
        used(&jobs, job, Resource::Pages),
        4,
        "out on swap is still committed"
    );
    assert!(!decommit(&mut mm, &mut vmos, &mut jobs, id, 0, 4));
    assert_eq!(used(&jobs, job, Resource::Pages), 0);
    exact(&vmos, &jobs, job);
    let mut b = [9u8];
    vmos.read(&mut mm, id, PAGE, &mut b).unwrap();
    assert_eq!(b, [0], "the page is zeros once it was decommitted");
}

#[test]
fn a_pinned_page_is_not_written_out_and_a_decommit_keeps_it() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = reserve(&mut mm, &mut vmos, &mut jobs, job, 4, 7);
    let pfn = vmos.own_frame(id, 1).unwrap();
    mm.db.pin(pfn).unwrap();
    assert!(
        vmos.swap_out_page(id, 1, 9, &|f| mm.db.is_pinned(f))
            .is_none(),
        "PIN1: a pinned frame is never written out"
    );
    assert_eq!(vmos.own_frame(id, 1), Some(pfn));
    let kept = decommit(&mut mm, &mut vmos, &mut jobs, id, 0, 4);
    assert!(kept, "the call says a page stayed");
    assert_eq!(
        vmos.own_frame(id, 1),
        Some(pfn),
        "the pinned page is still there"
    );
    assert_eq!(
        used(&jobs, job, Resource::Pages),
        1,
        "and still charged: only the three that went are credited"
    );
    exact(&vmos, &jobs, job);
    let mut b = [0u8];
    vmos.read(&mut mm, id, PAGE, &mut b).unwrap();
    assert_eq!(b, [7], "with its contents");
    // unpinned, the next decommit takes it
    assert_eq!(mm.db.unpin(pfn), Ok(false));
    assert!(!decommit(&mut mm, &mut vmos, &mut jobs, id, 0, 4));
    assert_eq!(used(&jobs, job, Resource::Pages), 0);
}

#[test]
fn a_pinned_page_in_a_reserve_vmos_inherit_window_is_not_credited() {
    // the one shape where a RESERVE VMO is windowed: a snapshot hides its pages under it, and it keeps a copy it wrote itself
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = reserve(&mut mm, &mut vmos, &mut jobs, job, 8, 3);
    let c = vmos
        .child_prepare(
            &mut jobs,
            src,
            0,
            8,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src, 0, 8, ChildMode::Snapshot);
    vmos.write(&mut mm, &mut jobs, src, 2 * PAGE, &[8]).unwrap();
    let pfn = vmos.own_frame(src, 2).unwrap();
    mm.db.pin(pfn).unwrap();
    let before = used(&jobs, job, Resource::Pages);
    let charge = vmos.charge_of(src).unwrap();
    assert!(
        decommit(&mut mm, &mut vmos, &mut jobs, src, 0, 8),
        "a page stayed"
    );
    exact(&vmos, &jobs, job);
    assert_eq!(vmos.own_frame(src, 2), Some(pfn), "the pinned copy stays");
    // the seven pages that went are credited and the kept one is not (absolute: not only equal to the VMO's own books)
    assert_eq!(before - used(&jobs, job, Resource::Pages), 7);
    assert_eq!(charge - vmos.charge_of(src).unwrap(), 7);
    assert_eq!(mm.db.unpin(pfn), Ok(false));
    decommit(&mut mm, &mut vmos, &mut jobs, src, 0, 8);
    exact(&vmos, &jobs, job);
    assert_eq!(before - used(&jobs, job, Resource::Pages), 8);
}

#[test]
fn a_merge_of_a_hidden_node_keeps_a_swapped_page() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = reserve(&mut mm, &mut vmos, &mut jobs, job, 4, 6);
    swap_out(&mut mm, &mut vmos, src, 3, 77);
    let c = vmos
        .child_prepare(
            &mut jobs,
            src,
            0,
            4,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src, 0, 4, ChildMode::Snapshot);
    // the child goes: the hidden node (which holds the pages now) merges into the source
    vmos.release(&mut mm, &mut jobs, c.id).unwrap();
    vmos.drain_all(&mut mm, &mut jobs);
    let mut b = [9u8];
    assert_eq!(
        vmos.read(&mut mm, src, 3 * PAGE, &mut b),
        Err(VmoError::NeedPager),
        "the slot went with its page: not a hole that reads zeros"
    );
    vmos.read(&mut mm, src, 0, &mut b).unwrap();
    assert_eq!(b, [6]);
    exact(&vmos, &jobs, job);
}

#[test]
fn the_merge_without_a_swapped_page_is_exact_too() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = reserve(&mut mm, &mut vmos, &mut jobs, job, 4, 6);
    let c = vmos
        .child_prepare(
            &mut jobs,
            src,
            0,
            4,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src, 0, 4, ChildMode::Snapshot);
    vmos.release(&mut mm, &mut jobs, c.id).unwrap();
    vmos.drain_all(&mut mm, &mut jobs);
    exact(&vmos, &jobs, job);
}

#[test]
fn a_shrink_of_a_reserve_vmo_credits_a_page_it_copied_once() {
    // (a snapshot hides eight pages under the source; the source writes page 6 and keeps its own copy of it; a shrink to 4 pages gives back four pages,
    // not five: the copy and the hidden node's page it shadows are one page of the source's)
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = reserve(&mut mm, &mut vmos, &mut jobs, job, 8, 3);
    let c = vmos
        .child_prepare(
            &mut jobs,
            src,
            0,
            8,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, src, 0, 8, ChildMode::Snapshot);
    vmos.write(&mut mm, &mut jobs, src, 6 * PAGE, &[8]).unwrap();
    vmos.set_resizable(src);
    let before = used(&jobs, job, Resource::Pages);
    assert_eq!(vmos.range_begin(&mut jobs, src, 4, 8, Some(4)), Ok(true));
    let mut batch = [0u64; RANGE_STEP];
    for _ in 0..5 {
        let st = vmos
            .range_step(&mut jobs, src, &mut batch, &|_, _| false)
            .unwrap();
        vmos.range_free(&mut mm, &batch[..st.n]);
        if st.done {
            break;
        }
    }
    vmos.range_end(&mut mm, &mut jobs, src, true);
    exact(&vmos, &jobs, job);
    assert_eq!(before - used(&jobs, job, Resource::Pages), 4);
}

/// KLIM4: a grow-down stack's batch (`commit_growth`) leaves a page out on swap alone (it is committed and charged), where `vmo_commit` of the same range posts
/// the need for it (the test above). The two were one function for a while, and `vmo_commit` of a swapped page succeeded: this pins the difference.
#[test]
fn a_stack_batch_skips_a_swapped_page_and_vmo_commit_does_not() {
    let (mut mm, mut vmos, mut jobs) = world();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = reserve(&mut mm, &mut vmos, &mut jobs, job, 4, 7);
    swap_out(&mut mm, &mut vmos, id, 2, 41);
    let frames = vmos.frames_held();
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, id, 0, 4),
        Err(VmoError::NeedPager)
    );
    assert_eq!(vmos.commit_growth(&mut mm, &mut jobs, id, 0, 4), Ok(()));
    assert_eq!(
        vmos.frames_held(),
        frames,
        "the swapped page was left alone"
    );
    exact(&vmos, &jobs, job);
}
