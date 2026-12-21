//! FA4: every table operation of `svc` under the N-th-allocation-failure sweep (`failalloc::sweep_eq`): the operation either succeeds or answers `NoMemory`
//! (`Refuse::NoMemory`, `CookieBegin::NoMemory`, `Refused::NoMemory`), and the table is exactly as it was, whichever of its allocations is refused (and, in the
//! persistent mode, every one after it). These test the real allocations: there is no probe of the heap to inject at (the `Room` of the old tests).
use failalloc::sweep_eq;
use falloc::{FVec, NoMemory};
use svc::cookies::{CookieBegin, CookieTable};
use svc::directory::pending_bytes;
use svc::pipeline::{Link, Pipeline, Recv, Refused, SendError};
use svc::posted::PostedSet;
use svc::waitq::WaitQueue;
use svc::watch::DeliveryWatch;
use svc::{AccountId, Accounts, ConnTable, Directory, Limits, Refuse, View, ROOT};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

fn refused<E: std::fmt::Debug + PartialEq>(e: E, want: E) {
    assert_eq!(e, want);
}

fn fv(xs: &[u8]) -> FVec<u8> {
    FVec::try_from_slice(xs).unwrap()
}

/// What the books of an account say, and how many are alive.
fn books(a: &Accounts) -> (usize, (u32, u32, u32)) {
    (a.count(), a.usage(ROOT).unwrap())
}

