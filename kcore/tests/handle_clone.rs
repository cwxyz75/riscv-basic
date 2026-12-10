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

#[test]
fn a_clone_has_the_same_values_and_rights_and_only_the_handles_with_duplicate() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let (src, hs) = source(&mut reg);
    let mut dst = HandleTable::new(64);
    let plan = src.clone_plan(None).unwrap();
    assert_eq!(plan.copied(), 3, "slots 0, 1 and 4 have DUPLICATE");
    let before = reg.refs(src.get(hs[0]).unwrap().obj).unwrap();
    let mut asked = vec![];
    let n = dst
        .install_clone(&mut reg, plan, |b| {
            asked.push(b);
            Ok(())
        })
        .unwrap();
    assert_eq!(n, 3);
    assert_eq!(dst.len(), 3);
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
fn a_clone_is_refused_when_the_target_holds_a_handle_and_changes_nothing() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let (src, _) = source(&mut reg);
    let mut dst = HandleTable::new(64);
    let mine = event_create(&mut reg, &mut dst).unwrap();
    let live = reg.live();
    let plan = src.clone_plan(None).unwrap();
    assert_eq!(
        dst.install_clone(&mut reg, plan, |_| panic!("charged")),
        Err(Status::BadState)
    );
    assert_eq!(dst.len(), 1);
    assert!(dst.get(mine).is_ok());
    assert_eq!(reg.live(), live);
}

#[test]
fn a_target_with_a_history_goes_on_from_its_generations_and_never_revives_a_value() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let (src, hs) = source(&mut reg);
    // a table that had a handle in slot 0, closed it twice over: slot 0 is at generation 2, above the source's 0
    let mut dst = HandleTable::new(64);
    for _ in 0..2 {
        let h = event_create(&mut reg, &mut dst).unwrap();
        dst.close(&mut reg, h).unwrap();
    }
    let live = reg.live();
    assert_eq!(
        dst.install_clone(&mut reg, src.clone_plan(None).unwrap(), |_| Ok(())),
        Err(Status::BadState),
        "the source's slot 0 is at generation 0, a value this table already issued"
    );
    assert_eq!(dst.len(), 0);
    assert_eq!(reg.live(), live);
    assert_eq!(dst.get(hs[0]), Err(Status::BadHandle));
    // a table whose history is below the source's takes the clone
    let mut low = HandleTable::new(64);
    let h = event_create(&mut reg, &mut low).unwrap();
    low.close(&mut reg, h).unwrap(); // slot 0 at generation 1 ... and the source's slot 0 is at 0
    assert_eq!(
        low.install_clone(&mut reg, src.clone_plan(None).unwrap(), |_| Ok(())),
        Err(Status::BadState)
    );
    // ... but a source slot at generation 1 or more is fine over a history of 1
    let mut s2 = HandleTable::new(64);
    let a = event_create(&mut reg, &mut s2).unwrap();
    s2.close(&mut reg, a).unwrap();
    let b = event_create(&mut reg, &mut s2).unwrap(); // slot 0, generation 1
    assert_eq!(
        low.install_clone(&mut reg, s2.clone_plan(None).unwrap(), pay_all),
        Ok(1)
    );
    assert_eq!(low.get(b).unwrap(), s2.get(b).unwrap());
    assert_eq!(
        low.get(h),
        Err(Status::BadHandle),
        "the old value is still stale"
    );
}

#[test]
fn a_refused_charge_a_full_table_and_no_handles_to_copy_leave_the_target_untouched() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let (src, _) = source(&mut reg);
    let live = reg.live();
    let refs: Vec<_> = reg
        .live_ids()
        .iter()
        .map(|&o| reg.refs(o).unwrap())
        .collect();
    // the job refuses (QUOTA, or NO_MEMORY from the machine): nothing is taken
    for st in [Status::Quota, Status::NoMemory] {
        let mut dst = HandleTable::new(64);
        assert_eq!(
            dst.install_clone(&mut reg, src.clone_plan(None).unwrap(), |_| Err(st)),
            Err(st)
        );
        assert_eq!((dst.len(), dst.charged()), (0, 0));
    }
    // a table that may hold fewer handles than are copied
    let mut small = HandleTable::new(2);
    assert_eq!(
        small.install_clone(&mut reg, src.clone_plan(None).unwrap(), |_| panic!(
            "charged"
        )),
        Err(Status::Quota)
    );
    assert!(small.is_empty());
    let after: Vec<_> = reg
        .live_ids()
        .iter()
        .map(|&o| reg.refs(o).unwrap())
        .collect();
    assert_eq!((reg.live(), refs), (live, after), "no reference was taken");
    // a source with nothing to copy copies nothing and charges nothing
    let mut none = HandleTable::new(8);
    let e = event_create(&mut reg, &mut none).unwrap();
    none.replace(&mut reg, e, Rights(Rights::EVENT.0 & !Rights::DUPLICATE.0))
        .unwrap();
    let mut dst = HandleTable::new(8);
    assert_eq!(
        dst.install_clone(&mut reg, none.clone_plan(None).unwrap(), |_| panic!(
            "charged"
        )),
        Ok(0)
    );
    assert!(dst.is_empty());
}

#[test]
fn what_a_clone_holds_is_charged_and_credited_like_any_growth() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let (src, _) = source(&mut reg);
    let mut dst = HandleTable::new(64);
    let mut paid = 0u64;
    dst.install_clone(&mut reg, src.clone_plan(None).unwrap(), |n| {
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
