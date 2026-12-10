//! MM5: a handle table's growth is charged to its job, and a job that cannot pay keeps the table from growing.
use abi::status::Status;
use kcore::handle::HandleTable;
use kcore::ipc::event_create;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn growth_is_charged_in_step_and_a_refusal_stops_the_table_growing_until_it_is_paid() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(1000);
    let mut budget: i64 = 400; // bytes the "job" can still pay
    let mut handles = vec![];
    let mut refused_at = None;
    for i in 0..200 {
        match event_create(&mut reg, &mut t) {
            Ok(h) => handles.push(h),
            Err(e) => {
                assert_eq!(e, Status::Quota);
                refused_at.get_or_insert(i);
                break;
            }
        }
        t.settle_growth(|n| {
            if budget >= n as i64 {
                budget -= n as i64;
                true
            } else {
                false
            }
        });
        assert!(t.charged() <= 400, "never more than the job could pay");
    }
    let n = refused_at.expect("the table stopped growing");
    assert!(n > 2, "a few handles fit ({n})");
    // a slot freed and reused is not growth: the table can still turn over
    let h = handles.pop().unwrap();
    t.close(&mut reg, h).unwrap();
    assert!(
        event_create(&mut reg, &mut t).is_ok(),
        "a free slot is usable at the limit"
    );
    // the job gets room: the pending growth is paid and the table grows again
    budget = 10_000;
    t.settle_growth(|n| {
        budget -= n as i64;
        true
    });
    assert!(event_create(&mut reg, &mut t).is_ok());
    t.settle_growth(|_| true);
    assert_eq!(
        t.charged(),
        t.slot_bytes(),
        "everything the table holds is paid for"
    );
}

/// KSC4: a table's growth record is its own. Another table's growth, clamp or drop moves nothing here, so a call that grew nothing in its own table does
/// not take the settle's section whatever the rest of the system does.
#[test]
fn growth_records_belong_to_their_tables() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut a = HandleTable::new(100);
    let mut b = HandleTable::new(100);
    let (ga, gb) = (a.growth().clone(), b.growth().clone());
    assert!(
        !ga.unsettled() && !gb.unsettled(),
        "a new table owes nothing"
    );
    event_create(&mut reg, &mut a).unwrap();
    assert!(ga.unsettled(), "a new slot is growth to settle");
    assert!(!gb.unsettled(), "b did not grow");
    assert!(ga.events() >= 1);
    assert_eq!(gb.events(), 0);
    // a refused settle clamps a, and only a
    a.settle_growth(|_| false);
    assert!(
        ga.is_clamped() && ga.unsettled(),
        "a clamp is looked at again"
    );
    assert!(!gb.is_clamped() && !gb.unsettled());
    // growth in b while a is clamped does not make a's record move
    let ea = ga.events();
    event_create(&mut reg, &mut b).unwrap();
    assert_eq!(ga.events(), ea);
    b.settle_growth(|_| true);
    assert!(!gb.unsettled(), "settled with its job");
    assert!(ga.unsettled(), "a still owes");
    // a grant settles a
    a.settle_growth(|_| true);
    assert!(!ga.is_clamped() && !ga.unsettled());
    // reusing a slot is not growth
    let h = event_create(&mut reg, &mut a).unwrap();
    a.settle_growth(|_| true);
    a.close(&mut reg, h).unwrap();
    let before = ga.events();
    event_create(&mut reg, &mut a).unwrap();
    assert_eq!(ga.events(), before, "a free slot is reused");
    assert!(!ga.unsettled());
    // a dropped clamped table is not counted any more
    for _ in 0..20 {
        event_create(&mut reg, &mut b).unwrap();
    }
    b.settle_growth(|_| false);
    assert!(gb.is_clamped());
    drop(b);
    assert!(
        !gb.is_clamped(),
        "a dropped clamped table leaves its record clear"
    );
    // a table made over a record shares it
    let c = HandleTable::with_growth(10, ga.clone());
    assert!(std::sync::Arc::ptr_eq(c.growth(), &ga));
}

/// KSC4: capacity a reserve grew is growth to settle even when no slot was pushed (the call that reserved failed after it).
#[test]
fn a_reserve_that_grew_the_table_is_growth() {
    let mut t = HandleTable::new(100);
    let g = t.growth().clone();
    assert!(!g.unsettled());
    t.reserve(40).unwrap();
    assert!(g.unsettled(), "capacity grew with no slot pushed");
    t.settle_growth(|_| true);
    assert!(!g.unsettled());
    t.reserve(40).unwrap();
    assert!(!g.unsettled(), "room that is there already is no growth");
}
