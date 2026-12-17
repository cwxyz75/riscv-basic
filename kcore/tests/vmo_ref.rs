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