#[test]
fn an_account_open_is_all_or_nothing() {
    let s = sweep_eq(
        || Accounts::new(Limits::NONE).unwrap(),
        |a| a.open(ROOT, Limits::NONE).map(|_| ()),
        books,
    );
    assert!(s.refusals > 0 && s.points > 0, "{s:?}");
    // (the same on a table of many: the open that splits a chunk)
    let s = sweep_eq(
        || {
            let mut a = Accounts::new(Limits::NONE).unwrap();
            for _ in 0..40 {
                a.open(ROOT, Limits::NONE).unwrap();
            }
            a
        },
        |a| a.open(ROOT, Limits::NONE).map(|_| ()),
        books,
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn the_error_of_a_refused_open_is_no_memory() {
    let mut refusals = 0;
    sweep_eq(
        || Accounts::new(Limits::NONE).unwrap(),
        |a| {
            let r = a.open(ROOT, Limits::NONE);
            if let Err(e) = &r {
                refused(*e, Refuse::NoMemory);
                refusals += 1;
            }
            r.map(|_| ())
        },
        books,
    );
    assert!(refusals > 0);
}

#[allow(clippy::type_complexity)]
fn conn_state(t: &ConnTable<u32>, a: &Accounts) -> (usize, Vec<u64>, (usize, (u32, u32, u32))) {
    (t.len(), t.keys().collect(), books(a))
}

#[test]
fn a_connection_admission_is_all_or_nothing() {
    let mut refusals = 0;
    for existing in [0usize, 1, 16, 17, 40] {
        let s = sweep_eq(
            || {
                let mut a = Accounts::new(Limits::NONE).unwrap();
                let mut t: ConnTable<u32> = ConnTable::new();
                for i in 0..existing {
                    t.insert(&mut a, ROOT, i as u32).unwrap();
                }
                (t, a)
            },
            |(t, a)| t.insert(a, ROOT, 9).map(|_| ()),
            |(t, a)| conn_state(t, a),
        );
        // (a table that kept room from its earlier inserts allocates nothing: there is nothing to refuse then)
        refusals += s.refusals;
        assert!(existing != 0 || s.refusals > 0, "{existing}: {s:?}");
    }
    assert!(refusals > 0);
}

#[test]
fn a_hold_and_a_rehold_are_all_or_nothing() {
    let s = sweep_eq(
        || {
            let mut a = Accounts::new(Limits::NONE).unwrap();
            let mut t: ConnTable<u32> = ConnTable::new();
            let k = t.insert(&mut a, ROOT, 1).unwrap();
            (t, a, k, fv(&[1, 2, 3]))
        },
        |(t, a, k, bytes)| t.hold(a, *k, core::mem::take(bytes), None, 5),
        |(t, a, k, _)| (conn_state(t, a), t.is_held(*k), t.held_keys().count()),
    );
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(
        || {
            let mut a = Accounts::new(Limits::NONE).unwrap();
            let mut t: ConnTable<u32> = ConnTable::new();
            let k = t.insert(&mut a, ROOT, 1).unwrap();
            t.hold(&mut a, k, fv(&[1, 2, 3]), None, 5).unwrap();
            let h = t.take_held(&mut a, k).unwrap();
            // (what the set of holds kept is given back by a full release: start it empty so that the rehold needs room)
            (t, a, k, Some(h))
        },
        |(t, a, k, h)| t.rehold(a, *k, h.take().unwrap()),
        |(t, a, k, _)| (conn_state(t, a), t.is_held(*k)),
    );
    // (the take left the room its hold had made, so the rehold allocates nothing: it cannot be refused, which is the point: `rehold` of what was just released
    // fits again)
    assert_eq!(s.refusals, 0, "{s:?}");
}

fn dir_state(d: &Directory<u32>, a: &Accounts) -> AcctState {
    (
        d.len(),
        d.pending_total(),
        d.pending_len(b"n"),
        books(a),
        d.has_ready(),
    )
}

#[test]
fn a_publish_is_all_or_nothing() {
    for existing in [0usize, 1, 40] {
        let s = sweep_eq(
            || {
                let mut a = Accounts::new(Limits::NONE).unwrap();
                let mut d: Directory<u32> = Directory::new();
                for i in 0..existing {
                    d.publish(format!("e{i}").as_bytes(), i as u32, ROOT, &mut a)
                        .unwrap();
                }
                (d, a)
            },
            |(d, a)| d.publish(b"n", 999, ROOT, a).map(|_| ()),
            |(d, a)| dir_state(d, a),
        );
        assert!(existing != 0 || s.refusals > 0, "{existing}: {s:?}");
    }
    // (a stale name is replaced: its copy for the index by listener, with an open waiting behind it)
    let s = sweep_eq(
        || {
            let mut a = Accounts::new(Limits::NONE).unwrap();
            let mut d: Directory<u32> = Directory::new();
            d.publish(b"n", 1, ROOT, &mut a).unwrap();
            d.enqueue(b"n", 50, 0, 0, ROOT, &mut a).unwrap();
            d.mark_stale_listener(1);
            (d, a)
        },
        |(d, a)| d.publish(b"n", 2, ROOT, a).map(|_| ()),
        |(d, a)| (dir_state(d, a), d.is_live(b"n")),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn an_enqueue_is_all_or_nothing() {
    // (a name with no queue yet, and one that has a queue already)
    for prior in [false, true] {
        let s = sweep_eq(
            || {
                let mut a = Accounts::new(Limits::NONE).unwrap();
                let mut d: Directory<u32> = Directory::new();
                if prior {
                    d.enqueue(b"n", 49, 0, 0, ROOT, &mut a).unwrap();
                }
                (d, a)
            },
            |(d, a)| d.enqueue(b"n", 50, 0, 0, ROOT, a),
            |(d, a)| dir_state(d, a),
        );
        assert!(s.refusals > 0, "prior {prior}: {s:?}");
    }
    // an enqueue is charged what `pending_bytes` says
    let mut a = Accounts::new(Limits::NONE).unwrap();
    let before = a.usage(ROOT).unwrap().1;
    let mut d: Directory<u32> = Directory::new();
    d.enqueue(b"n", 1, 0, 0, ROOT, &mut a).unwrap();
    assert_eq!(a.usage(ROOT).unwrap().1, before + pending_bytes(b"n"));
}

#[test]
fn a_view_is_built_whole_or_not_at_all() {
    let s = sweep_eq(
        View::all,
        |v| v.restrict(&[b"abc", b"de", b"fgh"]).map(|_| ()),
        |v| v.is_all(),
    );
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(
        || View::all().restrict(&[b"abc", b"de"]).unwrap(),
        |v| v.try_clone().map(|_| ()),
        |v| v.bytes(),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_cookie_begin_and_record_are_all_or_nothing() {
    let s = sweep_eq(
        || (CookieTable::new(), Accounts::new(Limits::NONE).unwrap()),
        |(c, a)| match c.begin(a, ROOT, 7) {
            CookieBegin::New => Ok(()),
            CookieBegin::NoMemory => Err(NoMemory),
            other => panic!("{other:?}"),
        },
        |(c, a)| (c.len(), c.charged(), books(a)),
    );
    assert!(s.refusals > 0, "{s:?}");
    // (`record` makes the answered row, and forgets the entry if it cannot: the entry and its charge go together)
    let s = sweep_eq(
        || {
            let mut a = Accounts::new(Limits::NONE).unwrap();
            let mut c = CookieTable::new();
            assert_eq!(c.begin(&mut a, ROOT, 7), CookieBegin::New);
            (c, a)
        },
        |(c, a)| {
            c.record(a, ROOT, 7, b"hello");
            // (the table holds the entry, with or without its notice, exactly as often as it holds its charge)
            assert_eq!(
                c.charged(),
                c.len() as u32 * (svc::cookies::ENTRY_BYTES + svc::cookies::RESERVE)
            );
            assert_eq!(a.usage(ROOT).unwrap().1, c.charged());
            Ok::<(), ()>(())
        },
        |_| (),
    );
    assert!(s.points > 0, "{s:?}");
}

struct Wire {
    sent: usize,
}

impl Link for Wire {
    fn send(&mut self, _msg: &[u8]) -> Result<(), SendError> {
        self.sent += 1;
        Ok(())
    }
    fn recv(&mut self) -> Recv {
        Recv::Empty
    }
    fn close(&mut self, _h: u64) {}
}

#[test]
fn a_pipelined_request_is_sent_only_if_its_slot_is_made() {
    let s = sweep_eq(
        || (Pipeline::<u32>::new(8), Wire { sent: 0 }),
        |(p, w)| {
            p.submit(w, 1, |id| FVec::try_from_slice(&id.to_le_bytes()))
                .map_err(|(e, _)| e)
        },
        |(p, w)| (p.outstanding(), w.sent),
    );
    assert!(s.refusals > 0, "{s:?}");
    let mut p = Pipeline::<u32>::new(8);
    let mut w = Wire { sent: 0 };
    let r = failalloc_once(|| p.submit(&mut w, 1, |_| Err(NoMemory)));
    assert!(matches!(r, Err((Refused::NoMemory, 1))));
    assert_eq!((p.outstanding(), w.sent), (0, 0));
}

fn failalloc_once<R>(f: impl FnOnce() -> R) -> R {
    f()
}

#[test]
fn a_wait_queue_entry_is_charged_only_if_it_is_queued() {
    let s = sweep_eq(
        || {
            (
                WaitQueue::<u64>::new(),
                Accounts::new(Limits::NONE).unwrap(),
            )
        },
        |(q, a)| q.enqueue(a, ROOT, 100, 5).map_err(|(_, e)| e),
        |(q, a)| (q.len(), books(a)),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_posted_accept_is_kept_whole_or_not_at_all() {
    let s = sweep_eq(
        PostedSet::<u32>::new,
        |p| {
            let c = p.fresh_cookie();
            p.insert(c, 5)
        },
        |p| p.len(),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_listener_slot_for_deliveries_is_kept_whole_or_not_at_all() {
    let s = sweep_eq(
        DeliveryWatch::new,
        |w| {
            if w.reserve_slot() {
                Ok(())
            } else {
                Err(NoMemory)
            }
        },
        |w| (w.capacity() >= 2, w.has_done()),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn account_ids_in_a_sweep_stay_distinct() {
    // (a sanity check of the harness on this crate: a run that is not refused makes the account)
    let mut a = Accounts::new(Limits::NONE).unwrap();
    let x: AccountId = a.open(ROOT, Limits::NONE).unwrap();
    let y = a.open(ROOT, Limits::NONE).unwrap();
    assert_ne!(x, y);
}

type AcctState = (usize, usize, usize, (usize, (u32, u32, u32)), bool);
