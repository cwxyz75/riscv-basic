//! VID1 (OD415, CNT1): a VMO's identity is its id **and its uid**. The uid is a 64-bit number given once, at creation, and never given again; every holder
//! outside the store keeps a `VmoRef { id, uid }`, and every section opened for a holder (`MemAccess::fam`) checks the uid: a ref whose id is now another VMO's,
//! or no VMO's, finds the empty store and answers as for a VMO that is gone. These are the acceptance checks of that rule: a stale ref (the id of a live VMO with
//! another uid, or of a released one) is gone to `pages`, `release`, `read` and `decommit` over both accessors (`Single`, the host's one store, and
//! `Families`, a store per family), and the live VMO is left as it was; a SNAPSHOT's child and the hidden node it makes have consecutive uids; a thousand
//! mixed creations are all distinct; the uid source gives out blocks that two harts never share, a pair that never straddles a block, and a refusal at the
//! counter's end that changes nothing.
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, VmoError, VmoGone, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs};
use kcore::vmofam::{Families, MemAccess, Single, UidCursor, UID_BLOCK, UID_LIMIT};
use kcore::Mm;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

fn mm() -> Mm<FakeMem> {
    Mm {
        db: FrameDb::new(512, 64),
        mem: FakeMem::default(),
    }
}

/// A VMO of four pages with its first page written, made through `m`: the way the kernel makes one (the uid first, then the family, then the store).
fn make(m: &mut dyn MemAccess<FakeMem>) -> VmoRef {
    let uid = m.uids(1).unwrap();
    let f = m.fresh().unwrap();
    f.vmos.reserve_one().unwrap();
    let r = f
        .vmos
        .create_in(f.jobs, 4, JobId::ROOT, uid)
        .expect("the root can commit");
    f.vmos.write(f.mm, f.jobs, r.id, 0, &[7]).unwrap();
    m.end();
    r
}

/// Every operation a holder of `stale` can ask of the store answers as for a VMO that is gone, and `live` is left as it was.
fn stale_is_gone(m: &mut dyn MemAccess<FakeMem>, live: VmoRef, stale: VmoRef, what: &str) {
    assert_eq!(stale.id, live.id, "{what}: the case is one id, two uids");
    assert_ne!(stale.uid, live.uid);
    let mut b = [0u8; 1];
    {
        let f = m.fam(stale);
        assert_eq!(f.vmos.pages(stale.id), None, "{what}: pages");
        assert_eq!(
            f.vmos.release(f.mm, f.jobs, stale.id),
            Err(VmoGone),
            "{what}: release"
        );
        assert_eq!(
            f.vmos.read(f.mm, stale.id, 0, &mut b),
            Err(VmoError::Gone),
            "{what}: read"
        );
        assert_eq!(
            f.vmos.decommit(f.mm, f.jobs, stale.id, 0, 1),
            Err(VmoError::Gone),
            "{what}: decommit"
        );
    }
    m.end();
    // (the live VMO: whole, its page still there, its one reference still its own)
    let f = m.fam(live);
    assert_eq!(
        f.vmos.pages(live.id),
        Some(4),
        "{what}: the live VMO is untouched"
    );
    assert_eq!(f.vmos.refs(live.id), Some(1), "{what}: and so is its count");
    f.vmos.read(f.mm, live.id, 0, &mut b).unwrap();
    assert_eq!(b[0], 7, "{what}: and its page");
    m.end();
}

fn stale_cases(m: &mut dyn MemAccess<FakeMem>, name: &str) {
    let live = make(m);
    let other = VmoRef {
        id: live.id,
        uid: live.uid + 1,
    };
    stale_is_gone(m, live, other, &format!("{name}, another uid"));
    // (a released VMO, then a ref to it: gone as well, and a ref with the right id but uid 0 is the `NONE` ref's, which names nothing)
    let none = VmoRef {
        id: live.id,
        uid: 0,
    };
    stale_is_gone(m, live, none, &format!("{name}, uid 0"));
    let doomed = make(m);
    {
        let f = m.fam(doomed);
        f.vmos.release(f.mm, f.jobs, doomed.id).unwrap();
    }
    m.end();
    let f = m.fam(doomed);
    assert_eq!(
        f.vmos.pages(doomed.id),
        None,
        "{name}: a released VMO is gone to its own ref"
    );
    assert_eq!(f.vmos.release(f.mm, f.jobs, doomed.id), Err(VmoGone));
    m.end();
}

