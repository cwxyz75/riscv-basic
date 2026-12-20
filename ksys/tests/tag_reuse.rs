//! VID2 (OD415, CNT1): a family's tag is a place, and it is given again once its slot's generations wrap. The paths that open a family by its tag alone
//! (`MemAccess::family_of`: a walk's end, the fence's collection, the copy sync's next entry) must be right when a later family has the tag. Each is a path
//! of the table of 26/6 bits (64 generations, so a tag comes round in 64 families) over `kcore::vmofam::Families`, whose tags are the kernel's `FamSlots`.
//!
//! Two things make them right, and each test pins the one that applies:
//! * the work the tag stands for **keeps the family from going** (a copy walk's count, a logged copy, a DMA build's pages, a fence sleeper's list; not a snapshot walk's fence), so the tag is not given again
//!   while it is owed (`..._is_not_given_again_while_...`);
//! * the work that is done by ref or by thread compares what it finds (the uid of a VMO; a thread's id, which is never reused) and so does nothing to a
//!   later family that has the tag (`..._leaves_the_later_family_alone`).
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, VmoRef};
use kcore::fence::{collect, Sleepers, VecSleepers};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs};
use kcore::pagetable::Perms;
use kcore::vmofam::{Families, MemAccess, MAX_INDEX_BITS};
use kcore::Mm;
use ksys::walks::{copy_next, walk_end, CopyNext, VmoWalk, WalkEnd};

fn mm() -> Mm<FakeMem> {
    Mm {
        db: FrameDb::new(4000, 1000),
        mem: FakeMem::default(),
    }
}

/// The tag of a VMO's id.
fn tag(r: VmoRef) -> u64 {
    r.id >> 32
}

/// A new family of one VMO of 4 pages written once, and a SNAPSHOT child of it, attached: (source, child).
fn pair(acc: &mut dyn MemAccess<FakeMem>) -> (VmoRef, VmoRef) {
    let uid = acc.uids(1).unwrap();
    let f = acc.fresh().unwrap();
    f.vmos.reserve_one().unwrap();
    let src = f.vmos.create_in(f.jobs, 4, JobId::ROOT, uid).unwrap();
    f.vmos.write(f.mm, f.jobs, src.id, 0, &[1]).unwrap();
    f.vmos.reserve_n(2).unwrap();
    let uids = f.vmos.host_uids(2);
    let child = f
        .vmos
        .child_prepare_as(
            f.jobs,
            src.id,
            0,
            4,
            JobId::ROOT,
            ChildMode::Snapshot,
            true,
            uids,
        )
        .unwrap();
    f.vmos
        .child_attach(f.jobs, child.id, src.id, 0, 4, ChildMode::Snapshot);
    acc.end();
    (src, child)
}

/// A new family of one VMO.
fn one(acc: &mut dyn MemAccess<FakeMem>) -> VmoRef {
    let uid = acc.uids(1).unwrap();
    let f = acc.fresh().unwrap();
    f.vmos.reserve_one().unwrap();
    let r = f.vmos.create_in(f.jobs, 1, JobId::ROOT, uid).unwrap();
    acc.end();
    r
}

fn release(acc: &mut dyn MemAccess<FakeMem>, r: VmoRef) {
    let f = acc.fam(r);
    f.vmos.release(f.mm, f.jobs, r.id).unwrap();
    acc.end();
}

/// Families of one VMO made and ended in turn, `n` times: the tags they had (every family is gone when this returns, and the slots they used are free).
fn churn(acc: &mut dyn MemAccess<FakeMem>, n: usize) -> Vec<u64> {
    (0..n)
        .map(|_| {
            let r = one(acc);
            release(acc, r);
            tag(r)
        })
        .collect()
}

/// Families of one VMO made and ended until one has `want`'s tag: that family's VMO is made and left alive. Fails the test if 200 do not.
fn until_tag(acc: &mut dyn MemAccess<FakeMem>, want: u64) -> VmoRef {
    for _ in 0..200 {
        let r = one(acc);
        if tag(r) == want {
            return r;
        }
        release(acc, r);
    }
    panic!("the tag {want:#x} did not come round in 200 families");
}

