//! The epoch module on the host (OSP2): progress with every hart outside a section, the bound with one hart pinned for ever, nesting, the
//! held-lock checker's view of a pin, and the sizes. The interleavings are `epoch_concurrency.rs` (loom and shuttle).
#![cfg(not(any(loom, shuttle)))]
use klock::epoch::{Config, Domain, Full, Retired};
use klock::{Class, Held, Machine};
use std::cell::{Cell, RefCell};

thread_local! {
    static ME: Cell<usize> = const { Cell::new(0) };
    static HELD: RefCell<Held> = const { RefCell::new(Held::new()) };
    static PREEMPT_OFF: Cell<bool> = const { Cell::new(true) };
}

struct M;
impl Machine for M {
    fn irq_save() -> bool {
        true
    }
    fn irq_restore(_: bool) {}
    fn hart() -> usize {
        ME.with(|m| m.get())
    }
    fn relax() {}
    fn acquired(_: Class, _: u32) {}
    fn released(_: Class, _: u32) {}
    fn preemption_disabled() -> bool {
        PREEMPT_OFF.with(|p| p.get())
    }
    fn pinned() {
        HELD.with(|h| h.borrow_mut().pin());
    }
    fn unpinned() {
        HELD.with(|h| h.borrow_mut().unpin());
    }
}

const CFG: Config = Config {
    bag_cap: 8,
    trigger: 4,
};

fn domain(harts: usize) -> Domain<M, u32> {
    Domain::new(harts, CFG)
}

fn on_hart(h: usize) {
    ME.with(|m| m.set(h));
}

#[test]
fn the_epoch_advances_when_every_hart_is_outside_a_section() {
    on_hart(0);
    let d = domain(4);
    assert_eq!(d.epoch(), 0);
    for want in 1..=10 {
        assert!(d.advance(), "no one is pinned");
        assert_eq!(d.epoch(), want);
    }
}

#[test]
fn an_item_is_given_back_two_epochs_after_its_retire_and_not_before() {
    // another hart is pinned at epoch 0: the epoch moves once and no more, so the item (tag 0) is not two epochs old, whatever a safe point tries
    let d = std::sync::Arc::new(domain(2));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let d2 = d.clone();
    let stuck = std::thread::spawn(move || {
        on_hart(1);
        let _pin = d2.pin();
        ready_tx.send(()).unwrap();
        stop_rx.recv().unwrap();
    });
    ready_rx.recv().unwrap();
    on_hart(0);
    assert_eq!(d.retire(7), Ok(Retired::Queued));
    let mut got = vec![];
    assert_eq!(d.reclaim(|x| got.push(x)), 0, "held back by the pin");
    assert_eq!(d.epoch(), 1);
    stop_tx.send(()).unwrap();
    stuck.join().unwrap();
    assert_eq!(d.reclaim(|x| got.push(x)), 1, "two epochs on");
    assert_eq!(got, [7]);
    assert_eq!(d.epoch(), 2);
    let s = d.bag_stats();
    assert_eq!((s.retired, s.reclaimed, s.pending, s.refused), (1, 1, 0, 0));
}

#[test]
fn the_quick_look_follows_the_bags_on_each_hart() {
    // (the safe point's look, no section: any bag at all, then this hart's own; both follow every retire and reclaim)
    let d = domain(2);
    on_hart(0);
    assert!(!d.pending_anywhere() && !d.pending_here());
    d.retire(1).unwrap();
    on_hart(1);
    assert!(d.pending_anywhere(), "hart 0's bag holds an item");
    assert!(!d.pending_here(), "hart 1's does not");
    d.retire(2).unwrap();
    assert!(d.pending_here());
    for h in [0, 1] {
        on_hart(h);
        let mut got = vec![];
        while d.pending_here() {
            d.reclaim(|x| got.push(x));
        }
        assert_eq!(d.bag_stats().pending, 0, "the look is the bag's length");
    }
    assert!(!d.pending_anywhere());
}