#[test]
fn a_stale_ref_in_the_hosts_one_store_is_gone_and_the_live_vmo_is_untouched() {
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let mut one = Single::new(&mut mm, &mut vmos, &mut jobs);
    stale_cases(&mut one, "Single");
}

#[test]
fn a_stale_ref_among_the_families_is_gone_and_the_live_vmo_is_untouched() {
    let (mut mm, mut fams, mut jobs) = (mm(), Families::new(), Jobs::new());
    let mut acc = fams.access(&mut mm, &mut jobs);
    stale_cases(&mut acc, "Families");
}

/// A SNAPSHOT's child takes two uids, so that the hidden node a later attach makes has a uid of its own, the child's plus one; no other creation can be given it.
#[test]
fn a_snapshots_child_and_its_hidden_node_have_consecutive_uids() {
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    vmos.reserve_n(3).unwrap();
    let src = vmos
        .create_in(&mut jobs, 4, JobId::ROOT, vmos.host_uids(1))
        .unwrap();
    let child = vmos
        .child_prepare(
            &mut jobs,
            src.id,
            0,
            4,
            JobId::ROOT,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, child.id, src.id, 0, 4, ChildMode::Snapshot);
    let hidden = vmos
        .parent_of(child.id)
        .expect("the child hangs under a node");
    assert!(vmos.is_hidden(hidden));
    assert_eq!(
        vmos.uid(hidden),
        Some(child.uid + 1),
        "the node's uid is the child's plus one"
    );
    // (the next creation is neither)
    vmos.reserve_one().unwrap();
    let next = vmos
        .create_in(&mut jobs, 1, JobId::ROOT, vmos.host_uids(1))
        .unwrap();
    assert!(
        next.uid > child.uid + 1,
        "a later creation is given neither of the pair"
    );
    for id in [next.id, child.id, src.id] {
        let _ = vmos.release(&mut mm, &mut jobs, id);
    }
}

/// A thousand creations of every kind that takes a uid (plain, RESERVE, SNAPSHOT children with their nodes): every uid is given once.
#[test]
fn a_thousand_mixed_creations_are_given_distinct_uids() {
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let mut seen: HashSet<u64> = HashSet::new();
    let mut note = |uid: u64, n: u64| {
        for u in uid..uid + n {
            assert!(seen.insert(u), "uid {u} was given twice");
            assert_ne!(u, 0, "0 is the NONE ref's");
        }
    };
    let mut live: Vec<u64> = Vec::new();
    for i in 0..1000u64 {
        vmos.reserve_n(3).unwrap();
        match i % 4 {
            0 | 1 => {
                let r = vmos
                    .create_in(&mut jobs, 1, JobId::ROOT, vmos.host_uids(1))
                    .unwrap();
                note(r.uid, 1);
                live.push(r.id);
            }
            2 => {
                let r = vmos
                    .create_with(&mut jobs, 8, JobId::ROOT, true, vmos.host_uids(1))
                    .unwrap();
                note(r.uid, 1);
                live.push(r.id);
            }
            _ => {
                let src = *live.last().unwrap();
                let c = vmos
                    .child_prepare(
                        &mut jobs,
                        src,
                        0,
                        1,
                        JobId::ROOT,
                        ChildMode::Snapshot,
                        vmos.host_uids(2),
                    )
                    .unwrap();
                note(c.uid, 2);
                vmos.child_attach(&mut jobs, c.id, src, 0, 1, ChildMode::Snapshot);
                live.push(c.id);
            }
        }
        if live.len() > 40 {
            let id = live.remove(0);
            let _ = vmos.release(&mut mm, &mut jobs, id);
        }
    }
    assert_eq!(
        seen.len(),
        1000 + 250,
        "a thousand creations, a quarter of them two uids"
    );
}

