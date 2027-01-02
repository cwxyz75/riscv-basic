//! The object constructors check the handle table's room before they create anything: with exactly one slot left they succeed, with none they
//! refuse with NO_MEMORY and leave nothing behind (KT10: the mutants "room() < 1 gives room() == 1" in `vmo_object_create_with` and
//! `thread_object_create_in` survived the first mutation run, because no test built a table with exactly one free slot).
use abi::rights::Rights;
use abi::status::Status;
use kcore::handle::HandleTable;
use kcore::ipc::{thread_object_create_in, vmo_object_create_with, Quota};
use kcore::job::Jobs;

#[test]
fn a_vmo_object_takes_the_last_free_slot_and_is_refused_when_there_is_none() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(2);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    assert!(vmo_object_create_with(
        &mut reg,
        &mut t,
        kcore::aspace::VmoRef { id: 1, uid: 1 },
        Rights::READ,
        &mut q
    )
    .is_ok());
    assert_eq!(t.room(), 1);
    assert!(
        vmo_object_create_with(
            &mut reg,
            &mut t,
            kcore::aspace::VmoRef { id: 2, uid: 2 },
            Rights::READ,
            &mut q
        )
        .is_ok(),
        "one free slot is enough"
    );
    assert_eq!(t.room(), 0);
    let live = reg.live();
    assert_eq!(
        vmo_object_create_with(
            &mut reg,
            &mut t,
            kcore::aspace::VmoRef { id: 3, uid: 3 },
            Rights::READ,
            &mut q
        ),
        Err(Status::Quota)
    );
    assert_eq!(reg.live(), live, "a refusal makes nothing");
}

#[test]
fn a_thread_object_takes_the_last_free_slot_and_is_refused_when_there_is_none() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(2);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    assert!(thread_object_create_in(&mut reg, &mut t, 7, &mut q).is_ok());
    assert!(
        thread_object_create_in(&mut reg, &mut t, 7, &mut q).is_ok(),
        "one free slot is enough"
    );
    let live = reg.live();
    assert_eq!(
        thread_object_create_in(&mut reg, &mut t, 7, &mut q).err(),
        Some(Status::Quota)
    );
    assert_eq!(reg.live(), live, "a refusal makes nothing");
}

#[test]
fn the_object_cap_refuses_both_constructors_and_makes_nothing() {
    // (the mutants "|| gives &&" before the cap test in both: with room in the table and the registry at its cap, a creation must be refused)
    use kcore::ipc::KObj;
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    for i in 0..abi::limits::MAX_OBJECTS as u64 {
        reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: i, uid: i }, 0));
    }
    assert_eq!(reg.live(), abi::limits::MAX_OBJECTS);
    let mut t = HandleTable::new(8);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    assert_eq!(
        vmo_object_create_with(
            &mut reg,
            &mut t,
            kcore::aspace::VmoRef { id: 1, uid: 1 },
            Rights::READ,
            &mut q
        ),
        Err(Status::NoMemory)
    );
    assert_eq!(
        thread_object_create_in(&mut reg, &mut t, 1, &mut q).err(),
        Some(Status::NoMemory)
    );
    assert_eq!(reg.live(), abi::limits::MAX_OBJECTS, "nothing was made");
    assert_eq!(t.len(), 0, "and no handle either");
}

#[test]
fn the_object_cap_is_a_setting_and_the_tables_grow_to_meet_it() {
    // PL8: a cap above what the registry reserves at creation is met by growing as objects are made (`reserve_for`), and the cap is what refuses
    use kcore::ipc::KObj;
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let cap = abi::limits::MAX_OBJECTS + 1000;
    reg.set_object_cap(cap);
    let mut t = HandleTable::new(8);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    for i in 0..cap as u64 - 1 {
        reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: i, uid: i }, 0));
    }
    assert!(vmo_object_create_with(
        &mut reg,
        &mut t,
        kcore::aspace::VmoRef { id: 1, uid: 1 },
        Rights::READ,
        &mut q
    )
    .is_ok());
    assert_eq!(reg.live(), cap);
    assert_eq!(
        vmo_object_create_with(
            &mut reg,
            &mut t,
            kcore::aspace::VmoRef { id: 1, uid: 1 },
            Rights::READ,
            &mut q
        ),
        Err(Status::NoMemory),
        "the set cap, not the old constant, refuses"
    );
}

