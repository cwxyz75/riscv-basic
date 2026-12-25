//! ORG1: the per-call dying list under the checkers (INVARIANTS KT9, OW1, WO1; `kcore::dying`). No destruction pushes onto a list the registry shares: the
//! references a call's last-handle close frees wait on **that call's own list**, which the thread keeps between its sections and the registry holds only while
//! the section runs (`Registry::install_dying`), and the call returns only when its list is empty.
//!
//! The graph: two channel pairs P and Q and a third pair R. P's far end holds, in its queue, handles to Q's near end and R's near end; Q's far end holds P's near
//! end... in short, the queues hold handles to each other and to a third object, so that **the two callers' destructions reach the same objects**: the caller
//! that closes the last handle of one end frees the ends its queue names, and tells their peers, while the other does the same from the other side.
//! Each caller pays in slices of **one** reference, one section per slice, with a preemption point between them, so the schedules cut every cascade.
//!
//! After every interleaving, with both lists empty: every object was destroyed exactly once (no body left in a slot, none freed twice: a doubled reference
//! panics in the registry), no reference was lost (the registry has no live object, no handle names one), and the in-flight count ends at 0 (IF1).
//!
//! Negative control `fault-dying-shared`: one list for every call (a section's end leaves what it holds in the registry, the next section puts its own copy
//! back over it): a reference another call pushed meanwhile is lost, and one that was paid is paid again, and the test fails.
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test dying_list_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test dying_list_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --features fault-dying-shared --test dying_list_concurrency
#![cfg(any(loom, shuttle))]

use abi::Handle;
use kcore::dying::Dying;
use kcore::handle::HandleTable;
use kcore::ipc::{channel_create, channel_write, Kobjs};
use std::sync::Arc;

#[cfg(loom)]
use loom::{sync::Mutex, thread};
#[cfg(shuttle)]
use shuttle::{sync::Mutex, thread};

/// A call: its table, and its dying list, kept between its sections (the thread's own, `kernel/src/thread.rs`).
struct Call {
    table: HandleTable,
    list: Dying,
}

/// One section of the object lock for `c`: its list goes in, `f` runs, what is left of the list comes back to the call.
fn section<R>(
    reg: &Mutex<kcore::ipc::KOwned>,
    c: &mut Call,
    f: impl FnOnce(&mut Kobjs, &mut HandleTable) -> R,
) -> R {
    let mut g = reg.lock().unwrap();
    let prev = g.cx().install_dying(c.list);
    assert!(
        prev.is_empty(),
        "a section opened with another call's list in the registry"
    );
    let r = f(&mut g.cx(), &mut c.table);
    c.list = g.cx().install_dying(Dying::new());
    r
}

/// The call closes `h` (the references the close frees are pushed, not paid), then pays its list a reference at a time, a section a slice, until it is empty.
fn close_and_pay(reg: &Mutex<kcore::ipc::KOwned>, c: &mut Call, h: Handle) {
    section(reg, c, |r, t| {
        let e = t.close_entry(r, h).unwrap();
        r.release_later(e.obj);
    });
    let mut n = 0;
    loop {
        thread::yield_now();
        let more = section(reg, c, |r, _| {
            let mut cleanup = None;
            let out = r.dying_step(1, &mut cleanup);
            assert!(cleanup.is_none(), "a channel needs no cleanup");
            out.more
        });
        if !more {
            break;
        }
        n += 1;
        assert!(n < 200, "a list that does not drain");
    }
    assert!(c.list.is_empty(), "a call returns with its list empty");
}

fn model() {
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut setup = HandleTable::new(32);
    let (pa, pb) = channel_create(&mut reg.cx(), &mut setup).unwrap();
    let (qa, qb) = channel_create(&mut reg.cx(), &mut setup).unwrap();
    let (ra, rb) = channel_create(&mut reg.cx(), &mut setup).unwrap();
    // qb's queue holds pb and rb (written through qa); pb's queue holds qa and ra (written through pa)
    channel_write(&mut reg.cx(), &mut setup, qa, b"", &[pb, rb]).unwrap();
    channel_write(&mut reg.cx(), &mut setup, pa, b"", &[qa, ra]).unwrap();
    // the callers' tables: A holds pa, B holds qb; nothing else names any of the six objects
    let mut ta = HandleTable::new(8);
    let mut tb = HandleTable::new(8);
    let e = setup.remove_for_transfer(&mut reg, pa).unwrap();
    let ha = ta.insert(&mut reg, e.obj, e.rights).unwrap();
    let e = setup.remove_for_transfer(&mut reg, qb).unwrap();
    let hb = tb.insert(&mut reg, e.obj, e.rights).unwrap();
    assert_eq!(setup.objects().count(), 0);
    assert_eq!(reg.live(), 6);
    let reg = Arc::new(Mutex::new(reg));
    let a = {
        let reg = reg.clone();
        thread::spawn(move || {
            let mut c = Call {
                table: ta,
                list: Dying::new(),
            };
            close_and_pay(&reg, &mut c, ha);
        })
    };
    let b = {
        let reg = reg.clone();
        thread::spawn(move || {
            let mut c = Call {
                table: tb,
                list: Dying::new(),
            };
            close_and_pay(&reg, &mut c, hb);
        })
    };
    a.join().unwrap();
    b.join().unwrap();
    let reg = reg.lock().unwrap();
    assert_eq!(
        reg.live(),
        0,
        "an object was not destroyed, or a reference was lost"
    );
    assert!(
        !reg.sec.dying().pending(),
        "the registry holds a list nobody pays"
    );
    assert_eq!(
        reg.shared().inflight(),
        0,
        "IF1: the in-flight count ends at 0"
    );
    assert_eq!(reg.queued_bytes_scan(), 0, "the meter ends at 0");
    assert_eq!(
        reg.dying_owed(),
        (0, 0),
        "the leak oracle: (references owed, shells outstanding) with both lists paid"
    );
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most. Each seed is one schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
/// `check_random_with_seed(.., seed, 1)`. Without the fault they are a few more schedules of the search. A seed names a schedule of this model over
/// this code: when a change moves the schedules and a control is no longer caught (`scripts/neg_control.sh` says so), run the control's command
/// with the fault, take the new "failing seed" lines from its output and put them here.
#[cfg(shuttle)]
fn known_schedules(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    let f = std::sync::Arc::new(f);
    for &seed in seeds {
        let f = f.clone();
        shuttle::check_random_with_seed(move || f(), seed, 1);
    }
}

fn explore(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(2);
        b.check(f);
        let _ = seeds;
    }
    #[cfg(shuttle)]
    {
        let f = Arc::new(f);
        let g = f.clone();
        let h = f.clone();
        known_schedules(move || h(), seeds);
        shuttle::check_random(move || f(), 2000);
        shuttle::check_pct(move || g(), 2000, 3);
    }
}

#[test]
fn two_calls_destroying_through_each_other_pay_each_reference_once() {
    // (`fault-dying-shared`)
    explore(model, &[13160565807005648999, 16774574072652637433]);
}