/// The block logic of the kernel's uid source (`UidCursor`, one in each hart's record over one static counter): two harts' blocks never overlap across any
/// number of refills, a pair never straddles the end of a block, and past the counter's limit a take is refused with nothing changed (the cursor, and the
/// counter, which a refused call must not move towards a wrap).
#[test]
fn the_uid_blocks_of_two_harts_never_collide_and_a_pair_never_straddles() {
    let shared = AtomicU64::new(1);
    let (mut a, mut b) = (UidCursor::new(), UidCursor::new());
    let mut seen: HashSet<u64> = HashSet::new();
    // (uneven demand, so that the refills interleave: a takes mostly pairs, b singles; 5 * UID_BLOCK takes in all)
    for i in 0..(5 * UID_BLOCK) {
        let (c, n) = if i % 3 == 0 { (&mut a, 2) } else { (&mut b, 1) };
        let first = c.take(&shared, n).unwrap();
        for u in first..first + n {
            assert!(seen.insert(u), "uid {u} was given twice");
        }
        if n == 2 {
            assert_eq!(
                (first - 1) / UID_BLOCK,
                first / UID_BLOCK,
                "a pair of uids never straddles a block (blocks start at 1: the first, {first}, is not the last of its block)"
            );
        }
    }
    assert!(!seen.contains(&0));
    // refusal: the counter is past the limit, so the take that needs a block is refused, and nothing moves
    let at_end = AtomicU64::new(UID_LIMIT + 1);
    let mut c = UidCursor::new();
    assert_eq!(c.take(&at_end, 1), Err(abi::status::Status::NoMemory));
    assert_eq!(c, UidCursor::new(), "a refusal leaves the cursor as it was");
    assert_eq!(
        at_end.load(Ordering::Relaxed),
        UID_LIMIT + 1,
        "and the counter, however often it is asked"
    );
    for _ in 0..1000 {
        assert!(c.take(&at_end, 2).is_err());
    }
    assert_eq!(at_end.load(Ordering::Relaxed), UID_LIMIT + 1);
    // (a cursor that still holds uids keeps giving them past the limit: the refusal is at the refill)
    let near = AtomicU64::new(UID_LIMIT - UID_BLOCK + 1);
    let mut c = UidCursor::new();
    assert!(
        c.take(&near, 1).is_ok(),
        "the last block below the limit is given"
    );
    assert!(near.load(Ordering::Relaxed) > UID_LIMIT - UID_BLOCK + 1);
}

/// A cursor with one uid left, asked for two, takes a new block (the pair does not straddle), and the counter exactly at the limit still gives its block.
#[test]
fn a_pair_asked_of_a_block_with_one_uid_left_takes_a_new_block() {
    let shared = AtomicU64::new(1);
    let mut c = UidCursor::new();
    // (singles up to one short of the block's end, an odd number, then a pair)
    for _ in 0..(UID_BLOCK - 1) {
        c.take(&shared, 1).unwrap();
    }
    let first = c.take(&shared, 2).unwrap();
    assert_eq!(
        first,
        UID_BLOCK + 1,
        "the pair is the first two of the next block"
    );
    assert_eq!((first - 1) / UID_BLOCK, first / UID_BLOCK);
    // (a refused take with a uid left in hand: the cursor keeps it)
    let at_end = AtomicU64::new(UID_LIMIT + 1);
    let mut d = UidCursor::new();
    assert!(d.take(&at_end, 1).is_err());
    let exact = AtomicU64::new(UID_LIMIT - UID_BLOCK + 1);
    assert!(
        UidCursor::new().take(&exact, 1).is_ok(),
        "a block that ends at the limit is given"
    );
}

