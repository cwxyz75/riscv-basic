//! `Vmos::commit` (slice V): the creator pays up front. Hand-derived scenarios: a commit charges the VMO's
//! job and takes frames now, later touches charge nothing, a refusal changes nothing (all or nothing, the
//! ledger and the frame count exactly as before), and destroying credits exactly what was committed. A refused `write` changes nothing either
//! (T307 B, `write_is_all_or_nothing`).
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

fn mm(frames: usize) -> Mm<FakeMem> {
    Mm {
        db: FrameDb::new(2000, frames),
        mem: FakeMem::default(),
    }
}

fn job(jobs: &mut kcore::job::Jobs, pages: u64) -> JobId {
    jobs.create(
        JobId::ROOT,
        Limits {
            processes: 8,
            threads: 8,
            pages,
            jobs: 8,
            objects: 64,
            ipc_bytes: 1 << 20,
            kernel_bytes: 0,
            large_pages: kcore::job::UNLIMITED,
            ..Limits::UNLIMITED
        },
    )
    .unwrap()
}

fn used(jobs: &kcore::job::Jobs, j: JobId) -> u64 {
    jobs.usage(j).unwrap().get(Resource::Pages)
}

#[test]
fn a_commit_charges_now_and_a_later_touch_charges_nothing() {
    let mut mm = mm(100);
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let j = job(&mut jobs, 10);
    let id = vmos
        .create_with(&mut jobs, 8, j, true, vmos.host_uids(1))
        .unwrap();
    assert_eq!(
        used(&jobs, j),
        0,
        "a RESERVE VMO is charged nothing when made"
    );
    let free = mm.db.free_count();
    vmos.commit(&mut mm, &mut jobs, id.id, 2, 4).unwrap();
    assert_eq!(used(&jobs, j), 4);
    assert_eq!(mm.db.free_count(), free - 4);
    assert!(vmos.is_committed(id.id, 2, 4));
    assert!(
        !vmos.is_committed(id.id, 0, 3),
        "page 0 and 1 are not committed"
    );
    // committing again (overlapping) charges only the new pages
    vmos.commit(&mut mm, &mut jobs, id.id, 0, 4).unwrap();
    assert_eq!(used(&jobs, j), 6);
    // a touch of a committed page through a mapping charges nothing and cannot fail
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let va = 0xffff_ffd0_0000_0000u64;
    a.map_region(&mut vmos, va, 8, id, 0, Perms::RW).unwrap();
    let before = (used(&jobs, j), mm.db.free_count());
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, va + 3 * 4096, Access::Write)
        .unwrap();
    assert_eq!(
        before.0,
        used(&jobs, j),
        "a touch of a committed page is free"
    );
    let _ = before;
}

#[test]
fn a_refused_commit_changes_nothing() {
    let mut mm = mm(100);
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let j = job(&mut jobs, 5);
    let id = vmos
        .create_with(&mut jobs, 8, j, true, vmos.host_uids(1))
        .unwrap();
    vmos.commit(&mut mm, &mut jobs, id.id, 0, 2).unwrap();
    let (used0, free0) = (used(&jobs, j), mm.db.free_count());
    // 6 more would exceed the job's 5 pages: refused, and the 3 that fit are given back
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, id.id, 2, 6),
        Err(VmoError::Quota)
    );
    assert_eq!(
        (used(&jobs, j), mm.db.free_count()),
        (used0, free0),
        "nothing changed"
    );
    assert!(!vmos.is_committed(id.id, 2, 1));
    assert!(
        vmos.is_committed(id.id, 0, 2),
        "what was committed before stays"
    );
    // the same with the frames running out instead of the job's limit
    let mut small = mm_small();
    let mut v2 = Vmos::new();
    let j2 = job(&mut jobs, 100);
    let id2 = v2
        .create_with(&mut jobs, 10, j2, true, v2.host_uids(1))
        .unwrap();
    let free2 = small.db.free_count();
    assert_eq!(
        v2.commit(&mut small, &mut jobs, id2.id, 0, 10),
        Err(VmoError::NoMemory)
    );
    assert_eq!((used(&jobs, j2), small.db.free_count()), (0, free2));
}

fn mm_small() -> Mm<FakeMem> {
    mm(4)
}

