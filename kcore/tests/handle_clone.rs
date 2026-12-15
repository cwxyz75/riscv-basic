//! OD235 (5), T315: cloning a handle table (`process_clone_handles`): every handle with DUPLICATE lands in the same slot with the same generation and
//! rights, the others leave their slot empty and their value spent, and a refusal changes nothing (no reference, no charge, no slot).
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::event_create;

/// A table with an event in each of slots 0 to 4, after some churn so that generations differ: slot 1 is closed and remade (generation 1), slot 2 is
/// narrowed to a handle without DUPLICATE, slot 3 is closed for good (a free slot at generation 1).
fn source(reg: &mut kcore::ipc::Kobjs<'_>) -> (HandleTable, Vec<Handle>) {
    let mut t = HandleTable::new(64);
    let mut hs: Vec<Handle> = (0..5).map(|_| event_create(reg, &mut t).unwrap()).collect();
    t.close(reg, hs[1]).unwrap();
    hs[1] = event_create(reg, &mut t).unwrap(); // slot 1 again, generation 1
    let nodup = Rights(Rights::EVENT.0 & !Rights::DUPLICATE.0);
    hs[2] = t.replace(reg, hs[2], nodup).unwrap();
    t.close(reg, hs[3]).unwrap();
    (t, hs)
}

fn pay_all(_: u64) -> Result<(), Status> {
    Ok(())
}

/// A whole clone of `src` into `dst`, the way `process_clone_handles` takes the steps: begin, the room (paid for once, by `pay`), then the slices.
fn clone_into(
    reg: &mut kcore::ipc::Kobjs<'_>,
    src: &HandleTable,
    dst: &mut HandleTable,
    mut pay: impl FnMut(u64) -> Result<(), Status>,
) -> Result<usize, Status> {
    dst.clone_begin(src.slot_count(), src.handle_limit())?;
    if dst.is_cloning() {
        while !dst.clone_reserve(&mut pay)? {}
        while !dst.clone_slice(src, reg, None)? {}
    }
    Ok(dst.len())
}

