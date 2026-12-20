//! The registry's queue of waiting opens (NR11, SD-SPEC amendment 2026-12-17, OD420): an open that asked to wait for a name nobody has published
//! (or whose service is gone) is kept, charged to its opener, and forwarded in order when the name is published.
use svc::directory::{pending_bytes, FORWARD_BATCH};
use svc::{
    AccountId, Accounts, Always, Budget, Directory, Limits, Pass, Pending, Refuse, Route, Sent,
    View, ROOT,
};

const WAIT: bool = true;

fn setup() -> (Directory<u32>, Accounts, AccountId) {
    let mut acc = Accounts::new(Limits::NONE);
    let a = acc.open(&mut Always, ROOT, Limits::NONE).unwrap();
    (Directory::new(), acc, a)
}

fn queue(d: &mut Directory<u32>, acc: &mut Accounts, a: AccountId, name: &[u8], ep: u32) {
    assert_eq!(d.route(&View::all(), name, WAIT), Route::Queue);
    d.enqueue(name, ep, 0, 1, a, acc, &mut Always).unwrap();
}

/// Run one pass offering every open to `send`, collecting what left.
fn pass(
    d: &mut Directory<u32>,
    acc: &mut Accounts,
    l: u32,
    mut send: impl FnMut(&Pending<u32>) -> Sent,
) -> (Pass, Vec<(u32, bool)>) {
    let mut out = Vec::new();
    let r = d.forward_pass(l, acc, &mut send, &mut |p, ok| out.push((p.endpoint, ok)));
    (r, out)
}

#[test]
fn opens_queue_before_the_publish_and_go_in_arrival_order() {
    let (mut d, mut acc, a) = setup();
    for ep in 1..=5 {
        queue(&mut d, &mut acc, a, b"clock", ep);
    }
    // not published: not listed, not found by a plain open, and nothing is ready
    assert_eq!(d.len(), 0);
    assert_eq!(d.route(&View::all(), b"clock", false), Route::NotFound);
    assert!(d.list_after(&View::all(), b"", 10).is_empty());
    assert!(d.next_ready().is_none());
    d.publish(b"clock", 100, a, &mut acc, &mut Always).unwrap();
    assert_eq!(d.next_ready(), Some(100));
    let (r, got) = pass(&mut d, &mut acc, 100, |_| Sent::Delivered);
    assert_eq!(r, Pass::Done);
    assert_eq!(got, (1..=5).map(|e| (e, true)).collect::<Vec<_>>(), "FIFO");
    assert_eq!(d.pending_total(), 0);
    assert_eq!(
        acc.usage(a).unwrap().1,
        svc::directory::entry_bytes(b"clock"),
        "every open's charge given back, the name's kept"
    );
}

#[test]
fn a_hidden_name_is_not_found_at_once_even_when_asked_to_wait() {
    let (mut d, mut acc, a) = setup();
    d.publish(b"clock", 1, a, &mut acc, &mut Always).unwrap();
    let narrow = View::all().restrict(&[b"clock"]).unwrap();
    assert_eq!(d.route(&narrow, b"random", WAIT), Route::NotFound);
    assert_eq!(d.route(&narrow, b"random", false), Route::NotFound);
    // a name nobody published, in a view that allows it, is held
    let narrow = View::all().restrict(&[b"random"]).unwrap();
    assert_eq!(d.route(&narrow, b"random", WAIT), Route::Queue);
    assert_eq!(d.route(&narrow, b"random", false), Route::NotFound);
}

#[test]
fn a_stale_name_holds_a_waiting_open_and_refuses_a_plain_one() {
    let (mut d, mut acc, a) = setup();
    d.publish(b"net", 1, a, &mut acc, &mut Always).unwrap();
    assert_eq!(d.route(&View::all(), b"net", WAIT), Route::Forward(1));
    d.mark_stale_listener(1);
    assert_eq!(d.route(&View::all(), b"net", false), Route::Unavailable);
    queue(&mut d, &mut acc, a, b"net", 7);
    assert!(d.next_ready().is_none(), "nothing goes to a dead service");
    // the republish forwards it
    d.publish(b"net", 2, a, &mut acc, &mut Always).unwrap();
    assert_eq!(d.next_ready(), Some(2));
    let (_, got) = pass(&mut d, &mut acc, 2, |_| Sent::Delivered);
    assert_eq!(got, vec![(7, true)]);
}

#[test]
fn while_opens_are_queued_a_new_open_joins_the_end_waiting_or_not() {
    let (mut d, mut acc, a) = setup();
    d.publish(b"net", 1, a, &mut acc, &mut Always).unwrap();
    assert_eq!(d.route(&View::all(), b"net", false), Route::Forward(1));
    d.enqueue(b"net", 5, 0, 1, a, &mut acc, &mut Always)
        .unwrap();
    assert_eq!(d.route(&View::all(), b"net", false), Route::Queue);
    assert_eq!(d.route(&View::all(), b"net", WAIT), Route::Queue);
    d.enqueue(b"net", 6, 0, 1, a, &mut acc, &mut Always)
        .unwrap();
    assert_eq!(
        d.next_ready(),
        None,
        "queued after the publish: the caller blocks or readies it"
    );
}