/// T294: a VMO object holds a record (its slot and page index) besides its body, and is charged for both as kernel bytes; destroying it credits both,
/// and a job with room for the body but not the record refuses it and keeps nothing.
#[test]
fn a_vmo_object_is_charged_its_record_and_gives_it_back() {
    use kcore::ipc::OBJECT_BYTES;
    use kcore::job::{Limits, Resource, VMO_RECORD_BYTES};
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(4);
    let mut jobs = Jobs::new();
    let j = jobs
        .create(kcore::job::JobId::ROOT, Limits::UNLIMITED)
        .unwrap();
    let kb = |jobs: &Jobs| jobs.usage(j).unwrap().get(Resource::KernelBytes);
    let h = {
        let mut q = Quota::new(&mut jobs, kcore::job::Payer::unpoliced(j));
        vmo_object_create_with(
            &mut reg,
            &mut t,
            kcore::aspace::VmoRef { id: 1, uid: 1 },
            Rights::READ,
            &mut q,
        )
        .unwrap()
    };
    assert_eq!(kb(&jobs), OBJECT_BYTES + VMO_RECORD_BYTES);
    t.close(&mut reg, h).unwrap();
    assert_eq!(kb(&jobs), 0, "the credit is the same as the charge");
    // (the VMO's body waits for its owner's cleanup, which the kernel's payer does with no lock held)
    assert_eq!(reg.take_cleanups().len(), 1);
    // room for the body and not the record: one page of limit is 512 bytes of kernel memory
    let small = jobs
        .create(
            kcore::job::JobId::ROOT,
            Limits {
                pages: 1,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    const { assert!(OBJECT_BYTES <= 512 && OBJECT_BYTES + VMO_RECORD_BYTES > 512) };
    let mut q = Quota::new(&mut jobs, kcore::job::Payer::unpoliced(small));
    assert_eq!(
        vmo_object_create_with(
            &mut reg,
            &mut t,
            kcore::aspace::VmoRef { id: 2, uid: 2 },
            Rights::READ,
            &mut q
        ),
        Err(Status::Quota)
    );
    assert_eq!(reg.live(), 0);
    let u = jobs.usage(small).unwrap();
    assert_eq!(
        (u.get(Resource::Objects), u.get(Resource::KernelBytes)),
        (0, 0)
    );
}

/// T257: a promised object takes its room from the cap as a live one does (the constructors and further promises are refused while it is
/// promised), is made later in that room, and a promise given back frees the room again.
#[test]
fn a_promised_object_counts_against_the_cap_until_it_is_made_or_given_back() {
    use kcore::ipc::KObj;
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    for i in 0..4u64 {
        reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: i, uid: i }, 0));
    }
    reg.set_object_cap(6);
    let mut t = HandleTable::new(8);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    let p1 = reg.promise().unwrap();
    let p2 = reg.promise().unwrap();
    assert_eq!(reg.promised(), 2);
    assert_eq!(
        reg.promise(),
        Err(Status::NoMemory),
        "four live and two promised: the cap"
    );
    assert_eq!(
        vmo_object_create_with(
            &mut reg,
            &mut t,
            kcore::aspace::VmoRef { id: 1, uid: 1 },
            Rights::READ,
            &mut q
        ),
        Err(Status::NoMemory),
        "a constructor may not take a promised room"
    );
    let o = reg.create_promised(
        p1,
        KObj::Vmo(kcore::aspace::VmoRef { id: 9, uid: 9 }, 0),
        None,
    );
    assert!(reg.is_alive(o));
    assert_eq!((reg.live(), reg.promised()), (5, 1));
    reg.unpromise(p2);
    assert_eq!(reg.promised(), 0);
    assert!(
        vmo_object_create_with(
            &mut reg,
            &mut t,
            kcore::aspace::VmoRef { id: 1, uid: 1 },
            Rights::READ,
            &mut q
        )
        .is_ok(),
        "the room given back is a constructor's again"
    );
}

/// STR7 (a VMO object with flags, kept for the tests; `file_create`/`file_copy` make Files, below): at the object cap it is refused NO_MEMORY and makes nothing (the call undoes the count it took before).
#[test]
fn the_object_cap_refuses_a_file_and_makes_nothing() {
    use kcore::ipc::{file_obj, file_object_create, KObj};
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    for i in 0..abi::limits::MAX_OBJECTS as u64 {
        reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: i, uid: i }, 0));
    }
    let mut t = HandleTable::new(8);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    assert_eq!(
        file_object_create(
            &mut reg,
            &mut t,
            (kcore::aspace::VmoRef { id: 1, uid: 1 }, file_obj::COUNTED),
            Rights::READ,
            &mut q
        ),
        Err(Status::NoMemory)
    );
    assert_eq!(reg.live(), abi::limits::MAX_OBJECTS, "nothing was made");
    assert_eq!(t.len(), 0, "and no handle either");
}

