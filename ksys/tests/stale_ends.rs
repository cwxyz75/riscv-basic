//! VID1 review: the ends and collections that are family-level work are opened by the family's tag, not by a VMO that may have gone, and a prepared child is
//! released and attached through the child. Each of these once opened the void (`MemAccess::fam` of a `VmoRef` whose VMO was released: the uid no
//! longer matches) and left a mark, a count, a sleeper or a child behind for good; each test is the one-section host form of that window.
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, RegionInfo, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs};
use kcore::pagetable::Perms;
use kcore::vmofam::{MemAccess, Single};
use kcore::Mm;
use ksys::walks::{walk_end, VmoWalk, WalkEnd};

fn mm() -> Mm<FakeMem> {
    Mm {
        db: FrameDb::new(4000, 1000),
        mem: FakeMem::default(),
    }
}

/// A source of `pages` pages and a SNAPSHOT child of it, attached (the source's pages are the child's to read).
fn snapshot(
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    mm: &mut Mm<FakeMem>,
    pages: u64,
) -> (VmoRef, VmoRef) {
    let src = vmos.create(jobs, pages);
    vmos.write(mm, jobs, src.id, 0, &[1]).unwrap();
    vmos.reserve_n(2).unwrap();
    let child = vmos
        .child_prepare_as(
            jobs,
            src.id,
            0,
            pages,
            JobId::ROOT,
            ChildMode::Snapshot,
            true,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(jobs, child.id, src.id, 0, pages, ChildMode::Snapshot);
    (src, child)
}

/// A SNAPSHOT's walk ends with its source gone (its handle closed meanwhile; the walk holds no reference): the end still takes the fence off the child. Opened
/// by the source's `VmoRef` it was the void, the child's fence stayed up and every write to the child was held off for good.
#[test]
fn a_snapshot_walks_end_takes_the_fence_off_the_child_when_the_source_went() {
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let (src, child) = snapshot(&mut vmos, &mut jobs, &mut mm, 4);
    vmos.snapshot_fence(src.id, child.id);
    let mut w = VmoWalk::EMPTY;
    w.begin_own(
        &vmos,
        (src.id, 0, 4),
        WalkEnd::Snapshot { source: src, child },
    );
    assert!(vmos.is_snapshotting(child.id));
    vmos.release(&mut mm, &mut jobs, src.id).unwrap();
    assert_eq!(vmos.uid(src.id), None, "the source went");
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    walk_end(&mut mem, &w);
    drop(mem);
    assert!(
        !vmos.is_snapshotting(child.id),
        "the end opened the family, not the void: the child's fence is down"
    );
}

/// A copy walk's end whose node went: the family's count of walks under way goes down (it holds takeovers and the copy log's merge off while it is up).
#[test]
fn a_copy_walks_end_counts_the_walk_down_when_its_node_went() {
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let (src, child) = snapshot(&mut vmos, &mut jobs, &mut mm, 4);
    // (a mapper, so that a write is logged as a copy the thread must sync)
    let mut other =
        kcore::aspace::AddressSpace::new(kcore::pagetable::PageTable::new(&mut mm).unwrap());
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
    let mut w = VmoWalk::EMPTY;
    assert_eq!(w.begin_copy(&mut vmos, 0), ksys::walks::CopyNext::Begun);
    let node = w.vmo();
    // (the walked node goes while the walk is under way: its last handle closed; the child below it keeps the family alive)
    other
        .unmap_region(&mut mm, &mut vmos, &mut jobs, 0x4000_0000)
        .unwrap();
    vmos.release(&mut mm, &mut jobs, node.id).unwrap();
    assert_eq!(vmos.uid(node.id), None, "the node went");
    assert!(vmos.copies_pending(), "the walk is under way");
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    while walk_end(&mut mem, &w) {}
    drop(mem);
    assert!(
        !vmos.copies_pending(),
        "the end opened the family, not the void: the walk is counted down"
    );
    vmos.release(&mut mm, &mut jobs, child.id).unwrap();
}

/// The end of a fence walk collects the sleepers of a family by its tag: the section it opens for a VMO that went is the family's, with the list the
/// sleepers are on, not the void's empty one.
#[test]
fn the_fence_collection_opens_the_family_of_a_vmo_that_went() {
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let (src, child) = snapshot(&mut vmos, &mut jobs, &mut mm, 4);
    vmos.release(&mut mm, &mut jobs, src.id).unwrap();
    assert_eq!(vmos.uid(src.id), None);
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    let f = ksys::fence::collect_family(&mut mem, src);
    assert_eq!(f.vmos.uid(child.id), Some(child.uid), "the family's store");
    drop(mem);
    // (and the section a `fam` of the same ref opens is the void: the contrast the helper exists for)
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(mem.fam(src).vmos.uid(child.id), None, "the void");
}

/// A SNAPSHOT clone's attach for a region whose source went: the child is attached through the child's own section and the call's reference on it is
/// released there (the region keeps its own). Opened by the source it was the void, and the child stayed with the call's reference for good.
#[test]
fn a_clone_attach_releases_the_childs_reference_when_the_source_went() {
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let src = vmos.create(&mut jobs, 4);
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[1]).unwrap();
    vmos.reserve_n(2).unwrap();
    let ch = vmos
        .child_prepare_as(
            &mut jobs,
            src.id,
            0,
            4,
            JobId::ROOT,
            ChildMode::Snapshot,
            true,
            vmos.host_uids(2),
        )
        .unwrap();
    let region = RegionInfo {
        start: 0x4000_0000,
        pages: 4,
        vmo: src,
        koid: 0,
        vmo_page: 0,
        perms: Perms::RW.user(),
        max_perms: Perms::RW.user(),
        grows: false,
        written: false,
        viewed: false,
    };
    vmos.release(&mut mm, &mut jobs, src.id).unwrap();
    let live = vmos.totals().live;
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    ksys::attach_clone_child(&mut mem, ch, &region);
    drop(mem);
    assert!(
        !vmos.is_file_copy(ch.id),
        "a clone of a region that no File made is no copy of a file"
    );
    assert_eq!(
        vmos.totals().live,
        live - 1,
        "the call's reference on the child was released through the child's family"
    );
}