#[test]
fn the_charge_is_given_back_when_a_client_closes_and_on_unpublish() {
    let (mut d, mut acc, a) = setup();
    let b = acc.open(&mut Always, ROOT, Limits::NONE).unwrap();
    queue(&mut d, &mut acc, a, b"clock", 1);
    queue(&mut d, &mut acc, b, b"clock", 2);
    queue(&mut d, &mut acc, b, b"clock", 3);
    let each = pending_bytes(b"clock");
    assert_eq!(acc.usage(a).unwrap().1, each);
    assert_eq!(acc.usage(b).unwrap().1, 2 * each);
    // a client's close finds its open by the endpoint
    let p = d.cancel(2, &mut acc).unwrap();
    assert_eq!((p.endpoint, p.payer), (2, b));
    assert_eq!(acc.usage(b).unwrap().1, each);
    assert!(d.cancel(2, &mut acc).is_none());
    assert_eq!(d.pending_len(b"clock"), 2);
    // the rest go in order
    d.publish(b"clock", 9, a, &mut acc, &mut Always).unwrap();
    let held_a = acc.usage(a).unwrap().1;
    assert_eq!(held_a, each + svc::directory::entry_bytes(b"clock"));
    let g = d.unpublish(b"clock", &mut acc).unwrap();
    assert_eq!(g.listener, 9);
    let mut closed = vec![];
    while let Some(p) = d.pop_named(b"clock", &mut acc) {
        closed.push(p.endpoint);
    }
    assert_eq!(closed, vec![1, 3]);
    assert_eq!(acc.usage(a).unwrap().1, 0);
    assert_eq!(acc.usage(b).unwrap().1, 0);
    assert_eq!(d.pending_total(), 0);
    assert!(
        d.next_ready().is_none(),
        "the slot of an unpublished name is skipped"
    );
    // and the last open of an unpublished name leaves nothing behind
    assert_eq!(d.route(&View::all(), b"clock", false), Route::NotFound);
}

#[test]
fn a_cancelled_open_does_not_keep_an_awaited_name() {
    let (mut d, mut acc, a) = setup();
    queue(&mut d, &mut acc, a, b"x", 1);
    d.cancel(1, &mut acc).unwrap();
    assert_eq!(d.route(&View::all(), b"x", WAIT), Route::Queue);
    assert_eq!(d.pending_len(b"x"), 0);
    assert_eq!(acc.usage(a).unwrap().1, 0);
}

#[test]
fn one_pass_forwards_at_most_the_batch_and_the_names_take_turns() {
    let (mut d, mut acc, a) = setup();
    let n = FORWARD_BATCH * 2 + 3;
    for ep in 0..n as u32 {
        queue(&mut d, &mut acc, a, b"net", ep);
    }
    queue(&mut d, &mut acc, a, b"clock", 1000);
    d.publish(b"net", 1, a, &mut acc, &mut Always).unwrap();
    d.publish(b"clock", 2, a, &mut acc, &mut Always).unwrap();
    assert_eq!(FORWARD_BATCH, 64);
    let l = d.next_ready().unwrap();
    assert_eq!(l, 1);
    let (r, got) = pass(&mut d, &mut acc, l, |_| Sent::Delivered);
    assert_eq!((r, got.len()), (Pass::More, 64));
    // the other name is served before the rest of this one
    assert_eq!(d.next_ready(), Some(2), "one name does not starve the rest");
    let (r, got) = pass(&mut d, &mut acc, 2, |_| Sent::Delivered);
    assert_eq!((r, got), (Pass::Done, vec![(1000, true)]));
    let l = d.next_ready().unwrap();
    let (r, got) = pass(&mut d, &mut acc, l, |_| Sent::Delivered);
    assert_eq!((r, got.len()), (Pass::More, 64));
    assert_eq!(got.first().unwrap().0, 64, "in order across passes");
    let l = d.next_ready().unwrap();
    let (r, got) = pass(&mut d, &mut acc, l, |_| Sent::Delivered);
    assert_eq!((r, got.len()), (Pass::Done, 3));
    assert!(d.next_ready().is_none());
}