#[test]
fn a_bounded_reclaim_takes_the_oldest_and_leaves_the_rest_for_the_next() {
    on_hart(0);
    let d = domain(1);
    for i in 0..6 {
        d.retire(i).unwrap();
    }
    let mut got = vec![];
    assert_eq!(d.reclaim_at_most(4, |x| got.push(x)), 4);
    assert_eq!(got, [0, 1, 2, 3]);
    assert!(d.pending_anywhere() && d.pending_here(), "two are left");
    assert_eq!(d.reclaim_at_most(4, |x| got.push(x)), 2);
    assert_eq!(got, [0, 1, 2, 3, 4, 5]);
    assert!(!d.pending_anywhere());
}

#[test]
fn items_come_back_in_the_order_they_were_retired() {
    on_hart(0);
    let d = domain(1);
    d.retire(1).unwrap();
    d.advance();
    d.retire(2).unwrap();
    let mut got = vec![];
    assert_eq!(
        d.reclaim(|x| got.push(x)),
        2,
        "a safe point moves the epoch on"
    );
    assert_eq!(got, [1, 2]);
}

#[test]
fn a_pinned_hart_holds_the_epoch_back_by_one_and_its_unpin_lets_it_go() {
    let d = std::sync::Arc::new(domain(2));
    on_hart(0);
    let pin = d.pin();
    assert_eq!(pin.epoch(), 0);
    // the pinned hart has seen epoch 0, which is the current one: the epoch may move to 1 once, then not again
    assert!(d.advance());
    assert!(!d.advance(), "the pinned hart has not seen epoch 1");
    assert_eq!(d.epoch(), 1);
    drop(pin);
    assert!(d.advance());
}

#[test]
fn a_pin_nests_and_the_outer_epoch_stands() {
    on_hart(0);
    let d = domain(2);
    let outer = d.pin();
    d.advance();
    let inner = d.pin();
    assert_eq!(
        inner.epoch(),
        outer.epoch(),
        "inside the outer section's epoch"
    );
    assert_eq!(HELD.with(|h| h.borrow().pins()), 2);
    drop(inner);
    assert!(d.pinned(), "the outer pin stands");
    assert!(!d.advance(), "still pinned at the old epoch");
    drop(outer);
    assert!(!d.pinned());
    assert_eq!(HELD.with(|h| h.borrow().pins()), 0);
    assert!(d.advance());
}

#[test]
fn a_pin_with_preemption_enabled_panics() {
    on_hart(0);
    PREEMPT_OFF.with(|p| p.set(false));
    let d = domain(1);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = d.pin();
    }));
    PREEMPT_OFF.with(|p| p.set(true));
    let p = r.expect_err("a pin with preemption enabled was accepted");
    let msg = p
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_default();
    assert!(msg.contains("preemption enabled"), "{msg}");
}

#[test]
fn a_switch_point_inside_a_pin_panics_through_the_checker_the_pin_told() {
    on_hart(0);
    let d = domain(1);
    HELD.with(|h| h.borrow().switch_point("schedule")); // (no pin: quiet)
    let pin = d.pin();
    let r = std::panic::catch_unwind(|| HELD.with(|h| h.borrow().switch_point("irq::window")));
    assert!(r.is_err(), "inside the section");
    drop(pin);
    HELD.with(|h| h.borrow().switch_point("schedule"));
}

#[test]
fn with_every_hart_unpinned_a_bag_empties_as_it_is_used() {
    // the progress property: a hart that retires and reclaims at its safe points never reaches its bound while no one is pinned
    on_hart(0);
    let d = domain(4);
    let mut freed = 0;
    for i in 0..1000u32 {
        match d.retire(i) {
            Ok(_) => {}
            Err(Full(_)) => panic!("the bag filled with every hart unpinned, at item {i}"),
        }
        freed += d.reclaim(|_| {});
    }
    freed += {
        d.advance();
        d.advance();
        d.reclaim(|_| {})
    };
    assert_eq!(freed, 1000, "every retired item came back");
    let s = d.bag_stats();
    assert_eq!(s.refused, 0);
    assert!(s.high_water <= CFG.bag_cap, "{s:?}");
    assert!(
        s.high_water <= CFG.trigger + 2,
        "kept short by the trigger's advance attempts: {s:?}"
    );
}

