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

#[test]
fn a_vmo_slot_whose_generation_is_exhausted_is_retired_not_wrapped() {
    use kcore::aspace::Vmos;
    use kcore::frame::FrameDb;
    use kcore::job::Jobs;
    use kcore::Mm;
    {
        let mut mm = Mm {
            db: FrameDb::new(100, 10),
            mem: common::FakeMem::default(),
        };
        let mut jobs = Jobs::new();
        let mut v = Vmos::new();
        v.set_first_generation(u32::MAX - 2);
        // one slot cycles through its last generations: MAX - 2, MAX - 1, MAX
        let mut dead = Vec::new();
        let mut last = 0;
        for _ in 0..3 {
            v.reserve_one().unwrap();
            let id = v.create(&mut jobs, 1).id;
            assert!(v.pages(id).is_some());
            assert_eq!(id & 0xffff_ffff, 1, "the same slot is reused");
            last = id;
            v.release(&mut mm, &mut jobs, id).unwrap();
            dead.push(id);
        }
        assert_eq!(last >> 32, u64::from(u32::MAX), "the last one is at MAX");
        // the slot at generation MAX is retired: the next VMO gets a new slot, and no old id is alive
        v.reserve_one().unwrap();
        let fresh = v.create(&mut jobs, 1).id;
        assert_ne!(fresh & 0xffff_ffff, 1, "an exhausted slot is not reused");
        for id in dead {
            assert!(v.pages(id).is_none(), "id {id:#x} came back to life");
        }
        assert!(v.pages(fresh).is_some());
    }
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

/// T261 A1 (CNT1, OD219): a family's VMO slots have 16 bits of generation; `ff=vmogen` (`set_first_generation`) past them starts at the
/// last, so the first release retires the slot rather than counting on past the field.
#[test]
fn a_family_vmo_slot_starts_at_most_at_its_last_generation_and_retires() {
    use kcore::aspace::Vmos;
    use kcore::frame::FrameDb;
    use kcore::job::Jobs;
    use kcore::Mm;
    let mut mm = Mm {
        db: FrameDb::new(100, 10),
        mem: common::FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut v = Vmos::new_family(5, 0, None);
    v.set_first_generation(0xffff_fff0);
    v.reserve_one().unwrap();
    let a = v.create(&mut jobs, 1).id;
    v.release(&mut mm, &mut jobs, a).unwrap();
    v.reserve_one().unwrap();
    let b = v.create(&mut jobs, 1).id;
    assert_ne!(
        a, b,
        "the slot at its last generation was retired, not reused"
    );
    assert!(v.pages(a).is_none() && v.pages(b).is_some());
    for _ in 0..4 {
        v.reserve_one().unwrap();
        let c = v.create(&mut jobs, 1).id;
        assert!(v.pages(a).is_none() && v.pages(c).is_some());
        v.release(&mut mm, &mut jobs, c).unwrap();
    }
}

/// T261 A1 (CNT1, OD219): a family tag's generation retires its slot at the end (`ff=vmotag`), and no tag of a family that has gone is
/// valid again; the slots made before the first generation was moved keep counting from where they were. At both ends of the split a boot can
/// choose (KLIM3): 20 bits of slot and 12 of generation, 26 and 6.
#[test]
fn a_family_tag_slot_retires_at_the_end_of_its_generations() {
    retirement(kcore::vmofam::MIN_INDEX_BITS);
    retirement(kcore::vmofam::MAX_INDEX_BITS);
}

fn retirement(bits: u32) {
    use kcore::vmofam::{tag_gen_max, FamSlots};
    let mut f = FamSlots::new(bits);
    f.set_first_generation(u32::MAX); // (clamped to the last generation)
    f.reserve().unwrap();
    let a = f.alloc();
    assert!(f.index_of(a).is_some());
    f.free(a); // the slot was at its last generation: retired
    assert_eq!(f.retired(), 1);
    assert!(f.index_of(a).is_none());
    f.reserve().unwrap();
    let b = f.alloc();
    assert_ne!(f.index_of(b), Some(0), "a retired slot is not reused");
    assert!(f.index_of(a).is_none(), "the old tag stays dead");
    assert_ne!(a, b);
    // a first generation a few short of the end: the slot cycles through them, each tag distinct, then retires
    let mut f = FamSlots::new(bits);
    f.set_first_generation(tag_gen_max(bits) - 2);
    let mut tags = std::collections::BTreeSet::new();
    for _ in 0..3 {
        f.reserve().unwrap();
        let t = f.alloc();
        assert_eq!(f.index_of(t), Some(0), "the one slot is reused");
        assert!(tags.insert(t), "a tag came back");
        f.free(t);
    }
    assert_eq!(f.retired(), 1);
    f.reserve().unwrap();
    let t = f.alloc();
    assert_eq!(f.index_of(t), Some(1));
    for old in &tags {
        assert!(f.index_of(*old).is_none());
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

/// VID1 follow-up: `MemAccess::family_of` finds a family by its tag alone, with no uid check, and is safe only because **no family tag is ever given
/// twice** (a slot at its last generation is retired, `FamSlots::free`). So the tag of a family that has gone opens the void, whatever families are made
/// after it, and never a new family: a walk's end or a fence collection keyed by the old tag finds nothing to touch. Here the slot's last generation is
/// the first one, the family goes, and another is made.
#[test]
fn the_tag_of_a_family_that_went_never_opens_a_new_family() {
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
    let mut fams = Families::new();
    fams.first_tag_generation(u32::MAX);
    let mut acc = fams.access(&mut mm, &mut jobs);
    let make = |acc: &mut dyn MemAccess<common::FakeMem>| -> VmoRef {
        let uid = acc.uids(1).unwrap();
        let f = acc.fresh().unwrap();
        f.vmos.reserve_one().unwrap();
        let r = f.vmos.create_in(f.jobs, 1, JobId::ROOT, uid).unwrap();
        acc.end();
        r
    };
    let a = make(&mut acc);
    let f = acc.fam(a);
    f.vmos.release(f.mm, f.jobs, a.id).unwrap();
    acc.end();
    // (the family is empty and goes when the next section starts; its slot was at its last generation: retired)
    let b = make(&mut acc);
    assert_ne!(a.id >> 32, b.id >> 32, "the new family has another tag");
    let old = VmoRef { id: a.id, uid: 0 };
    let f = acc.family_of(old);
    assert_eq!(
        f.vmos.uid(b.id),
        None,
        "the old tag opened the void, not the new family"
    );
    assert_eq!(f.vmos.uid(a.id), None);
    acc.end();
    assert_eq!(
        acc.fam(b).vmos.uid(b.id),
        Some(b.uid),
        "the new family is as it was"
    );
}