#[test]
fn range_and_kind_errors() {
    let mut mm = mm(100);
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let id = vmos.create(&mut jobs, 4).id;
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, id, 3, 2),
        Err(VmoError::OutOfRange)
    );
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, id, u64::MAX, 2),
        Err(VmoError::OutOfRange)
    );
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, 999, 0, 1),
        Err(VmoError::Gone)
    );
    assert!(
        vmos.commit(&mut mm, &mut jobs, id, 0, 0).is_ok(),
        "an empty range is fine"
    );
    assert!(
        !vmos.is_committed(id, 3, 2),
        "past the end is never committed"
    );
    assert!(!vmos.is_committed(999, 0, 1));
}

#[test]
fn destroying_credits_exactly_what_was_committed() {
    let mut mm = mm(100);
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let j = job(&mut jobs, 10);
    let free = mm.db.free_count();
    let id = vmos
        .create_with(&mut jobs, 8, j, true, vmos.host_uids(1))
        .unwrap();
    vmos.commit(&mut mm, &mut jobs, id.id, 0, 5).unwrap();
    assert_eq!(used(&jobs, j), 5);
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    assert_eq!(used(&jobs, j), 0, "credited back");
    assert_eq!(mm.db.free_count(), free, "frames back");
}

#[test]
fn a_failed_commit_over_already_committed_pages_keeps_them_and_double_credits_nothing() {
    let mut mm = mm(100);
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let j = job(&mut jobs, 5);
    let id = vmos
        .create_with(&mut jobs, 8, j, true, vmos.host_uids(1))
        .unwrap();
    vmos.commit(&mut mm, &mut jobs, id.id, 0, 3).unwrap();
    // pages 0-2 are already ours; 0..8 would need five more (total 8 > 5): refused, nothing changes
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, id.id, 0, 8),
        Err(VmoError::Quota)
    );
    assert_eq!(
        used(&jobs, j),
        3,
        "the earlier pages are still charged exactly once"
    );
    assert!(vmos.is_committed(id.id, 0, 3));
    let free = mm.db.free_count();
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    assert_eq!(used(&jobs, j), 0);
    assert_eq!(mm.db.free_count(), free + 3);
}

/// Everything a refused write must leave as it was: the free frames, the job's pages and kernel bytes, and for each VMO its charge, its committed
/// pages and the frame each page shows (and whether the VMO owns it).
#[allow(clippy::type_complexity)]
fn state(
    mm: &Mm<FakeMem>,
    vmos: &Vmos,
    jobs: &kcore::job::Jobs,
    j: JobId,
    ids: &[u64],
) -> (
    bool,
    usize,
    u64,
    u64,
    Vec<(Option<u64>, Option<u64>, Vec<Option<(u64, bool)>>)>,
) {
    let per = ids
        .iter()
        .map(|&id| {
            let n = vmos.pages(id).unwrap();
            (
                vmos.charge_of(id),
                vmos.committed_pages(id),
                (0..n).map(|p| vmos.frame_info(id, p)).collect(),
            )
        })
        .collect();
    (
        vmos.has_copies(),
        mm.db.free_count(),
        used(jobs, j),
        jobs.usage(j).unwrap().get(Resource::KernelBytes),
        per,
    )
}

/// A write of `len` bytes at `off` of VMO `id` when the machine has only `free` frames left: refused with NO_MEMORY, and nothing changed (V2). Then,
/// with the frames back, the same write succeeds and reads back.
#[allow(clippy::too_many_arguments)]
fn refused_then_written(
    mm: &mut Mm<FakeMem>,
    vmos: &mut Vmos,
    jobs: &mut kcore::job::Jobs,
    j: JobId,
    ids: &[u64],
    (id, off, len): (u64, u64, usize),
    free: usize,
    what: &str,
) {
    let mut held = vec![];
    while mm.db.free_count() > free {
        held.push(mm.db.alloc().unwrap());
    }
    let before = state(mm, vmos, jobs, j, ids);
    let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8 + 1).collect();
    assert_eq!(
        vmos.write(mm, jobs, id, off, &data),
        Err(VmoError::NoMemory),
        "{what}: refused"
    );
    assert_eq!(
        state(mm, vmos, jobs, j, ids),
        before,
        "{what}: a refused write leaves the frames, the ledger and every page as they were"
    );
    vmos.audit_families(false).unwrap();
    assert_eq!(
        used(jobs, j),
        vmos.charged_pages(),
        "{what}: the job's pages are the VMOs' charge"
    );
    for pfn in held {
        mm.db.dec(pfn).unwrap();
    }
    vmos.write(mm, jobs, id, off, &data).unwrap();
    let mut back = vec![0u8; len];
    vmos.read(mm, id, off, &mut back).unwrap();
    assert_eq!(back, data, "{what}: the write, once there are frames");
    vmos.audit_families(false).unwrap();
    assert_eq!(used(jobs, j), vmos.charged_pages(), "{what}");
}