#[test]
fn with_one_hart_pinned_for_ever_the_bag_stops_at_its_bound_and_the_bound_is_reported() {
    let d = std::sync::Arc::new(domain(2));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let d2 = d.clone();
    let stuck = std::thread::spawn(move || {
        on_hart(1);
        let _pin = d2.pin();
        ready_tx.send(()).unwrap();
        stop_rx.recv().unwrap(); // pinned until told
    });
    ready_rx.recv().unwrap();
    on_hart(0);
    let mut taken = 0;
    let mut refused_at = None;
    for i in 0..100u32 {
        match d.retire(i) {
            Ok(_) => taken += 1,
            Err(Full(x)) => {
                assert_eq!(x, i, "the refused item comes back to the caller");
                refused_at.get_or_insert(i);
            }
        }
        d.reclaim(|_| panic!("nothing is reclaimable while a hart is pinned at an old epoch"));
    }
    // epoch 0 may move once (the pinned hart has seen 0); the items retired at 0 or 1 are not two epochs old, ever
    assert_eq!(taken, CFG.bag_cap, "the bag stopped at its bound");
    assert_eq!(refused_at, Some(CFG.bag_cap as u32));
    let s = d.bag_stats();
    assert_eq!((s.pending, s.high_water), (CFG.bag_cap, CFG.bag_cap));
    assert_eq!(
        s.refused,
        100 - CFG.bag_cap as u64,
        "the refusals are counted"
    );
    assert!(
        d.epoch() <= 1,
        "the epoch is held back by the pinned hart: {}",
        d.epoch()
    );
    // the pinned hart leaves: the bag drains and a retire is taken again
    stop_tx.send(()).unwrap();
    stuck.join().unwrap();
    d.advance();
    d.advance();
    assert_eq!(d.reclaim(|_| {}), CFG.bag_cap);
    assert!(d.retire(1000).is_ok());
}

#[test]
fn a_retire_at_the_trigger_says_when_something_is_due() {
    on_hart(0);
    let d = domain(1);
    // below the trigger no advance is attempted; at it, the epoch moves and the oldest items become due
    let mut saw_due = false;
    for i in 0..(CFG.trigger as u32 * 3) {
        if d.retire(i) == Ok(Retired::ReclaimDue) {
            saw_due = true;
            break;
        }
    }
    assert!(
        saw_due,
        "ReclaimDue is reported once the epoch has moved on twice"
    );
    assert!(d.epoch() >= 2);
    assert!(d.reclaim(|_| {}) >= 1);
}

#[test]
fn the_domain_is_sized_from_the_hart_count() {
    let d = domain(64);
    assert_eq!(d.harts(), 64);
    assert_eq!(d.config(), CFG);
    on_hart(63);
    let _p = d.pin();
    on_hart(0);
}

#[test]
fn a_hart_past_the_domain_panics() {
    on_hart(9);
    let d = domain(2);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = d.pin();
    }))
    .is_err());
    on_hart(0);
}

#[test]
fn a_hart_that_never_reaches_a_safe_point_is_refused_at_the_bound_with_nobody_pinned() {
    // the other cause of a full bag: no section is held, but the caller retired `bag_cap` items without reclaiming. The refusal gives the item back, and a
    // reclaim at a safe point makes room again
    on_hart(0);
    let d = domain(2);
    let mut refused = None;
    for i in 0..(CFG.bag_cap as u32 + 1) {
        if let Err(Full(x)) = d.retire(i) {
            refused = Some(x);
        }
    }
    assert_eq!(refused, Some(CFG.bag_cap as u32));
    assert_eq!(d.bag_stats().refused, 1);
    assert!(
        d.epoch() >= 2,
        "nobody is pinned, so the retires moved the epoch on"
    );
    assert!(d.reclaim(|_| {}) >= 1, "the older items are two epochs old");
    assert!(
        d.retire(refused.unwrap()).is_ok(),
        "the refused item is retired again"
    );
}