/// A SNAPSHOT walk is under way (the fence up on both VMOs) and its source is released (the walk holds no reference on it): the family stays while the child
/// lives (a live VMO keeps it, as it would without any walk), so its tag is not given again around it, and the walk's end (opened by the tag) takes the fence down.
/// The walk itself holds the family by nothing: if the child went too, the end would be a stale one, which `a_stale_snapshot_end_leaves_the_later_family_alone` pins.
#[test]
fn a_snapshot_walks_end_by_the_tag_finds_the_family_its_child_keeps() {
    let (mut mm, mut jobs) = (mm(), Jobs::new());
    let mut fams = Families::with_index_bits(MAX_INDEX_BITS);
    let mut acc = fams.access(&mut mm, &mut jobs);
    let (src, child) = pair(&mut acc);
    let f = acc.fam(src);
    f.vmos.snapshot_fence(src.id, child.id);
    let mut w = VmoWalk::EMPTY;
    w.begin_own(
        f.vmos,
        (src.id, 0, 4),
        WalkEnd::Snapshot { source: src, child },
    );
    acc.end();
    release(&mut acc, src);
    // (200 families through the other slot: three rounds of its generations, and the walk's family's slot is never taken)
    let tags = churn(&mut acc, 200);
    assert!(
        tags.iter().all(|&t| t != tag(src)),
        "a family was given the tag of a family that is owed a walk's end"
    );
    assert!(acc.fam(child).vmos.is_snapshotting(child.id));
    acc.end();
    walk_end(&mut acc, &w);
    assert!(
        !acc.fam(child).vmos.is_snapshotting(child.id),
        "the end found its family by the tag and took the fence down"
    );
    acc.end();
}

/// A walk's end that comes after its family went and the tag came round (a stale end: the walk holds no reference, so the source and the child may
/// both be released while it is under way) finds the later family by the tag and leaves it alone: `snapshot_unfence` compares the uid of each ref, and the later family's VMOs
/// have the same ids and other uids. The later family has a walk of its own under way, and its fence stays up.
#[test]
fn a_stale_snapshot_end_leaves_the_later_family_alone() {
    let (mut mm, mut jobs) = (mm(), Jobs::new());
    let mut fams = Families::with_index_bits(MAX_INDEX_BITS);
    let mut acc = fams.access(&mut mm, &mut jobs);
    let (src, child) = pair(&mut acc);
    let mut w = VmoWalk::EMPTY;
    let f = acc.fam(src);
    w.begin_own(
        f.vmos,
        (src.id, 0, 4),
        WalkEnd::Snapshot { source: src, child },
    );
    acc.end();
    release(&mut acc, child);
    release(&mut acc, src);
    // the family is gone; make families until the tag comes round, as a pair with a fence of its own
    let mut later = None;
    for _ in 0..200 {
        let (s2, c2) = pair(&mut acc);
        if tag(s2) == tag(src) {
            later = Some((s2, c2));
            break;
        }
        release(&mut acc, c2);
        release(&mut acc, s2);
    }
    let (s2, c2) = later.expect("the tag came round");
    assert_eq!(s2.id, src.id, "the same place");
    assert_eq!(c2.id, child.id);
    assert_ne!((s2.uid, c2.uid), (src.uid, child.uid));
    acc.fam(s2).vmos.snapshot_fence(s2.id, c2.id);
    acc.end();
    walk_end(&mut acc, &w); // the old walk's end: by the tag, it opens the later family
    let f = acc.fam(c2);
    assert!(
        f.vmos.is_snapshotting(c2.id) && f.vmos.is_snapshotting(s2.id),
        "the stale end took the later family's fence down"
    );
    acc.end();
    // its own end does
    let f = acc.fam(s2);
    let mut w2 = VmoWalk::EMPTY;
    w2.begin_own(
        f.vmos,
        (s2.id, 0, 4),
        WalkEnd::Snapshot {
            source: s2,
            child: c2,
        },
    );
    acc.end();
    walk_end(&mut acc, &w2);
    assert!(!acc.fam(c2).vmos.is_snapshotting(c2.id));
}