/// T307 B (T58 (3)), V2: `vmo_write` is all or nothing. A write refused part-way (the frames run out after some of its pages had theirs) leaves the
/// free frames, the job's ledger, the committed pages and what every page shows exactly as before, on a plain VMO, a RESERVE VMO whose pages a SNAPSHOT shares, a PRIVATE child
/// (over a page decommitted to a hole) and a member of a SNAPSHOT family whose first page would be taken over, not copied. The job is at its page
/// limit throughout: a write is paid for already, so the limit refuses nothing, and the machine's frames are what runs out. The family audit holds
/// after each.
#[test]
fn write_is_all_or_nothing() {
    let mut mm = mm(200);
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let mut lim = Limits::UNLIMITED;
    lim.pages = 1000;
    let j = jobs.create(JobId::ROOT, lim).unwrap();
    // a plain VMO, and a RESERVE one with pages 0 to 5 committed
    let plain = vmos.create_in(&mut jobs, 8, j, vmos.host_uids(1)).unwrap();
    let reserve = vmos
        .create_with(&mut jobs, 8, j, true, vmos.host_uids(1))
        .unwrap();
    vmos.commit(&mut mm, &mut jobs, reserve.id, 0, 6).unwrap();
    // (and a SNAPSHOT of it, so that its committed pages are inherited: a write copies them)
    vmos.reserve_n(2).unwrap();
    let rsnap = vmos
        .child_prepare(
            &mut jobs,
            reserve.id,
            0,
            8,
            j,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, rsnap.id, reserve.id, 0, 8, ChildMode::Snapshot);
    // a PRIVATE child of a source with every page written, and its page 1 decommitted to a hole
    let src = vmos.create_in(&mut jobs, 8, j, vmos.host_uids(1)).unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[9u8; 8 * 4096])
        .unwrap();
    vmos.reserve_n(2).unwrap();
    let private = vmos
        .child_prepare(
            &mut jobs,
            src.id,
            0,
            8,
            j,
            ChildMode::Private,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, private.id, src.id, 0, 8, ChildMode::Private);
    vmos.decommit(&mut mm, &mut jobs, private.id, 1, 1).unwrap();
    // a SNAPSHOT family: the source's frames go to a hidden node both see; the source writes its page 0, so the snapshot's page 0 is seen by
    // nobody else and a write takes it over
    let base = vmos.create_in(&mut jobs, 8, j, vmos.host_uids(1)).unwrap();
    vmos.write(&mut mm, &mut jobs, base.id, 0, &[7u8; 8 * 4096])
        .unwrap();
    vmos.reserve_n(2).unwrap();
    let snap = vmos
        .child_prepare(
            &mut jobs,
            base.id,
            0,
            8,
            j,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, snap.id, base.id, 0, 8, ChildMode::Snapshot);
    vmos.write(&mut mm, &mut jobs, base.id, 0, &[8u8; 4096])
        .unwrap();
    while vmos.take_copy_of(0).is_some() {}
    // the job at its limit: every page it may have is charged
    lim.pages = used(&jobs, j);
    jobs.set_limits(j, lim).unwrap();
    let ids = [plain, reserve, rsnap, src, private, base, snap].map(|r| r.id);
    let (m, k) = (&mut mm, &mut jobs);
    refused_then_written(
        m,
        &mut vmos,
        k,
        j,
        &ids,
        (plain.id, 4096 + 10, 3 * 4096),
        2,
        "plain",
    );
    refused_then_written(
        m,
        &mut vmos,
        k,
        j,
        &ids,
        (reserve.id, 0, 4 * 4096),
        2,
        "RESERVE under a SNAPSHOT",
    );
    // (a write over a RESERVE page that was never committed is refused before anything is done)
    let before = state(m, &vmos, k, j, &ids);
    assert_eq!(
        vmos.write(m, k, reserve.id, 5 * 4096, &[1u8; 2 * 4096]),
        Err(VmoError::NotCommitted)
    );
    assert_eq!(
        state(m, &vmos, k, j, &ids),
        before,
        "RESERVE past the commit"
    );
    refused_then_written(
        m,
        &mut vmos,
        k,
        j,
        &ids,
        (private.id, 0, 4 * 4096),
        2,
        "PRIVATE child over a hole",
    );
    let hidden = vmos.frame_info(snap.id, 0).unwrap();
    assert!(!hidden.1, "the snapshot's page 0 is the hidden node's");
    refused_then_written(
        m,
        &mut vmos,
        k,
        j,
        &ids,
        (snap.id, 0, 4 * 4096),
        2,
        "SNAPSHOT member with a takeover",
    );
    assert_eq!(
        vmos.frame_info(snap.id, 0),
        Some((hidden.0, true)),
        "the write took the hidden node's frame over (no copy)"
    );
    for id in ids {
        vmos.release(&mut mm, &mut jobs, id).unwrap();
    }
    vmos.drain_all(&mut mm, &mut jobs);
    assert_eq!(used(&jobs, j), 0, "everything is credited back");
    assert_eq!(
        jobs.usage(j).unwrap().get(Resource::KernelBytes),
        0,
        "the index leaves too"
    );
    vmos.audit_families(false).unwrap();
}

