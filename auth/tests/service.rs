//! `authd`'s request handling (OD208, USER-VIEW-SPEC's amendment of 2026-11-30): a `set` carries a request id; a repeated id gets the
//! first reply and acts once; a `set` without an id is refused; the read-only requests carry none.

use auth::service::Authd;
use auth::{Params, Store};

fn empty(recovery: bool) -> Authd {
    Authd::new(Store::default(), Params::TEST, recovery)
}

#[test]
fn a_set_whose_reply_was_dropped_and_is_sent_again_answers_ok_and_acts_once() {
    let mut a = empty(false);
    assert_eq!(a.handle(1, "set 7 ann secret"), "ok");
    // (the reply is dropped; the setup session sends the same id again)
    assert_eq!(
        a.handle(2, "set 7 ann secret"),
        "ok",
        "the repeat is the first reply, not `refused`"
    );
    assert_eq!(a.handle(3, "count"), "1", "one credential was set");
    assert!(a.store().check("ann", b"secret"));
    // a fresh id is a new request: the store is no longer empty and recovery was not asked for, so it is refused
    assert_eq!(a.handle(4, "set 8 bob hunter2"), "refused");
    assert_eq!(a.handle(5, "count"), "1");
    assert!(!a.store().check("bob", b"hunter2"));
}

#[test]
fn a_repeated_refusal_is_the_same_refusal_and_a_repeat_does_not_reuse_a_newer_state() {
    let mut a = empty(false);
    assert_eq!(a.handle(1, "set 1 ann one"), "ok");
    assert_eq!(a.handle(2, "set 2 bob two"), "refused");
    // recovery is not on, so the repeat of 2 is still `refused`; and the repeat of 1 is still `ok`
    assert_eq!(a.handle(3, "set 2 bob two"), "refused");
    assert_eq!(a.handle(4, "set 1 ann one"), "ok");
}

#[test]
fn a_set_without_an_id_is_refused_and_changes_nothing() {
    let mut a = empty(false);
    assert_eq!(a.handle(1, "set ann secret"), "refused");
    assert_eq!(a.handle(2, "set ann"), "refused");
    assert_eq!(a.handle(3, "set"), "refused");
    assert_eq!(a.handle(4, "set x ann secret"), "refused", "not a number");
    assert_eq!(a.handle(5, "count"), "0", "nothing was set");
    // a password with spaces keeps them
    assert_eq!(a.handle(6, "set 3 ann two words here"), "ok");
    assert!(a.store().check("ann", b"two words here"));
}

#[test]
fn recovery_resets_with_a_new_id_each_time_and_a_repeat_acts_once() {
    let mut a = empty(true);
    assert_eq!(a.handle(1, "set 1 ann first"), "ok");
    assert_eq!(a.handle(2, "set 2 ann second"), "ok");
    // the repeat of the first must not put the first password back
    assert_eq!(a.handle(3, "set 1 ann first"), "ok");
    assert!(a.store().check("ann", b"second"));
    assert!(!a.store().check("ann", b"first"));
}

#[test]
fn the_read_only_requests_are_unchanged() {
    let mut a = empty(false);
    assert_eq!(a.handle(1, "reset-allowed"), "ok", "the store is empty");
    assert_eq!(a.handle(2, "set 1 ann pw"), "ok");
    assert_eq!(a.handle(3, "reset-allowed"), "no");
    assert_eq!(a.handle(4, "check ann pw"), "ok");
    assert_eq!(a.handle(5, "check ann nope"), "no");
    assert_eq!(a.handle(6, "check ann"), "bad request");
    assert_eq!(a.handle(7, "count"), "1");
    assert_eq!(a.handle(8, "count 1"), "bad request");
    assert_eq!(a.handle(9, "reset-allowed now"), "bad request");
    assert_eq!(a.handle(10, "frobnicate"), "bad request");
    let mut r = empty(true);
    assert_eq!(r.handle(1, "reset-allowed"), "ok");
}

#[test]
fn only_the_last_sixteen_ids_are_remembered() {
    let mut a = empty(true);
    for id in 1..=17u32 {
        assert_eq!(
            a.handle(u64::from(id), &format!("set {id} ann pw{id}")),
            "ok"
        );
    }
    assert_eq!(a.handle(19, "set 18 ann later"), "ok");
    // 17 and 2 are inside the sixteen: a repeat is the first reply and does not set the old password again
    assert_eq!(a.handle(20, "set 17 ann pw17"), "ok");
    assert_eq!(a.handle(21, "set 3 ann pw3"), "ok");
    assert!(a.store().check("ann", b"later"));
    // 1 and 2 have been forgotten (18 and the ids after it pushed them out): a repeat of 1 is a new request and acts
    assert_eq!(a.handle(22, "set 1 ann pw1"), "ok");
    assert!(a.store().check("ann", b"pw1"));
}

#[test]
fn an_id_reused_with_other_arguments_is_a_new_request() {
    let mut a = empty(true);
    assert_eq!(a.handle(1, "set 1 ann first"), "ok");
    assert_eq!(a.handle(2, "set 1 ann second"), "ok");
    assert!(a.store().check("ann", b"second"));
}