/// A copy walk under way **keeps its family** (`Vmos::is_empty`): even with every VMO of it released, the count of walks under way holds it, so the tag is not
/// given again until the walk's end (opened by the tag) counts the walk down. Then the family goes, and the tag comes round.
#[test]
fn a_copy_walks_family_tag_is_not_given_again_while_the_walk_lives() {
    let (mut mm, mut jobs) = (mm(), Jobs::new());
    let mut fams = Families::with_index_bits(MAX_INDEX_BITS);
    let mut other =
        kcore::aspace::AddressSpace::new(kcore::pagetable::PageTable::new(&mut mm).unwrap());
    let mut acc = fams.access(&mut mm, &mut jobs);
    let (src, child) = pair(&mut acc);
    let rw = Perms {
        read: true,
        write: true,
        exec: false,
        user: true,
    };
    let f = acc.fam(src);
    other
        .map_region(f.vmos, 0x4000_0000, 4, src, 0, rw)
        .unwrap();
    f.vmos.set_logger(5);
    f.vmos.write(f.mm, f.jobs, src.id, 0, &[2]).unwrap();
    assert!(f.vmos.copies_pending(), "the write was logged by thread 5");
    let mut w = VmoWalk::EMPTY;
    assert_eq!(
        w.begin_copy(f.vmos, 5),
        CopyNext::Begun,
        "the thread's entry"
    );
    let node = w.vmo();
    acc.end();
    // every VMO of the family goes, and every mapping
    {
        let f = acc.fam(src);
        other
            .unmap_region(f.mm, f.vmos, f.jobs, 0x4000_0000)
            .unwrap();
        acc.end();
    }
    release(&mut acc, child);
    if acc.fam(node).vmos.uid(node.id).is_some() {
        release(&mut acc, node);
    }
    assert_eq!(acc.family_of(src).vmos.count(), 0, "no VMO is left");
    assert!(
        acc.family_of(src).vmos.copies_pending(),
        "the walk is under way"
    );
    acc.end();
    let tags = churn(&mut acc, 200);
    assert!(
        tags.iter().all(|&t| t != tag(src)),
        "a family was given the tag of a family that has a copy walk under way"
    );
    assert!(
        acc.family_of(src).vmos.copies_pending(),
        "after 200 families the family is still there with its walk"
    );
    while walk_end(&mut acc, &w) {}
    assert!(
        !acc.family_of(src).vmos.copies_pending(),
        "the end counted the walk down in its own family"
    );
    acc.end();
    // (the family goes at the next section, and the tag comes round)
    let g = until_tag(&mut acc, tag(src));
    assert_eq!(g.id >> 32, src.id >> 32);
}

/// The copy sync's next entry is found by the tag and the thread's id: a thread's entries are in the family it logged into, and a later family that has the tag has
/// none of them (thread ids are never reused). `copy_next` of the old tag finds the later family and no entry of the thread, `None`, and the later family's own
/// entry (thread 6's) is left in its log.
#[test]
fn the_copy_syncs_next_entry_by_an_old_tag_leaves_the_later_family_alone() {
    let (mut mm, mut jobs) = (mm(), Jobs::new());
    let mut fams = Families::with_index_bits(MAX_INDEX_BITS);
    let mut other =
        kcore::aspace::AddressSpace::new(kcore::pagetable::PageTable::new(&mut mm).unwrap());
    let mut acc = fams.access(&mut mm, &mut jobs);
    let (src, child) = pair(&mut acc);
    release(&mut acc, child);
    release(&mut acc, src);
    // the family has gone (thread 5 owed it nothing); the later family that has its tag has an entry of thread 6
    let (mut s2, mut c2) = pair(&mut acc);
    for _ in 0..200 {
        if tag(s2) == tag(src) {
            break;
        }
        release(&mut acc, c2);
        release(&mut acc, s2);
        (s2, c2) = pair(&mut acc);
    }
    assert_eq!(tag(s2), tag(src), "the tag came round");
    let _ = c2;
    let f = acc.fam(s2);
    f.vmos.set_logger(6);
    // (a log entry needs a mapper: a region of the later family's source in a space)
    let rw = Perms {
        read: true,
        write: true,
        exec: false,
        user: true,
    };
    other.map_region(f.vmos, 0x4000_0000, 4, s2, 0, rw).unwrap();
    f.vmos.write(f.mm, f.jobs, s2.id, 0, &[2]).unwrap();
    assert!(f.vmos.copies_pending(), "thread 6's write was logged");
    acc.end();
    let mut w = VmoWalk::EMPTY;
    assert_eq!(
        copy_next(&mut acc, src.id, 5, &mut w),
        CopyNext::None,
        "thread 5 has no entry in the later family"
    );
    let f = acc.family_of(s2);
    assert_eq!(
        f.vmos.copy_entries().len(),
        1,
        "thread 6's entry is still there"
    );
    acc.end();
    assert_eq!(
        copy_next(&mut acc, s2.id, 6, &mut w),
        CopyNext::Begun,
        "and thread 6 finds it"
    );
}