/// `walk_next` opens `fam(w.vmo())` for a copy walk rooted at the node an entry logged. The root cannot leave while a node below it is alive: a released VMO
/// that has a child stays addressable under its own id and uid until its last child goes (only a hidden node merges away, and a logged node is a writer's,
/// never hidden), so the walk's every step opens the real family and the nodes below are visited; and once the last child is gone nothing is left below.
#[test]
fn a_released_root_stays_addressable_while_a_node_below_it_lives() {
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let src = vmos.create(&mut jobs, 4);
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[1]).unwrap();
    vmos.reserve_n(1).unwrap();
    let child = vmos
        .child_prepare_as(
            &mut jobs,
            src.id,
            0,
            4,
            JobId::ROOT,
            ChildMode::Private,
            true,
            vmos.host_uids(1),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, child.id, src.id, 0, 4, ChildMode::Private);
    vmos.release(&mut mm, &mut jobs, src.id).unwrap();
    assert_eq!(
        vmos.uid(src.id),
        Some(src.uid),
        "the root stays for its child"
    );
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(
        mem.fam(src).vmos.pages(src.id),
        Some(4),
        "its walk's sections open the real family"
    );
    drop(mem);
    vmos.release(&mut mm, &mut jobs, child.id).unwrap();
    assert_eq!(
        vmos.uid(src.id),
        None,
        "with its last child gone the root goes: nothing is below it"
    );
}

/// STR24 (review N2): a SNAPSHOT clone of a region made through a File (`viewed`) is marked as a copy of the file (`FB_COPY`), so its mappings are passed over by the stranger look as a File's are.
#[test]
fn a_clone_of_a_viewed_region_is_made_through_a_file() {
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let src = vmos.create(&mut jobs, 4);
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[1]).unwrap();
    vmos.reserve_n(2).unwrap();
    let ch = vmos
        .child_prepare_as(
            &mut jobs,
            src.id,
            0,
            4,
            JobId::ROOT,
            ChildMode::Snapshot,
            true,
            vmos.host_uids(2),
        )
        .unwrap();
    let region = RegionInfo {
        start: 0x4000_0000,
        pages: 4,
        vmo: src,
        koid: 0,
        vmo_page: 0,
        perms: Perms::RW.user(),
        max_perms: Perms::RW.user(),
        grows: false,
        written: false,
        viewed: true,
    };
    vmos.retain(ch.id).unwrap(); // (the region's own reference)
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    ksys::attach_clone_child(&mut mem, ch, &region);
    drop(mem);
    assert!(vmos.is_file_copy(ch.id), "the clone is a copy of the file");
}