/// T307 B review: a SNAPSHOT of a RESERVE VMO whose index spans several leaves, then both go (in either order): the job's kernel bytes (the index
/// leaves) and pages match what the VMOs hold after every step and come back to where they started.
#[test]
fn a_snapshot_of_a_reserve_vmo_gives_back_every_leaf() {
    for source_first in [true, false] {
        let mut mm = mm(400);
        let mut vmos = Vmos::new();
        let mut jobs = kcore::job::Jobs::new();
        let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let kb = |jobs: &kcore::job::Jobs| jobs.usage(j).unwrap().get(Resource::KernelBytes);
        let (p0, k0, free0) = (used(&jobs, j), kb(&jobs), mm.db.free_count());
        let r = vmos
            .create_with(&mut jobs, 130, j, true, vmos.host_uids(1))
            .unwrap();
        vmos.commit(&mut mm, &mut jobs, r.id, 0, 130).unwrap();
        assert_eq!(
            kb(&jobs) - k0,
            vmos.index_bytes_of_job(j),
            "after the commit"
        );
        vmos.reserve_n(2).unwrap();
        let s = vmos
            .child_prepare(
                &mut jobs,
                r.id,
                0,
                130,
                j,
                ChildMode::Snapshot,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, s.id, r.id, 0, 130, ChildMode::Snapshot);
        assert_eq!(
            kb(&jobs) - k0,
            vmos.index_bytes_of_job(j),
            "after the SNAPSHOT"
        );
        assert_eq!(
            used(&jobs, j) - p0,
            vmos.charged_pages(),
            "after the SNAPSHOT"
        );
        let (a, b) = if source_first { (r, s) } else { (s, r) };
        vmos.release(&mut mm, &mut jobs, a.id).unwrap();
        vmos.drain_all(&mut mm, &mut jobs);
        assert_eq!(
            kb(&jobs) - k0,
            vmos.index_bytes_of_job(j),
            "source first: {source_first}: after the first release"
        );
        assert_eq!(
            used(&jobs, j) - p0,
            vmos.charged_pages(),
            "source first: {source_first}: after the first release"
        );
        vmos.release(&mut mm, &mut jobs, b.id).unwrap();
        vmos.drain_all(&mut mm, &mut jobs);
        assert_eq!(
            (used(&jobs, j), kb(&jobs), mm.db.free_count()),
            (p0, k0, free0),
            "source first: {source_first}: everything back"
        );
    }
}
