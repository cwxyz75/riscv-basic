//! CNT1 (no kernel counter wraps): each counter is a u64 that refuses or retires at its end, never wraps. The ends are reached by
//! starting the counter near them (the `ff=` boot arguments do the same in the kernel).
mod common;
use kcore::object::Object;
use kcore::sched::MAX_TID;
use kcore::sched2::{Error, FixedPrio, SchedAttr};
use kcore::sched_smp::Sched2;

struct Plain;
impl Object for Plain {
    type Q = ();
    fn held(&self, _out: &mut dyn FnMut(kcore::object::ObjId)) {}
}

#[test]
fn thread_ids_pass_the_32_bit_boundary_and_stop_at_the_end() {
    let s = Sched2::new(1, FixedPrio::new);
    s.fast_forward_tid(u64::from(u32::MAX) - 1);
    let attr = SchedAttr {
        prio: 20,
        rr: false,
    };
    let a = s.adopt_current_on(0, attr, None).unwrap();
    let b = s.spawn_on(0, attr, None).unwrap();
    let c = s.spawn_on(0, attr, None).unwrap();
    assert_eq!(a, u64::from(u32::MAX) - 1);
    assert_eq!(b, u64::from(u32::MAX));
    assert_eq!(c, u64::from(u32::MAX) + 1, "no wrap at 2^32");
    s.fast_forward_tid(MAX_TID - 1);
    let before_last = s.spawn_on(0, attr, None).unwrap();
    assert_eq!(before_last, MAX_TID - 1);
    let last = s.spawn_on(0, attr, None).unwrap();
    assert_eq!(
        last, MAX_TID,
        "the last id handed out is 2^62 - 1 (OD289: every id fits the PI lock word)"
    );
    assert_eq!(s.spawn_on(0, attr, None), Err(Error::Exhausted));
    assert_eq!(
        s.spawn_on(0, attr, None),
        Err(Error::Exhausted),
        "and it stays refused"
    );
}

#[test]
fn koids_cross_2_32_and_are_never_reused() {
    let mut own: kcore::object::Owned<Plain> = kcore::object::Owned::new();
    let mut r = own.cx();
    r.fast_forward_koid(u64::from(u32::MAX) - 1);
    let ids: Vec<_> = (0..4).map(|_| r.create(Plain)).collect();
    let koids: Vec<u64> = ids.iter().map(|&i| r.koid(i).unwrap()).collect();
    assert_eq!(
        koids,
        vec![
            u64::from(u32::MAX) - 1,
            u64::from(u32::MAX),
            u64::from(u32::MAX) + 1,
            u64::from(u32::MAX) + 2
        ]
    );
    r.release(ids[0]);
    let again = r.create(Plain);
    assert_eq!(
        r.koid(again),
        Some(u64::from(u32::MAX) + 3),
        "a reused slot gets a new koid"
    );
}

#[test]
fn a_slot_whose_generation_is_exhausted_is_retired_not_wrapped() {
    let mut own: kcore::object::Owned<Plain> = kcore::object::Owned::new();
    let mut r = own.cx();
    r.set_first_generation(kcore::object::GEN_LAST - 1);
    let a = r.create(Plain);
    r.release(a);
    let b = r.create(Plain); // the slot at generation MAX
    assert!(!r.is_alive(a), "the old id is dead");
    r.release(b); // exhausts the slot: retired
    let c = r.create(Plain);
    assert!(
        !r.is_alive(b) && !r.is_alive(a),
        "no old id comes back to life"
    );
    assert!(r.is_alive(c));
    r.release(c);
    let d = r.create(Plain);
    assert!(!r.is_alive(b) && !r.is_alive(a));
    assert!(r.is_alive(d));
}