/// The fence's collection opens the family by the tag, and picks the sleepers **by `VmoRef`, uid included**: with a later family that has the tag, the
/// section it opens is the later family's, and a sleeper of the later family's VMO (the same id, another uid) is not woken by a walk's end that
/// collects the old ref. The family whose list has sleepers linked is not removed meanwhile (the kernel's `Session::end`), so the tag is not given again while one is.
#[test]
fn the_fence_collection_by_an_old_tag_wakes_only_the_old_refs_sleepers() {
    let (mut mm, mut jobs) = (mm(), Jobs::new());
    let mut fams = Families::with_index_bits(MAX_INDEX_BITS);
    let mut acc = fams.access(&mut mm, &mut jobs);
    let old = one(&mut acc);
    release(&mut acc, old);
    let later = until_tag(&mut acc, tag(old));
    assert_eq!(later.id, old.id, "the same place");
    assert_ne!(later.uid, old.uid);
    // the later family's VMO has a sleeper (thread 9), and the old ref's sleeper (thread 8) is on the same list
    let mut s = VecSleepers::default();
    let (a, b) = (s.make(8, old), s.make(9, later));
    s.link(a);
    s.link(b);
    let f = ksys::fence::collect_family(&mut acc, old);
    assert_eq!(
        f.vmos.uid(later.id),
        Some(later.uid),
        "the section is the later family's (opened by the tag)"
    );
    let mut out = [0u64; 4];
    let n = collect(&mut s, &[old], &mut out);
    assert_eq!((n, out[0]), (1, 8), "only the old ref's sleeper is picked");
    assert!(s.woken(a) && !s.woken(b) && s.linked(b));
}

/// The fence's join (`kcore::fence::join`, run under the pin `FamPin::of` takes by the tag) reads the holder by `VmoRef`: after the wrap, the family the tag finds
/// may be a later one, and a hold of its VMO (the same id, another uid) is not the stale ref's: the join answers `Ended` (the stale ref's VMO is gone) and links
/// nothing, so the sleeper returns and retries (`user::fence::wait`).
#[test]
fn a_fence_join_by_an_old_ref_after_the_wrap_links_nothing() {
    use kcore::fence::{join, Join};
    let (mut mm, mut jobs) = (mm(), Jobs::new());
    let mut fams = Families::with_index_bits(MAX_INDEX_BITS);
    let mut acc = fams.access(&mut mm, &mut jobs);
    let old = one(&mut acc);
    release(&mut acc, old);
    let later = until_tag(&mut acc, tag(old));
    assert_eq!(later.id, old.id);
    let f = acc.family_of(old); // (the pin finds the later family by the tag)
    f.vmos
        .protect_begin(later.id)
        .expect("a hold of the later VMO");
    f.vmos.set_walker(later.id, 77);
    let mut s = VecSleepers::default();
    let (stale, mine) = (s.make(8, old), s.make(9, later));
    assert_eq!(
        f.vmos.holder_view(old),
        None,
        "the stale ref has no hold in the later family"
    );
    assert_eq!(
        join(&mut s, stale, f.vmos.holder_view(old), 3),
        Join::Ended,
        "the stale ref's VMO is gone"
    );
    assert!(!s.linked(stale), "nothing was linked");
    let (now, _) = f.vmos.holder_view(later).expect("the later VMO");
    assert_eq!(
        join(&mut s, mine, f.vmos.holder_view(later), now),
        Join::Joined(Some(77)),
        "the later ref's own join does link"
    );
}