#[test]
fn a_contract_following_hart_never_fills_a_big_bag_with_nobody_pinned() {
    // the kernel's sizes (stride 48), and one whose room above the trigger is not a multiple of its stride: retire up to the contract's bound,
    // reach a safe point, and the whole bag is given back; a refused retire moves the epoch so that reclaim and retry make progress
    on_hart(0);
    for cfg in [
        Config::KERNEL,
        Config {
            bag_cap: 4096,
            trigger: 1000,
        },
    ] {
        let d: Domain<M, u32> = Domain::new(2, cfg);
        let mut freed = 0;
        for _ in 0..4 {
            for i in 0..(cfg.bag_cap - cfg.trigger) as u32 {
                assert!(d.retire(i).is_ok(), "refused inside the contract: {cfg:?}");
            }
            freed += d.reclaim(|_| {});
        }
        assert_eq!(freed, 4 * (cfg.bag_cap - cfg.trigger), "{cfg:?}");
        assert_eq!(d.bag_stats().pending, 0);
        // a full bag with the epoch stuck: refused retries still move it
        for i in 0..cfg.bag_cap as u32 {
            let _ = d.retire(i);
        }
        let _ = d.retire(0);
        d.reclaim(|_| {});
        assert!(
            d.retire(1).is_ok(),
            "reclaim and retry made no progress: {cfg:?}"
        );
    }
}

#[test]
fn a_refused_retire_always_moves_the_epoch_on() {
    // room above the trigger (3096) is not a multiple of the stride (48), so only the "refused" rule can advance at a full bag
    on_hart(0);
    let d: Domain<M, u32> = Domain::new(
        2,
        Config {
            bag_cap: 4096,
            trigger: 1000,
        },
    );
    for i in 0..4096u32 {
        d.retire(i).unwrap();
    }
    for k in 1..=3u64 {
        let before = d.epoch();
        assert!(d.retire(0).is_err());
        assert_eq!(d.epoch(), before + 1, "refusal {k} did not advance");
    }
}

/// SW1 (OSP4 part 3, the boot's "the collector never went idle"): a grace period's end waits only for the sections that began before it. Harts that never
/// pin (idle harts, harts running user code or kernel work with no section) do not hold it: with three of four harts never pinned, the sweeper's own
/// `grace_over` ends the period at its first look, and it does so again and again (a sweep per slice).
#[test]
fn a_hart_that_never_pins_does_not_hold_the_grace() {
    on_hart(0);
    let d = domain(4);
    for _ in 0..100 {
        let tag = d.grace_begin();
        assert!(
            d.grace_over(tag),
            "harts that never pinned held the grace at epoch {}",
            d.epoch()
        );
    }
    // (a hart that pinned once and let go is the same)
    on_hart(2);
    drop(d.pin());
    on_hart(0);
    let tag = d.grace_begin();
    assert!(d.grace_over(tag));
}

/// SW1: a section open on another hart when the grace began holds it (that is the point), and its end lets the next look end the period; a section
/// that begins after the grace began, at the epoch the grace moved to, does not hold it. Mutation: `--features fault-epoch-grace-early` fails the
/// first assert; for the test above, `advance` counting an unpinned participant (`l >> 1 != g` without `l & 1 == 1`) fails it.
#[test]
fn a_section_older_than_the_grace_holds_it_until_it_ends() {
    let d = std::sync::Arc::new(domain(2));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let d2 = d.clone();
    let reader = std::thread::spawn(move || {
        on_hart(1);
        let pin = d2.pin();
        ready_tx.send(()).unwrap();
        stop_rx.recv().unwrap();
        drop(pin);
        // (a new section, at the epoch the sweeper moved to: it is not older than the grace)
        let _again = d2.pin();
        ready_tx.send(()).unwrap();
        stop_rx.recv().unwrap();
    });
    ready_rx.recv().unwrap();
    on_hart(0);
    let tag = d.grace_begin();
    for _ in 0..10 {
        assert!(
            !d.grace_over(tag),
            "the grace ended with a section older than it open"
        );
    }
    stop_tx.send(()).unwrap();
    ready_rx.recv().unwrap();
    // (the reader is pinned again, at the current epoch: the period still ends, the newer section is not waited for past its epoch)
    let ended = d.grace_over(tag);
    stop_tx.send(()).unwrap();
    reader.join().unwrap();
    assert!(ended, "the grace did not end after the old section did");
}