/// VID2 (CNT1, OD415): a store of every VMO wraps its 32-bit generation: the slot at the last generation is reused at generation 0, and a stale id of the
/// slot's earlier VMO that is equal to the new one (after a full round) is told from it by the uid alone.
#[test]
fn a_vmo_slot_at_the_end_of_its_32_bit_generations_wraps_and_is_reused() {
    use kcore::aspace::Vmos;
    use kcore::frame::FrameDb;
    use kcore::job::Jobs;
    use kcore::Mm;
    let mut mm = Mm {
        db: FrameDb::new(100, 10),
        mem: common::FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut v = Vmos::new();
    v.set_first_generation(u32::MAX - 1);
    // one slot cycles: MAX - 1, MAX, 0, 1
    let mut seen = Vec::new();
    for _ in 0..4 {
        v.reserve_one().unwrap();
        let r = v.create(&mut jobs, 1);
        assert_eq!(
            r.id & 0xffff_ffff,
            1,
            "the same slot is reused, never retired"
        );
        assert!(v.pages(r.id).is_some());
        for old in &seen {
            assert!(v.pages(*old).is_none(), "a stale id {old:#x} is alive");
        }
        seen.push(r.id);
        v.release(&mut mm, &mut jobs, r.id).unwrap();
    }
    let gens: Vec<u64> = seen.iter().map(|id| id >> 32).collect();
    assert_eq!(
        gens,
        vec![u64::from(u32::MAX) - 1, u64::from(u32::MAX), 0, 1]
    );
}

/// T261 A2 (CNT1): the koid counter refuses at its end. Every creating call is admitted first (`Registry::admit`, through `create_room` and
/// `promise`); with fewer koids left than objects asked for the call is NO_MEMORY and makes nothing; the last value, `u64::MAX`, is never
/// issued, and no koid is issued twice.
#[test]
fn koid_admission_refuses_at_the_end_and_no_koid_repeats() {
    use abi::status::Status;
    use kcore::handle::HandleTable;
    use kcore::ipc::{channel_create_in, event_create_in, Quota};
    use kcore::job::Jobs;
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(64);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    reg.fast_forward_koid(u64::MAX - 3); // (koids MAX - 3, MAX - 2 and MAX - 1 are left)
    assert_eq!(reg.admit(3), Ok(()));
    assert_eq!(
        reg.admit(4),
        Err(Status::NoMemory),
        "u64::MAX is not issued"
    );
    let mut seen = std::collections::BTreeSet::new();
    let a = event_create_in(&mut reg, &mut t, &mut q).unwrap();
    // a channel is two objects: two koids left, so it fits exactly
    let (b, c) = channel_create_in(&mut reg, &mut t, &mut q).unwrap();
    for h in [a, b, c] {
        let id = t.get(h).unwrap().obj;
        assert!(seen.insert(reg.koid(id).unwrap()), "a koid issued twice");
    }
    assert_eq!(
        seen.iter().copied().collect::<Vec<_>>(),
        vec![u64::MAX - 3, u64::MAX - 2, u64::MAX - 1]
    );
    let live = reg.live();
    assert_eq!(
        event_create_in(&mut reg, &mut t, &mut q),
        Err(Status::NoMemory),
        "no koid is left"
    );
    assert_eq!(reg.promise(), Err(Status::NoMemory), "nor for a promise");
    assert_eq!(reg.live(), live, "a refusal makes nothing");
    // freeing objects gives no koid back: the end stays the end
    t.close(&mut reg, a).unwrap();
    assert_eq!(
        event_create_in(&mut reg, &mut t, &mut q),
        Err(Status::NoMemory)
    );
    // with two left, a channel fits but a channel and a promise do not
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.fast_forward_koid(u64::MAX - 2);
    let p = reg.promise().unwrap();
    assert_eq!(
        channel_create_in(&mut reg, &mut t, &mut q).err(),
        Some(Status::NoMemory),
        "the promised object holds one of the two koids"
    );
    reg.unpromise(p);
    // (the promise took its koid when it was made, and no koid is ever used again: what is left is one, an event's)
    assert_eq!(
        channel_create_in(&mut reg, &mut t, &mut q).err(),
        Some(Status::NoMemory)
    );
    assert!(event_create_in(&mut reg, &mut t, &mut q).is_ok());
}

/// T261 A4 (CNT1): the legacy scheduler's thread ids refuse at their end, like `Sched2`'s.
#[test]
fn the_legacy_schedulers_thread_ids_refuse_at_the_end() {
    use kcore::sched::{FixedPriority, Sched, SchedError};
    let mut s = Sched::new(FixedPriority::new());
    s.fast_forward_tid(kcore::sched::MAX_TID - 1);
    assert_eq!(s.spawn(5), Ok(kcore::sched::MAX_TID - 1));
    assert_eq!(s.spawn(5), Ok(kcore::sched::MAX_TID));
    assert_eq!(s.spawn(5), Err(SchedError::Exhausted), "2^62 is not issued");
    assert_eq!(
        s.spawn(5),
        Err(SchedError::Exhausted),
        "and it stays refused"
    );
}

/// A family anchored by one VMO (so it stays), in `fams`' accessor: the ref of the anchor.
fn anchored<M: kcore::pagetable::PhysMem>(
    acc: &mut dyn kcore::vmofam::MemAccess<M>,
) -> kcore::aspace::VmoRef {
    let uid = acc.uids(1).unwrap();
    let f = acc.fresh().unwrap();
    f.vmos.reserve_one().unwrap();
    let r = f
        .vmos
        .create_in(f.jobs, 1, kcore::job::JobId::ROOT, uid)
        .unwrap();
    acc.end();
    r
}

/// VID2 (CNT1, OD415, OD219): a family's VMO slot has 8 bits of generation and **wraps**: one VMO made and released 600 times, every creation succeeding,
/// the slot always the same, the ids repeating with a period of 256. A ref kept from the first creation, whose id equals a later VMO's after the round,
/// resolves as gone through `Families::fam` while the later VMO (same id, other uid) answers. `ff=vmogen` (`set_first_generation`) past the 8 bits starts at the last.
#[test]
fn a_family_vmo_slot_wraps_and_is_reused() {
    use kcore::frame::FrameDb;
    use kcore::job::{JobId, Jobs};
    use kcore::vmofam::{Families, MemAccess};
    use kcore::Mm;
    let mut mm = Mm {
        db: FrameDb::new(100, 10),
        mem: common::FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut fams = Families::new();
    let mut acc = fams.access(&mut mm, &mut jobs);
    let anchor = anchored(&mut acc);
    let mut first = None;
    let mut ids = Vec::new();
    for n in 0..600 {
        let uid = acc.uids(1).unwrap();
        let f = acc.fam(anchor);
        if n == 0 {
            f.vmos.set_first_generation(0xfe); // (slots made from now on: the cycling VMO's)
        }
        f.vmos
            .reserve_one()
            .expect("a creation is never refused for want of a place");
        let r = f
            .vmos
            .create_in(f.jobs, 1, JobId::ROOT, uid)
            .expect("creation succeeds");
        ids.push(r.id);
        match first {
            None => first = Some(r),
            Some(a) if n == 256 => {
                assert_eq!(r.id, a.id, "after a round of 256 the id comes back");
                assert_ne!(r.uid, a.uid, "with another uid");
                assert_eq!(
                    f.vmos.uid(a.id),
                    Some(r.uid),
                    "the place holds the later VMO"
                );
                acc.end();
                assert_eq!(
                    acc.fam(a).vmos.uid(a.id),
                    None,
                    "the earlier VMO's ref finds it gone: the uid is what tells them apart"
                );
                assert_eq!(
                    acc.fam(r).vmos.uid(r.id),
                    Some(r.uid),
                    "the later one answers"
                );
            }
            Some(_) => {}
        }
        let f = acc.fam(r);
        f.vmos.release(f.mm, f.jobs, r.id).unwrap();
        acc.end();
    }
    let slots: std::collections::BTreeSet<u64> = ids.iter().map(|id| id & 0xff_ffff).collect();
    assert_eq!(slots.len(), 1, "one slot was used, never retired");
    let distinct: std::collections::BTreeSet<u64> = ids.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        256,
        "the ids repeat with the period of the generations"
    );
    assert_eq!(ids[0] >> 24 & 0xff, 0xfe);
    assert_eq!(ids[1] >> 24 & 0xff, 0xff);
    assert_eq!(ids[2] >> 24 & 0xff, 0, "the generation wrapped to 0");
    // (a start past the 8 bits is the last generation)
    let mut v = kcore::aspace::Vmos::new_family(7, 0, None);
    v.set_first_generation(0xffff_fff0);
    let mut j2 = Jobs::new();
    v.reserve_one().unwrap();
    assert_eq!(v.create(&mut j2, 1).id >> 24 & 0xff, 0xff);
}

/// VID2 (OD415 (5)): a family's id has 24 bits of index (it was 16): one family's store holds 70,000 VMOs (the old bound was 65,535, refused with NO_MEMORY),
/// each reachable by its ref, and the id decodes the same at the old boundary and beyond it.
#[test]
fn a_family_holds_more_than_65535_vmos() {
    use kcore::frame::FrameDb;
    use kcore::job::Jobs;
    use kcore::Mm;
    assert_eq!(kcore::aspace::FAMILY_MAX_VMOS, 0xff_ffff);
    let mut mm = Mm {
        db: FrameDb::new(100, 10),
        mem: common::FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut v = kcore::aspace::Vmos::new_family(9, 0, None);
    let mut refs = Vec::new();
    for n in 0..70_000usize {
        v.reserve_one()
            .unwrap_or_else(|e| panic!("VMO {n} refused: {e:?}"));
        refs.push(v.create(&mut jobs, 1));
    }
    for (n, r) in refs.iter().enumerate() {
        assert_eq!(r.id & 0xff_ffff, n as u64 + 1, "index {n}");
        assert_eq!(r.id >> 32, 9, "the tag");
        assert_eq!(v.uid(r.id), Some(r.uid), "VMO {n} is reachable by its ref");
    }
    // a place at the far end goes and is made again: the generation is above the 24 bits of index and does not touch it
    let last = refs[69_999];
    v.release(&mut mm, &mut jobs, last.id).unwrap();
    assert_eq!(v.uid(last.id), None);
    v.reserve_one().unwrap();
    let again = v.create(&mut jobs, 1);
    assert_eq!(again.id & 0xff_ffff, 70_000, "the same place");
    assert_eq!(again.id >> 24 & 0xff, 1, "one generation on");
    assert_ne!(again.id, last.id);
    assert_eq!(v.uid(again.id), Some(again.uid));
    assert_eq!(v.uid(last.id), None);
    assert_eq!(
        v.uid(refs[65_535].id),
        Some(refs[65_535].uid),
        "the old bound's neighbours"
    );
    assert_eq!(v.uid(refs[65_534].id), Some(refs[65_534].uid));
}

/// VID2 (CNT1, OD415): a family tag's slot **wraps** its generation (`ff=vmotag`) and is always reused: a table of one slot is used 3 x the generations in
/// turn, every `alloc` succeeds, the tags repeat with the period of the generations and the slot never changes. At both ends of the split a boot can choose
/// (KLIM3): 20 bits of slot and 12 of generation, 26 and 6.
#[test]
fn a_family_tag_slot_wraps_and_is_reused() {
    use kcore::vmofam::{tag_gen_max, FamSlots};
    for bits in [kcore::vmofam::MIN_INDEX_BITS, kcore::vmofam::MAX_INDEX_BITS] {
        let period = tag_gen_max(bits) as usize + 1;
        for first in [0, u32::MAX] {
            let mut f = FamSlots::new(bits);
            f.set_first_generation(first); // (u32::MAX: clamped to the last generation)
            let mut tags = Vec::new();
            for _ in 0..3 * period {
                f.reserve().expect("a place is always found");
                let t = f.alloc();
                assert_eq!(
                    f.index_of(t),
                    Some(0),
                    "bits {bits}: the one slot is reused"
                );
                tags.push(t);
                f.free(t);
                assert!(
                    f.index_of(t).is_none(),
                    "a freed tag is dead until it comes round"
                );
            }
            assert_eq!(f.slots(), 1, "bits {bits}: no second slot");
            for (n, t) in tags.iter().enumerate() {
                assert_eq!(
                    *t,
                    tags[n % period],
                    "bits {bits}: the period is the generations"
                );
            }
            let distinct: std::collections::BTreeSet<_> = tags.iter().collect();
            assert_eq!(distinct.len(), period);
            if first != 0 {
                assert_eq!(tags[0] >> bits, tag_gen_max(bits));
                assert_eq!(tags[1] >> bits, 0, "the wrap");
            }
        }
    }
}

/// OD289: the thread-id counter's headroom stops at 2^62 - 1 too (a caller that cannot undo a spawn asks `tid_headroom` first), and the id
/// every spawn gets fits the PI lock word's owner bits.
#[test]
fn the_thread_id_headroom_stops_at_the_pi_words_owner_bits() {
    let s = Sched2::new(1, FixedPrio::new);
    s.fast_forward_tid(MAX_TID - 100);
    assert!(s.tid_headroom(100));
    assert!(!s.tid_headroom(101), "the margin may not pass 2^62 - 1");
    const { assert!(MAX_TID <= kcore::pifutex::OWNER_MASK) };
    s.fast_forward_tid(1);
    assert!(s.tid_headroom(4096));
}

/// VID2 (replaces VID1 follow-up's "a family tag is never given twice"): a family's slot is reused after its generations wrap, so the tag of a family that
/// has gone opens a *later* family of the same slot. `MemAccess::family_of` (no uid check) finds it, which is why no path may act on one VMO of what it finds;
/// `fam` with the old ref compares the uid and opens the void. Here a family's tag is brought round (a table of 26/6 bits: 64 generations).
#[test]
fn the_tag_of_a_family_that_went_opens_a_later_family_after_the_wrap() {
    use kcore::aspace::VmoRef;
    use kcore::frame::FrameDb;
    use kcore::job::{JobId, Jobs};
    use kcore::vmofam::{Families, MemAccess};
    use kcore::Mm;
    let mut mm = Mm {
        db: FrameDb::new(100, 10),
        mem: common::FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut fams = Families::with_index_bits(kcore::vmofam::MAX_INDEX_BITS);
    let mut acc = fams.access(&mut mm, &mut jobs);
    let make = |acc: &mut dyn MemAccess<common::FakeMem>| -> VmoRef {
        let uid = acc.uids(1).unwrap();
        let f = acc.fresh().unwrap();
        f.vmos.reserve_one().unwrap();
        let r = f.vmos.create_in(f.jobs, 1, JobId::ROOT, uid).unwrap();
        acc.end();
        r
    };
    let end = |acc: &mut dyn MemAccess<common::FakeMem>, r: VmoRef| {
        let f = acc.fam(r);
        f.vmos.release(f.mm, f.jobs, r.id).unwrap();
        acc.end();
    };
    let a = make(&mut acc);
    end(&mut acc, a);
    // (the family is empty and goes when the next section starts; its slot is free and has the next generation)
    let b = make(&mut acc);
    assert_ne!(
        a.id >> 32,
        b.id >> 32,
        "the next family has the next generation's tag"
    );
    let old = VmoRef { id: a.id, uid: 0 };
    assert_eq!(
        acc.family_of(old).vmos.uid(b.id),
        None,
        "before the wrap the old tag opens the void"
    );
    acc.end();
    // the tag comes round: 63 more families in the one slot, the 64th has `a`'s tag
    let mut cur = b;
    let mut later = None;
    for _ in 0..70 {
        end(&mut acc, cur);
        cur = make(&mut acc);
        if cur.id >> 32 == a.id >> 32 {
            later = Some(cur);
            break;
        }
    }
    let g = later.expect("the tag came round");
    assert_eq!(a.id >> 32, g.id >> 32);
    assert_ne!(a.uid, g.uid);
    // `family_of` by the old tag opens the later family
    assert_eq!(acc.family_of(old).vmos.uid(g.id), Some(g.uid));
    acc.end();
    // `fam` of the old ref compares the uid and opens the void (even though `a.id` may be the same id as `g.id`: `a`'s place may be g's)
    assert_eq!(
        acc.fam(a).vmos.uid(g.id),
        None,
        "the old ref finds nothing in the later family"
    );
    assert_eq!(acc.fam(a).vmos.uid(a.id), None);
    acc.end();
    assert_eq!(
        acc.fam(g).vmos.uid(g.id),
        Some(g.uid),
        "the later family is as it was"
    );
}

/// VID2 review: a family's table at the bound of its ids with one free slot has no room for a SNAPSHOT child's two VMOs (`reserve_n(2)`): `place` takes the
/// free slot and then grows the table past the bound (an index that does not fit the 24 bits and breaks the generation field). The bound is brought down with
/// the model hook `set_slot_bound`.
#[test]
fn a_family_at_the_bound_of_its_ids_with_one_free_slot_refuses_two_vmos() {
    use abi::status::Status;
    use kcore::frame::FrameDb;
    use kcore::job::Jobs;
    use kcore::Mm;
    let mut mm = Mm {
        db: FrameDb::new(100, 10),
        mem: common::FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut v = kcore::aspace::Vmos::new_family(9, 0, None);
    v.set_slot_bound(4);
    let mut refs = Vec::new();
    for _ in 0..4 {
        v.reserve_one().unwrap();
        refs.push(v.create(&mut jobs, 1));
    }
    assert_eq!(
        v.reserve_one(),
        Err(Status::NoMemory),
        "no free slot, at the bound"
    );
    assert_eq!(v.reserve_n(2), Err(Status::NoMemory));
    v.release(&mut mm, &mut jobs, refs[1].id).unwrap();
    assert!(v.reserve_n(1).is_ok(), "one VMO fits in the free slot");
    assert_eq!(
        v.reserve_n(2),
        Err(Status::NoMemory),
        "two VMOs need a slot past the bound: refused, nothing changed"
    );
    // below the bound by one, a free slot makes room for two
    v.release(&mut mm, &mut jobs, refs[3].id).unwrap();
    v.release(&mut mm, &mut jobs, refs[2].id).unwrap();
    assert!(v.reserve_n(2).is_ok());
    let (a, b) = (v.create(&mut jobs, 1), v.create(&mut jobs, 1));
    for r in [a, b] {
        assert!(r.id & 0xff_ffff <= 4, "the index stays within the bound");
        assert_eq!(v.uid(r.id), Some(r.uid));
    }
}