/// A DMA build is begun in a family before any VMO of it exists, and finished or undone by the tag alone (`ksys::iodomain::dma_publish`): the build's pages
/// in the family's count keep it from going (`Vmos::is_empty`), so the tag is not given again until the build ends, and the end finds the same family.
#[test]
fn a_dma_builds_family_tag_is_not_given_again_while_it_is_built() {
    let (mut mm, mut jobs) = (mm(), Jobs::new());
    let mut fams = Families::with_index_bits(MAX_INDEX_BITS);
    let mut acc = fams.access(&mut mm, &mut jobs);
    let uid = acc.uids(1).unwrap();
    let f = acc.fresh().unwrap();
    let b = f.vmos.dma_begin(f.jobs, 2, JobId::ROOT, uid).unwrap();
    let id = b.family_id();
    acc.end();
    let tags = churn(&mut acc, 200);
    assert!(
        tags.iter().all(|&t| t != id >> 32),
        "a family was given the tag of a family whose DMA build is not over"
    );
    // the end, by the tag: the same family, which then goes
    let f = acc.family_of(VmoRef { id, uid: 0 });
    f.vmos.dma_abort(f.mm, f.jobs, b);
    acc.end();
    let g = until_tag(&mut acc, id >> 32);
    assert_eq!(g.id >> 32, id >> 32, "after the build the tag came round");
}

/// VID2 review: a family kept **only by its copy log** (no VMO left: `live` is 0) is not empty, so its tag is not given again: `Vmos::is_empty` has a
/// `copies_pending` term of its own. A write to a SNAPSHOT's source is logged for the thread to sync, then the mapping, the child and the source all go.
#[test]
fn a_family_with_only_a_pending_copy_is_not_empty() {
    let (mut mm, mut jobs) = (mm(), Jobs::new());
    let mut vmos = kcore::aspace::Vmos::new();
    let mut other =
        kcore::aspace::AddressSpace::new(kcore::pagetable::PageTable::new(&mut mm).unwrap());
    let src = vmos.create(&mut jobs, 4);
    vmos.reserve_n(2).unwrap();
    let uids = vmos.host_uids(2);
    let child = vmos
        .child_prepare_as(
            &mut jobs,
            src.id,
            0,
            4,
            JobId::ROOT,
            ChildMode::Snapshot,
            true,
            uids,
        )
        .unwrap();
    vmos.child_attach(&mut jobs, child.id, src.id, 0, 4, ChildMode::Snapshot);
    let rw = Perms {
        read: true,
        write: true,
        exec: false,
        user: true,
    };
    other
        .map_region(&mut vmos, 0x4000_0000, 4, src, 0, rw)
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[2]).unwrap();
    assert!(vmos.copies_pending(), "the write was logged");
    other
        .unmap_region(&mut mm, &mut vmos, &mut jobs, 0x4000_0000)
        .unwrap();
    vmos.release(&mut mm, &mut jobs, child.id).unwrap();
    vmos.release(&mut mm, &mut jobs, src.id).unwrap();
    vmos.drain_all(&mut mm, &mut jobs);
    let t = vmos.totals();
    assert_eq!(
        (t.live, t.frames),
        (0, 0),
        "no VMO and no frame is left: only the log"
    );
    assert!(vmos.copies_pending(), "the entry is still owed");
    let mut w = ksys::walks::VmoWalk::EMPTY;
    assert!(
        !vmos.is_empty(),
        "a family whose only claim is a logged copy is not empty"
    );
    // (the entry taken by a walk that is under way: the count of walks holds it the same)
    assert_eq!(w.begin_copy(&mut vmos, 0), ksys::walks::CopyNext::Begun);
    assert!(vmos.copy_entries().is_empty());
    assert!(
        !vmos.is_empty(),
        "a family whose only claim is a copy walk under way is not empty"
    );
}