#[test]
fn a_clone_has_the_same_values_and_rights_and_only_the_handles_with_duplicate() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let (src, hs) = source(&mut reg);
    let mut dst = HandleTable::new(64);
    let before = reg.refs(src.get(hs[0]).unwrap().obj).unwrap();
    let mut asked = vec![];
    let n = clone_into(&mut reg, &src, &mut dst, |b| {
        asked.push(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(n, 3, "slots 0, 1 and 4 have DUPLICATE");
    assert_eq!(dst.len(), 3);
    assert!(!dst.is_cloning());
    assert_eq!(asked.len(), 1, "one charge, once");
    assert!(asked[0] > 0 && dst.charged() == asked[0]);
    for h in [hs[0], hs[1], hs[4]] {
        assert_eq!(dst.get(h).unwrap(), src.get(h).unwrap(), "{h:?}");
    }
    assert_eq!(
        reg.refs(src.get(hs[0]).unwrap().obj).unwrap(),
        before + 1,
        "a copy owns a reference of its own"
    );
    // the handle without DUPLICATE, and the closed one, are not valid in the clone
    assert_eq!(dst.get(hs[2]), Err(Status::BadHandle));
    assert_eq!(dst.get(hs[3]), Err(Status::BadHandle));
    // and their values never become valid there by a later insert: slot 2 went on to the next generation, slot 3 stays where it was
    let mut made = vec![];
    for _ in 0..4 {
        made.push(event_create(&mut reg, &mut dst).unwrap());
    }
    assert!(
        !made.contains(&hs[2]),
        "a value that was not copied stays spent"
    );
    assert!(!made.contains(&hs[3]), "a closed value stays closed");
    // closing the clone's handles gives its references back
    dst.drain(&mut reg);
    assert_eq!(
        reg.refs(src.get(hs[0]).unwrap().obj).unwrap(),
        before,
        "the references went back"
    );
}

#[test]
fn a_table_that_holds_or_has_held_a_handle_or_is_being_cloned_into_is_refused_and_changes_nothing()
{
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let (src, hs) = source(&mut reg);
    let live = reg.live();
    // a table that holds a handle
    let mut dst = HandleTable::new(64);
    let mine = event_create(&mut reg, &mut dst).unwrap();
    let live = live + 1;
    assert_eq!(
        clone_into(&mut reg, &src, &mut dst, |_| panic!("charged")),
        Err(Status::BadState)
    );
    assert_eq!(dst.len(), 1);
    assert!(dst.get(mine).is_ok());
    assert_eq!(reg.live(), live);
    // a table that held one and closed it: its slot has a history, which a clone would have to merge, and is refused (H2: no value is ever reused)
    dst.close(&mut reg, mine).unwrap();
    let live = live - 1;
    assert_eq!(
        clone_into(&mut reg, &src, &mut dst, |_| panic!("charged")),
        Err(Status::BadState)
    );
    assert_eq!((dst.len(), dst.slot_count()), (0, 1));
    assert_eq!(dst.get(hs[0]), Err(Status::BadHandle));
    assert_eq!(reg.live(), live);
    // a table whose clone is under way: a second clone, and an insert, are refused, and the first goes on
    let mut mid = HandleTable::new(64);
    mid.clone_begin(src.slot_count(), 64).unwrap();
    assert!(mid.is_cloning());
    assert_eq!(mid.clone_begin(src.slot_count(), 64), Err(Status::BadState));
    let obj = src.get(hs[0]).unwrap().obj;
    assert_eq!(
        mid.insert(&mut reg, obj, Rights::EVENT),
        Err(Status::BadState),
        "an insert into a table being cloned into"
    );
    assert_eq!(
        mid.clone_slice(&src, &mut reg, None),
        Err(Status::BadState),
        "no copy before the room is made"
    );
    while !mid.clone_reserve(|_| Ok(())).unwrap() {}
    assert!(!mid.clone_slice(&src, &mut reg, None).unwrap() || src.slot_count() <= 256);
    assert!(mid.is_cloning() == (src.slot_count() > 256));
    while mid.is_cloning() {
        mid.clone_slice(&src, &mut reg, None).unwrap();
    }
    assert_eq!(mid.len(), 3);
    // the clone is over: an ordinary table
    event_create(&mut reg, &mut mid).unwrap();
    mid.drain(&mut reg);
}

/// A target whose slots start at a generation above some of the source's handles (a test-only state: the kernel's tables start at 0) does not take
/// those handles, and their values are spent there.
#[test]
fn a_handle_below_the_targets_first_generation_is_not_copied() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let (src, hs) = source(&mut reg);
    let live = reg.live();
    let refs: Vec<_> = reg
        .live_ids()
        .iter()
        .map(|&o| reg.refs(o).unwrap())
        .collect();
    // the source's slot 1 is at generation 1, the others at 0: a target that starts at 1 takes only slot 1's handle
    let mut dst = HandleTable::starting_at_generation(64, 1);
    assert_eq!(clone_into(&mut reg, &src, &mut dst, pay_all), Ok(1));
    assert_eq!(dst.get(hs[1]).unwrap(), src.get(hs[1]).unwrap());
    assert_eq!(dst.get(hs[0]), Err(Status::BadHandle));
    assert_eq!(dst.get(hs[4]), Err(Status::BadHandle));
    // (the spent values are not reachable by a later insert either)
    let mut made = vec![];
    for _ in 0..6 {
        made.push(event_create(&mut reg, &mut dst).unwrap());
    }
    assert!(!made.contains(&hs[0]) && !made.contains(&hs[4]));
    dst.drain(&mut reg);
    let after: Vec<_> = reg
        .live_ids()
        .iter()
        .map(|&o| reg.refs(o).unwrap())
        .collect();
    assert_eq!((reg.live(), refs.len()), (live + 6 - 6, after.len()));
}

#[test]
fn a_refused_charge_and_a_small_table_leave_the_target_as_it_was() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let (src, _) = source(&mut reg);
    let live = reg.live();
    let refs: Vec<_> = reg
        .live_ids()
        .iter()
        .map(|&o| reg.refs(o).unwrap())
        .collect();
    // the job refuses (QUOTA, or NO_MEMORY from the machine): nothing is taken, the table is empty, and a second try is the same as the first
    for st in [Status::Quota, Status::NoMemory] {
        let mut dst = HandleTable::new(64);
        assert_eq!(clone_into(&mut reg, &src, &mut dst, |_| Err(st)), Err(st));
        assert_eq!((dst.len(), dst.charged(), dst.slot_count()), (0, 0, 0));
        assert!(!dst.is_cloning());
        assert_eq!(clone_into(&mut reg, &src, &mut dst, pay_all), Ok(3));
        dst.drain(&mut reg);
    }
    // a table that may hold fewer handles than the source may: refused at the beginning, before any room is made
    let mut small = HandleTable::new(2);
    assert_eq!(
        clone_into(&mut reg, &src, &mut small, |_| panic!("charged")),
        Err(Status::Quota)
    );
    assert!(small.is_empty() && !small.is_cloning());
    let after: Vec<_> = reg
        .live_ids()
        .iter()
        .map(|&o| reg.refs(o).unwrap())
        .collect();
    assert_eq!((reg.live(), refs), (live, after), "no reference was taken");
    // a source with no slot copies nothing and charges nothing: the table stays empty
    let none = HandleTable::new(8);
    let mut dst = HandleTable::new(8);
    assert_eq!(
        clone_into(&mut reg, &none, &mut dst, |_| panic!("charged")),
        Ok(0)
    );
    assert!(dst.is_empty() && dst.slot_count() == 0 && !dst.is_cloning());
    // a source whose only handle has no DUPLICATE copies no handle, and its slot is spent in the clone
    let mut nodup = HandleTable::new(8);
    let e = event_create(&mut reg, &mut nodup).unwrap();
    nodup
        .replace(&mut reg, e, Rights(Rights::EVENT.0 & !Rights::DUPLICATE.0))
        .unwrap();
    let mut dst = HandleTable::new(8);
    assert_eq!(clone_into(&mut reg, &nodup, &mut dst, pay_all), Ok(0));
    assert_eq!((dst.len(), dst.slot_count()), (0, 1));
    let again = event_create(&mut reg, &mut dst).unwrap();
    assert_ne!(again, nodup.handle_values().next().unwrap(), "spent");
    dst.drain(&mut reg);
    nodup.drain(&mut reg);
}

#[test]
fn what_a_clone_holds_is_charged_and_credited_like_any_growth() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let (src, _) = source(&mut reg);
    let mut dst = HandleTable::new(64);
    let mut paid = 0u64;
    clone_into(&mut reg, &src, &mut dst, |n| {
        paid += n;
        Ok(())
    })
    .unwrap();
    assert!(
        paid >= dst.slot_bytes(),
        "the vectors it holds are paid for"
    );
    // the table may then grow as any other, settling what is pending
    event_create(&mut reg, &mut dst).unwrap();
    dst.settle_growth(|n| {
        paid += n;
        true
    });
    assert!(dst.charged() >= dst.slot_bytes());
    assert_eq!(
        dst.charged(),
        paid,
        "what the job paid is what the table says"
    );
}