#[test]
fn a_full_listener_stops_the_pass_and_keeps_the_order() {
    let (mut d, mut acc, a) = setup();
    for ep in 0..10 {
        queue(&mut d, &mut acc, a, b"net", ep);
    }
    d.publish(b"net", 1, a, &mut acc, &mut Always).unwrap();
    let l = d.next_ready().unwrap();
    let mut room = 4;
    let (r, got) = pass(&mut d, &mut acc, l, |_| {
        if room == 0 {
            Sent::Full
        } else {
            room -= 1;
            Sent::Delivered
        }
    });
    assert_eq!(r, Pass::Blocked);
    assert_eq!(got, (0..4).map(|e| (e, true)).collect::<Vec<_>>());
    assert!(d.is_blocked(1));
    assert!(d.next_ready().is_none(), "nothing is ready until WRITABLE");
    // a new open, plain or waiting, goes behind
    assert_eq!(d.route(&View::all(), b"net", false), Route::Queue);
    d.enqueue(b"net", 99, 0, 1, a, &mut acc, &mut Always)
        .unwrap();
    assert!(d.next_ready().is_none());
    d.unblock(1);
    assert!(!d.is_blocked(1));
    assert_eq!(d.next_ready(), Some(1));
    let (r, got) = pass(&mut d, &mut acc, 1, |_| Sent::Delivered);
    assert_eq!(r, Pass::Done);
    let mut want: Vec<u32> = (4..10).collect();
    want.push(99);
    assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), want);
}

#[test]
fn a_refused_forward_drops_that_open_and_goes_on() {
    let (mut d, mut acc, a) = setup();
    for ep in 0..4 {
        queue(&mut d, &mut acc, a, b"net", ep);
    }
    d.publish(b"net", 1, a, &mut acc, &mut Always).unwrap();
    let l = d.next_ready().unwrap();
    let (r, got) = pass(&mut d, &mut acc, l, |p| {
        if p.endpoint == 1 {
            Sent::Refused
        } else {
            Sent::Delivered
        }
    });
    assert_eq!(r, Pass::Done);
    assert_eq!(got, vec![(0, true), (1, false), (2, true), (3, true)]);
    assert_eq!(acc.usage(a).unwrap().1, svc::directory::entry_bytes(b"net"));
}

#[test]
fn a_closed_listener_marks_the_name_stale_and_keeps_the_rest_queued() {
    let (mut d, mut acc, a) = setup();
    for ep in 0..4 {
        queue(&mut d, &mut acc, a, b"net", ep);
    }
    d.publish(b"net", 1, a, &mut acc, &mut Always).unwrap();
    let l = d.next_ready().unwrap();
    let mut n = 0;
    let (r, got) = pass(&mut d, &mut acc, l, |_| {
        n += 1;
        if n > 2 {
            Sent::Closed
        } else {
            Sent::Delivered
        }
    });
    assert_eq!(r, Pass::Stale);
    assert_eq!(got.len(), 2);
    assert_eq!(d.route(&View::all(), b"net", false), Route::Unavailable);
    assert_eq!(d.pending_len(b"net"), 2);
    d.publish(b"net", 2, a, &mut acc, &mut Always).unwrap();
    let l = d.next_ready().unwrap();
    assert_eq!(l, 2);
    let (_, got) = pass(&mut d, &mut acc, l, |_| Sent::Delivered);
    assert_eq!(got, vec![(2, true), (3, true)]);
}

#[test]
fn a_republish_while_ready_serves_the_queue_once_under_the_new_listener() {
    let (mut d, mut acc, a) = setup();
    queue(&mut d, &mut acc, a, b"net", 1);
    d.publish(b"net", 10, a, &mut acc, &mut Always).unwrap();
    d.mark_stale_listener(10);
    d.publish(b"net", 11, a, &mut acc, &mut Always).unwrap();
    assert_eq!(d.next_ready(), Some(11));
    assert!(
        d.next_ready().is_none(),
        "the old listener's slot is skipped"
    );
}

#[test]
fn a_quota_or_a_heap_without_room_refuses_and_changes_nothing() {
    let (mut d, mut acc, _) = setup();
    let tight = acc
        .open(
            &mut Always,
            ROOT,
            Limits {
                held_bytes: pending_bytes(b"x"),
                ..Limits::NONE
            },
        )
        .unwrap();
    d.enqueue(b"x", 1, 0, 1, tight, &mut acc, &mut Always)
        .unwrap();
    let before = acc.usage(tight).unwrap();
    assert_eq!(
        d.enqueue(b"x", 2, 0, 1, tight, &mut acc, &mut Always),
        Err(Refuse::Quota)
    );
    assert_eq!(acc.usage(tight).unwrap(), before);
    assert_eq!(d.pending_len(b"x"), 1);
    let mut none = Budget::new(0);
    let (mut d2, mut acc2, a2) = setup();
    assert_eq!(
        d2.enqueue(b"x", 1, 0, 1, a2, &mut acc2, &mut none),
        Err(Refuse::NoMemory)
    );
    assert_eq!(d2.pending_total(), 0);
    assert_eq!(acc2.usage(a2).unwrap().1, 0);
    assert_eq!(d2.route(&View::all(), b"x", false), Route::NotFound);
}