/// STR20: `file_copy`'s object is made by `file_object_make` (no handle yet): at the object cap it is refused NO_MEMORY and makes nothing, and the table has no handle for it either.
#[test]
fn the_object_cap_refuses_a_copy_and_makes_nothing() {
    use kcore::ipc::{file_obj, file_object_make, KObj};
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    for i in 0..abi::limits::MAX_OBJECTS as u64 {
        reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: i, uid: i }, 0));
    }
    let mut t = HandleTable::new(8);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    assert_eq!(
        file_object_make(
            &mut reg,
            &mut t,
            (kcore::aspace::VmoRef { id: 1, uid: 1 }, file_obj::COPY),
            &mut q
        ),
        Err(Status::NoMemory)
    );
    assert_eq!(reg.live(), abi::limits::MAX_OBJECTS, "nothing was made");
    assert_eq!(t.len(), 0, "and no handle either");
}

/// STR15: `vmo_create_maker`'s object is made by `vmo_object_make` (no handle yet): at the object cap it is refused NO_MEMORY and makes nothing, and the table has no handle for it either.
#[test]
fn the_object_cap_refuses_a_maker_and_makes_nothing() {
    use kcore::ipc::{vmo_object_make, KObj};
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    for i in 0..abi::limits::MAX_OBJECTS as u64 {
        reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: i, uid: i }, 0));
    }
    let mut t = HandleTable::new(8);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    assert_eq!(
        vmo_object_make(
            &mut reg,
            &mut t,
            kcore::aspace::VmoRef { id: 1, uid: 1 },
            &mut q
        ),
        Err(Status::NoMemory)
    );
    assert_eq!(reg.live(), abi::limits::MAX_OBJECTS, "nothing was made");
    assert_eq!(t.len(), 0, "and no handle either");
}

/// CLK1: `clock_create` at the object cap is refused NO_MEMORY and makes nothing: no handle, and the cell it took is free for the next.
#[test]
fn the_object_cap_refuses_a_clock_and_makes_nothing() {
    use kcore::ipc::{clock_create_in, KObj};
    let mut own_reg = kcore::ipc::KOwned::new();
    own_reg.reg.timers.set_harts(1).unwrap();
    let mut reg = own_reg.cx();
    for i in 0..abi::limits::MAX_OBJECTS as u64 {
        reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: i, uid: i }, 0));
    }
    let mut t = HandleTable::new(8);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    assert_eq!(
        clock_create_in(&mut reg, &mut t, &mut q),
        Err(Status::NoMemory)
    );
    assert_eq!(reg.live(), abi::limits::MAX_OBJECTS, "nothing was made");
    assert_eq!(t.len(), 0, "and no handle either");
}

/// A `clock_create` its job has no room for takes no cell, so it makes no chunk (a chunk, once made, stays).
#[test]
fn a_clock_the_job_has_no_room_for_makes_no_chunk() {
    use kcore::ipc::clock_create_in;
    use kcore::job::{JobId, Limits, Payer};
    let mut own_reg = kcore::ipc::KOwned::new();
    own_reg.reg.timers.set_harts(1).unwrap();
    let qs = own_reg.reg.timers.queues().unwrap().clone();
    let mut jobs = Jobs::new();
    let none = Limits {
        objects: 0,
        ..Limits::UNLIMITED
    };
    let j = jobs.create(JobId::ROOT, none).unwrap();
    let mut t = HandleTable::new(8);
    let mut reg = own_reg.cx();
    let mut q = Quota::new(&mut jobs, Payer::unpoliced(j));
    assert_eq!(
        clock_create_in(&mut reg, &mut t, &mut q),
        Err(Status::Quota)
    );
    assert_eq!(qs.clock_chunks_made(), 0);
    let mut q = Quota::uncharged(&mut jobs);
    clock_create_in(&mut reg, &mut t, &mut q).unwrap();
    assert_eq!(qs.clock_chunks_made(), 1);
}
