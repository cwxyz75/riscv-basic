//! FA8: `authd`'s state answers a refused allocation, and checking a password allocates nothing: the working memory of the hash is reserved once, when
//! the state is made.

use auth::service::Authd;
use auth::{Params, Store, Verifier, SALT_LEN};
use failalloc::{arm, disarm, set_persist, start, sweep_eq};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

fn verifier(pw: &[u8]) -> Verifier {
    let mut work = vec![0u8; Params::TEST.work_bytes().unwrap()];
    Verifier::new(pw, [7; SALT_LEN], Params::TEST, &mut work).unwrap()
}

/// A store of `n` credentials.
fn store(n: usize) -> Store {
    let mut s = Store::default();
    for i in 0..n {
        s.set(&format!("user{i}"), verifier(b"pw")).unwrap();
    }
    s
}

#[test]
fn set_is_all_or_nothing() {
    // (several sizes: the store's own room grows at some of them and not at others)
    for n in 0..10 {
        let v = verifier(b"new");
        let s = sweep_eq(
            || store(n),
            |s| s.set("somebody-new", v.clone()),
            |s| s.to_text().unwrap(),
        );
        assert!(s.points > 0 && s.refusals > 0, "{n}: {s:?}");
    }
}

#[test]
fn text_of_a_store_is_refused_not_cut() {
    let s = sweep_eq(|| store(3), |s| s.to_text(), |s| s.names().count());
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_parse_that_runs_out_of_memory_says_so() {
    let text = store(9).to_text().unwrap();
    let s = sweep_eq(|| (), |()| Store::parse(&text), |()| ());
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_request_allocates_nothing_but_a_new_name() {
    let mut a = Authd::new(store(2), Params::TEST, true).unwrap();
    start(1);
    set_persist(true);
    arm();
    // with no memory at all: a check gives the right result, and so does setting the password of a profile that exists
    let replies = [
        a.handle(1, "check user0 pw"),
        a.handle(1, "check user0 no"),
        a.handle(1, "check nobody pw"),
        a.handle(1, "count"),
        a.handle(1, "reset-allowed"),
        a.handle(1, "set 1 user1 changed"),
        a.handle(1, "check user1 changed"),
        a.handle(1, "set 2 carol secret"),
        a.handle(1, "count"),
    ];
    let made = disarm();
    set_persist(false);
    start(0);
    let replies: Vec<&str> = replies.iter().map(|r| r.as_str()).collect();
    assert_eq!(
        replies,
        ["ok", "no", "no", "2", "ok", "ok", "ok", "no memory", "2"]
    );
    assert!(made <= 2, "only the new name asks for memory: {made}");
}

#[test]
fn a_state_without_room_for_its_working_memory_is_not_made() {
    start(1);
    arm();
    let r = Authd::new(Store::default(), Params::TEST, false);
    disarm();
    start(0);
    assert!(r.is_err());
}