/// What a walk or a log keeps across sections names its VMO by id **and uid** (VID1 review; VID2 makes places again): a copy-log entry carries the uid its
/// node had when it was logged, the walk of it visits a node as the `VmoRef` it found, and the walk of a ref whose id names another VMO now is empty and
/// still keeps the ref it was asked about (for the walk's end, which opens its family by tag).
#[test]
fn a_copy_log_entry_and_a_walk_keep_the_uid_of_their_node() {
    use kcore::aspace::{AddressSpace, CopyTake};
    use kcore::mapwalk::MapperWalk;
    use kcore::pagetable::{PageTable, Perms};
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let src = vmos.create(&mut jobs, 4);
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[1]).unwrap();
    vmos.reserve_n(2).unwrap();
    let child = vmos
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
    vmos.child_attach(&mut jobs, child.id, src.id, 0, 4, ChildMode::Snapshot);
    let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let rw = Perms {
        read: true,
        write: true,
        exec: false,
        user: true,
    };
    space
        .map_region(&mut vmos, 0x4000_0000, 4, src, 0, rw)
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[2]).unwrap();
    let logged = *vmos.copy_entries().first().expect("the write was logged");
    assert_eq!(
        (logged.node, logged.uid),
        (src.id, src.uid),
        "the entry names its node by id and uid"
    );
    // (a walk begun from the entry, as the kernel's: the node's ref, and every visit names its node as the ref it found)
    let mut cursor = usize::MAX;
    let CopyTake::Entry(node, first, count) = vmos.take_copy_within(0, &mut cursor, usize::MAX)
    else {
        panic!("the entry is taken")
    };
    assert_eq!(node, src);
    let mut w = MapperWalk::new_of(&vmos, node, first, count);
    assert_eq!(w.vmo(), src);
    let v = w.next_visit(&vmos).expect("the mapper is visited");
    assert_eq!(v.node, src, "the visit's node carries the uid");
    // (an id that names another VMO now: no walk, and the ref it was asked about is kept)
    let other = VmoRef {
        id: src.id,
        uid: src.uid + 1_000_000,
    };
    let mut stale = MapperWalk::new_of(&vmos, other, first, count);
    assert!(
        stale.next_visit(&vmos).is_none(),
        "a walk of another VMO's place visits nothing"
    );
    assert_eq!(stale.vmo(), other);
    space
        .unmap_region(&mut mm, &mut vmos, &mut jobs, 0x4000_0000)
        .unwrap();
}

/// A walk in the middle of a node when the node's place is made again (VID2) does not read the new VMO's list of mappings: the uid the walk stamped on the node
/// is not the place's, so the node is over. (The owners of the new VMO are not the ones the change was made for.)
#[test]
fn a_walk_in_a_node_whose_place_was_made_again_leaves_the_node() {
    use kcore::aspace::AddressSpace;
    use kcore::mapwalk::MapperWalk;
    use kcore::pagetable::{PageTable, Perms};
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let src = vmos.create(&mut jobs, 4);
    let rw = Perms {
        read: true,
        write: true,
        exec: false,
        user: true,
    };
    let mut spaces: Vec<AddressSpace> = (0..2)
        .map(|_| AddressSpace::new(PageTable::new(&mut mm).unwrap()))
        .collect();
    for (i, s) in spaces.iter_mut().enumerate() {
        s.set_meter(JobId::ROOT);
        s.reserve_regions(&mut jobs, 1).unwrap();
        s.map_region(
            &mut vmos,
            0x4000_0000 + (i as u64) * 0x10_0000,
            4,
            src,
            0,
            rw,
        )
        .unwrap();
    }
    let mut w = MapperWalk::new(&vmos, src.id, 0, 4);
    let first = w.next_visit(&vmos).expect("the first mapper");
    assert_eq!(first.node, src);
    // (the node's place now holds another VMO: the walk's stamp is not its uid)
    vmos.reissue_uid(src.id, src.uid + 1_000_000);
    assert!(
        w.next_visit(&vmos).is_none(),
        "the second owner of the old node is not visited: the node the walk was in is not the one at its place"
    );
    vmos.reissue_uid(src.id, src.uid);
    for (i, s) in spaces.iter_mut().enumerate() {
        s.unmap_region(
            &mut mm,
            &mut vmos,
            &mut jobs,
            0x4000_0000 + (i as u64) * 0x10_0000,
        )
        .unwrap();
    }
}

