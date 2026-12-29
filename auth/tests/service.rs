//! `authd`'s request handling (USER-VIEW-SPEC's amendment of 2026-11-30, OD421): a `set` carries a number first, which is checked and
//! nothing more (nothing sends a request again, so the service remembers none); a `set` without one is refused; every `set` that has one
//! acts as the store allows.

use auth::service::Authd;
use auth::{Params, Store};

fn empty(recovery: bool) -> Authd {
    Authd::new(Store::default(), Params::TEST, recovery).unwrap()
}

fn check(a: &Authd, name: &str, pw: &[u8]) -> bool {
    a.store()
        .check(name, pw, &mut vec![0; Params::TEST.work_bytes().unwrap()])
}

#[test]
fn a_set_sets_once_and_the_store_is_then_closed_without_recovery() {
    let mut a = empty(false);
    assert_eq!(a.handle(1, "set 7 ann secret"), "ok");
    assert_eq!(a.handle(2, "count"), "1", "one credential was set");
    assert!(check(&a, "ann", b"secret"));
    // the store is no longer empty and recovery was not asked for: every later `set` is refused, whatever its number (the service remembers none)
    assert_eq!(a.handle(3, "set 7 ann secret"), "refused");
    assert_eq!(a.handle(4, "set 8 bob hunter2"), "refused");
    assert_eq!(a.handle(5, "count"), "1");
    assert!(!check(&a, "bob", b"hunter2"));
}

#[test]
fn a_set_without_a_number_is_refused_and_changes_nothing() {
    let mut a = empty(false);
    assert_eq!(a.handle(1, "set ann secret"), "refused");
    assert_eq!(a.handle(2, "set ann"), "refused");
    assert_eq!(a.handle(3, "set"), "refused");
    assert_eq!(a.handle(4, "set x ann secret"), "refused", "not a number");
    assert_eq!(a.handle(5, "count"), "0", "nothing was set");
    // a password with spaces keeps them
    assert_eq!(a.handle(6, "set 3 ann two words here"), "ok");
    assert!(check(&a, "ann", b"two words here"));
}

#[test]
fn recovery_resets_every_time_it_is_asked() {
    let mut a = empty(true);
    assert_eq!(a.handle(1, "set 1 ann first"), "ok");
    assert_eq!(a.handle(2, "set 2 ann second"), "ok");
    // the same number is a request like another: it acts again
    assert_eq!(a.handle(3, "set 1 ann first"), "ok");
    assert!(check(&a, "ann", b"first"));
    assert!(!check(&a, "ann", b"second"));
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