/// A copy-log entry is extended by the next page of the same thread only when it names the same VMO: the same id with another uid (the place made again,
/// VID2) is a different node, so the second page is an entry of its own and its walk is not the first's.
#[test]
fn a_copy_log_entry_is_not_extended_across_a_uid_change() {
    use kcore::aspace::AddressSpace;
    use kcore::pagetable::{PageTable, Perms};
    let (mut mm, mut vmos, mut jobs) = (mm(), Vmos::new(), Jobs::new());
    let src = vmos.create(&mut jobs, 4);
    for p in 0..2 {
        vmos.write(&mut mm, &mut jobs, src.id, p * 4096, &[1])
            .unwrap();
    }
    vmos.reserve_n(2).unwrap();
    let child = vmos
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
    vmos.child_attach(&mut jobs, child.id, src.id, 0, 4, ChildMode::Snapshot);
    let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let rw = Perms {
        read: true,
        write: true,
        exec: false,
        user: true,
    };
    space.set_meter(JobId::ROOT);
    space.reserve_regions(&mut jobs, 1).unwrap();
    space
        .map_region(&mut vmos, 0x4000_0000, 4, src, 0, rw)
        .unwrap();
    // (a second page right after the first, by the same thread: one entry when the node is the same)
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[2]).unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 4096, &[2]).unwrap();
    assert_eq!(
        vmos.copy_entries().len(),
        1,
        "the same node: one run of two pages"
    );
    assert_eq!(vmos.copy_entries()[0].count, 2);
    // (the node's place made again between the two pages: two entries, one for each uid)
    let (mut vmos2, mut jobs2) = (Vmos::new(), Jobs::new());
    let src2 = vmos2.create(&mut jobs2, 4);
    for p in 0..2 {
        vmos2
            .write(&mut mm, &mut jobs2, src2.id, p * 4096, &[1])
            .unwrap();
    }
    vmos2.reserve_n(2).unwrap();
    let c2 = vmos2
        .child_prepare_as(
            &mut jobs2,
            src2.id,
            0,
            4,
            JobId::ROOT,
            ChildMode::Snapshot,
            true,
            vmos2.host_uids(2),
        )
        .unwrap();
    vmos2.child_attach(&mut jobs2, c2.id, src2.id, 0, 4, ChildMode::Snapshot);
    let mut space2 = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    space2.set_meter(JobId::ROOT);
    space2.reserve_regions(&mut jobs2, 1).unwrap();
    space2
        .map_region(&mut vmos2, 0x4000_0000, 4, src2, 0, rw)
        .unwrap();
    vmos2.write(&mut mm, &mut jobs2, src2.id, 0, &[2]).unwrap();
    vmos2.reissue_uid(src2.id, src2.uid + 1_000_000);
    vmos2
        .write(&mut mm, &mut jobs2, src2.id, 4096, &[2])
        .unwrap();
    let e = vmos2.copy_entries();
    assert_eq!(
        e.len(),
        2,
        "another uid at the same id: an entry of its own"
    );
    assert_ne!(e[0].uid, e[1].uid);
    vmos2.reissue_uid(src2.id, src2.uid);
    space
        .unmap_region(&mut mm, &mut vmos, &mut jobs, 0x4000_0000)
        .unwrap();
    space2
        .unmap_region(&mut mm, &mut vmos2, &mut jobs2, 0x4000_0000)
        .unwrap();
    // (a family with a copy still logged is not empty, so it is not retired: the sync that ends the entry opens it by its tag and finds it)
    vmos2.release(&mut mm, &mut jobs2, c2.id).unwrap();
    vmos2.release(&mut mm, &mut jobs2, src2.id).unwrap();
    vmos2.drain_all(&mut mm, &mut jobs2);
    assert_eq!(vmos2.count(), 0, "no VMO is left");
    assert!(!vmos2.is_empty(), "the log keeps the family");
    // (the sync of the entries, as the thread's: each taken, its walk ended)
    while vmos2.copy_sync_begin(0).is_some() {
        assert!(!vmos2.is_empty(), "a walk under way keeps it too");
        while vmos2.copy_sync_end(&mut mm) {}
    }
    assert!(vmos2.is_empty(), "with the log synced the family may go");
}
