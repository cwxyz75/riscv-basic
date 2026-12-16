//! The request-id table (OD189, OD193): a retry of a request whose reply the client dropped is answered with the first outcome and
//! the server acts once; the table's bound; its charge to the connection's account.
//!
//! The toy server below is what every server on the runtime does for a request that needs an id: ask the table first, act only on
//! `New`, and record the reply it sends. Its `acts` counter is the effect.

use std::collections::BTreeMap;
use svc::ids::{Begin, ENTRY_BYTES, MAX_IDS, MAX_OUTCOME, RESERVE};
use svc::{Accounts, ConnTable, Limits, ROOT};

const POOL: Limits = Limits {
    conns: 64,
    held_bytes: 64 * 1024,
    inflight: 64,
    stream_bytes: 0,
    file_bytes: u32::MAX,
};

struct Toy {
    accounts: Accounts,
    conns: ConnTable<()>,
    /// Times the server did what a request asked, by id.
    acts: BTreeMap<u32, u32>,
    /// What every reply said (a counter: the first outcome of an id is told from a second by its value).
    next_outcome: u8,
    /// Mutation switch: a server that ignores the id.
    ignore_ids: bool,
}

impl Toy {
    fn new(pool: Limits) -> Toy {
        Toy {
            accounts: Accounts::new(pool),
            conns: ConnTable::new(),
            acts: BTreeMap::new(),
            next_outcome: 0,
            ignore_ids: false,
        }
    }

    fn connect(&mut self, account: svc::AccountId) -> u64 {
        self.conns
            .insert(&mut self.accounts, &mut svc::Always, account, ())
            .unwrap()
    }

    /// One request with the request id `id` (its hash is `fp`); returns the reply the client sees, or `None` if the server said
    /// nothing (a retry of a request still being served).
    fn request(&mut self, key: u64, id: u32, fp: u64, retry: bool) -> Option<Vec<u8>> {
        let begin = if self.ignore_ids {
            Begin::New
        } else {
            self.conns
                .begin_request(&mut self.accounts, &mut svc::Always, key, id, fp, retry)
                .unwrap()
        };
        match begin {
            Begin::Replay(bytes) => Some(bytes),
            Begin::InFlight | Begin::Quota | Begin::NoMemory | Begin::Lost => None,
            Begin::New => {
                *self.acts.entry(id).or_default() += 1;
                self.next_outcome = self.next_outcome.wrapping_add(1);
                let reply = vec![self.next_outcome; 8];
                self.conns
                    .record_outcome(&mut self.accounts, key, id, &reply)
                    .unwrap();
                Some(reply)
            }
        }
    }
}

#[test]
fn a_retry_after_a_dropped_reply_acts_once_and_returns_the_first_outcome() {
    let mut s = Toy::new(POOL);
    let k = s.connect(ROOT);
    let first = s.request(k, 7, 0xabc, false).unwrap(); // its reply is dropped by the client
    let again = s.request(k, 7, 0xabc, true).unwrap();
    assert_eq!(again, first, "the first outcome");
    assert_eq!(s.acts[&7], 1, "one effect");
    // and a third time
    assert_eq!(s.request(k, 7, 0xabc, true).unwrap(), first);
    assert_eq!(s.acts[&7], 1);
}

#[test]
fn a_server_that_ignores_the_id_acts_twice() {
    // the mutation: the same scenario with the table switched off must fail the test above
    let mut s = Toy::new(POOL);
    s.ignore_ids = true;
    let k = s.connect(ROOT);
    let first = s.request(k, 7, 0xabc, false).unwrap();
    let again = s.request(k, 7, 0xabc, true).unwrap();
    assert_ne!(again, first);
    assert_eq!(s.acts[&7], 2);
}

#[test]
fn ids_belong_to_a_connection() {
    let mut s = Toy::new(POOL);
    let (a, b) = (s.connect(ROOT), s.connect(ROOT));
    let ra = s.request(a, 1, 5, false).unwrap();
    // the same id on another connection is another request
    let rb = s.request(b, 1, 5, true).unwrap();
    assert_ne!(ra, rb);
    assert_eq!(s.acts[&1], 2);
}

#[test]
fn a_request_that_reuses_an_id_is_new() {
    let mut s = Toy::new(POOL);
    let k = s.connect(ROOT);
    let first = s.request(k, 3, 111, false).unwrap();
    // not marked as a retry: new, even with the same hash
    let second = s.request(k, 3, 111, false).unwrap();
    assert_ne!(first, second);
    // marked as a retry but a different request (another hash): new
    let third = s.request(k, 3, 222, true).unwrap();
    assert_ne!(second, third);
    assert_eq!(s.acts[&3], 3);
    // and the table now holds the latest
    assert_eq!(s.request(k, 3, 222, true).unwrap(), third);
    assert_eq!(s.acts[&3], 3);
}

#[test]
fn a_retry_of_a_request_still_being_served_waits_for_its_one_reply() {
    let mut s = Toy::new(POOL);
    let k = s.connect(ROOT);
    assert_eq!(
        s.conns
            .begin_request(&mut s.accounts, &mut svc::Always, k, 9, 1, false)
            .unwrap(),
        Begin::New
    );
    // no reply yet: the retry is told to wait (nothing is sent, nothing is done)
    assert_eq!(
        s.conns
            .begin_request(&mut s.accounts, &mut svc::Always, k, 9, 1, true)
            .unwrap(),
        Begin::InFlight
    );
    s.conns
        .record_outcome(&mut s.accounts, k, 9, &[1, 2, 3])
        .unwrap();
    assert_eq!(
        s.conns
            .begin_request(&mut s.accounts, &mut svc::Always, k, 9, 1, true)
            .unwrap(),
        Begin::Replay(vec![1, 2, 3])
    );
}

#[test]
fn the_table_is_bounded_and_forgets_the_oldest() {
    let mut s = Toy::new(POOL);
    let k = s.connect(ROOT);
    let n = MAX_IDS as u32;
    let mut first = Vec::new();
    for id in 1..=n + 1 {
        first.push(s.request(k, id, id as u64, false).unwrap());
    }
    assert_eq!(s.conns.ids_held(k).unwrap().0, MAX_IDS);
    // the newest MAX_IDS are remembered ...
    for id in 2..=n + 1 {
        assert_eq!(
            s.request(k, id, id as u64, true).unwrap(),
            first[id as usize - 1]
        );
        assert_eq!(s.acts[&id], 1, "id {id}");
    }
    // ... the oldest is not: its retry is acted on again (the bound the reference states)
    let again = s.request(k, 1, 1, true).unwrap();
    assert_ne!(again, first[0]);
    assert_eq!(s.acts[&1], 2);
}

#[test]
fn outcomes_are_charged_to_the_account_and_released() {
    let mut s = Toy::new(POOL);
    let acct = s.accounts.open(&mut svc::Always, ROOT, POOL).unwrap();
    let k = s.connect(acct);
    assert_eq!(s.accounts.usage(acct).unwrap().1, 0);
    for id in 1..=3u32 {
        s.request(k, id, id as u64, false).unwrap();
    }
    let per = ENTRY_BYTES + RESERVE;
    assert_eq!(s.conns.ids_held(k).unwrap(), (3, 3 * per));
    assert_eq!(s.accounts.usage(acct).unwrap().1, 3 * per, "the account");
    assert_eq!(
        s.accounts.usage(ROOT).unwrap().1,
        3 * per + svc::ACCOUNT_BYTES,
        "and the pool above (with the account's own record)"
    );
    // the ones the table forgets are credited
    for id in 4..=(MAX_IDS as u32 + 3) {
        s.request(k, id, id as u64, false).unwrap();
    }
    assert_eq!(
        s.accounts.usage(acct).unwrap().1,
        MAX_IDS as u32 * per,
        "bounded by the table"
    );
    // a connection that ends gives everything back
    s.conns.remove(&mut s.accounts, k);
    assert_eq!(s.accounts.usage(acct).unwrap().1, 0);
    assert_eq!(s.accounts.usage(ROOT).unwrap().1, svc::ACCOUNT_BYTES);
}

#[test]
fn an_account_with_no_room_makes_room_from_its_oldest_outcome_then_refuses() {
    // room for exactly two outcomes
    let per = ENTRY_BYTES + RESERVE;
    let tight = Limits {
        held_bytes: 2 * per,
        ..POOL
    };
    let mut s = Toy::new(POOL);
    let acct = s.accounts.open(&mut svc::Always, ROOT, tight).unwrap();
    let k = s.connect(acct);
    let r1 = s.request(k, 1, 1, false).unwrap();
    s.request(k, 2, 2, false).unwrap();
    s.request(k, 3, 3, false).unwrap(); // makes room by forgetting id 1
    assert_eq!(s.accounts.usage(acct).unwrap().1, 2 * per);
    let again = s.request(k, 1, 1, true).unwrap();
    assert_ne!(again, r1, "the oldest was forgotten for room");
    // an account that cannot hold even one entry refuses the request before the server acts: nothing is done, nothing is charged
    let mut s = Toy::new(POOL);
    let acct = s
        .accounts
        .open(
            &mut svc::Always,
            ROOT,
            Limits {
                held_bytes: ENTRY_BYTES,
                ..POOL
            },
        )
        .unwrap();
    let k = s.connect(acct);
    assert_eq!(
        s.conns
            .begin_request(&mut s.accounts, &mut svc::Always, k, 1, 1, false)
            .unwrap(),
        Begin::Quota
    );
    assert!(s.request(k, 2, 2, false).is_none());
    assert!(s.acts.is_empty(), "the server did not act");
    assert_eq!(s.accounts.usage(acct).unwrap().1, 0);
    assert_eq!(s.conns.ids_held(k).unwrap(), (0, 0));
    // requests being served are never forgotten for room: with two pending, a third is refused
    let mut s = Toy::new(POOL);
    let acct = s
        .accounts
        .open(
            &mut svc::Always,
            ROOT,
            Limits {
                held_bytes: 2 * per,
                ..POOL
            },
        )
        .unwrap();
    let k = s.connect(acct);
    for id in 1..=2 {
        assert_eq!(
            s.conns
                .begin_request(&mut s.accounts, &mut svc::Always, k, id, 1, false)
                .unwrap(),
            Begin::New
        );
    }
    assert_eq!(
        s.conns
            .begin_request(&mut s.accounts, &mut svc::Always, k, 3, 1, false)
            .unwrap(),
        Begin::Quota
    );
}

#[test]
fn a_reply_larger_than_the_reserve_is_charged_the_rest_or_the_entry_is_lost_without_ending_anything(
) {
    let mut s = Toy::new(POOL);
    let k = s.connect(ROOT);
    let big = vec![7u8; 1000];
    s.conns
        .begin_request(&mut s.accounts, &mut svc::Always, k, 1, 1, false)
        .unwrap();
    s.conns.record_outcome(&mut s.accounts, k, 1, &big).unwrap();
    assert_eq!(
        s.conns.ids_held(k).unwrap(),
        (1, ENTRY_BYTES + 1000),
        "the reserve and the rest"
    );
    assert_eq!(
        s.conns
            .begin_request(&mut s.accounts, &mut svc::Always, k, 1, 1, true)
            .unwrap(),
        Begin::Replay(big)
    );
    // no room for the rest: the reply is sent regardless (record does not fail), the entry is Lost, and a retry says so
    let mut s = Toy::new(POOL);
    let acct = s
        .accounts
        .open(
            &mut svc::Always,
            ROOT,
            Limits {
                held_bytes: ENTRY_BYTES + RESERVE,
                ..POOL
            },
        )
        .unwrap();
    let k = s.connect(acct);
    s.conns
        .begin_request(&mut s.accounts, &mut svc::Always, k, 1, 1, false)
        .unwrap();
    s.conns
        .record_outcome(&mut s.accounts, k, 1, &[0; 1000])
        .unwrap();
    assert_eq!(
        s.conns
            .begin_request(&mut s.accounts, &mut svc::Always, k, 1, 1, true)
            .unwrap(),
        Begin::Lost
    );
    assert_eq!(s.accounts.usage(acct).unwrap().1, ENTRY_BYTES + RESERVE);
}

#[test]
fn a_reply_with_no_pending_entry_is_ignored_and_a_large_one_is_not_kept() {
    let mut s = Toy::new(POOL);
    let k = s.connect(ROOT);
    // a reply to a request that needed no id
    s.conns
        .record_outcome(&mut s.accounts, k, 5, &[1, 2])
        .unwrap();
    assert_eq!(s.conns.ids_held(k).unwrap(), (0, 0));
    // a reply above the cap is not remembered (the entry is Lost, and holds only its reserve)
    s.conns
        .begin_request(&mut s.accounts, &mut svc::Always, k, 6, 6, false)
        .unwrap();
    s.conns
        .record_outcome(&mut s.accounts, k, 6, &vec![0; MAX_OUTCOME + 1])
        .unwrap();
    assert_eq!(s.conns.ids_held(k).unwrap(), (1, ENTRY_BYTES + RESERVE));
    assert_eq!(
        s.conns
            .begin_request(&mut s.accounts, &mut svc::Always, k, 6, 6, true)
            .unwrap(),
        Begin::Lost
    );
}

/// QDEF2: a request that needs an id is admitted only if the heap can grow by the entry; a refusal changes nothing (nothing is charged,
/// nothing is remembered) and is `NoMemory`.
#[test]
fn a_request_the_heap_cannot_take_is_refused_and_changes_nothing() {
    let mut s = Toy::new(POOL);
    let k = s.connect(ROOT);
    let before = (s.accounts.usage(ROOT).unwrap(), s.conns.ids_held(k));
    assert_eq!(
        s.conns
            .begin_request(&mut s.accounts, &mut svc::Budget::new(0), k, 1, 1, false),
        Some(Begin::NoMemory)
    );
    assert_eq!(
        (s.accounts.usage(ROOT).unwrap(), s.conns.ids_held(k)),
        before
    );
    // with room it is admitted as before
    assert_eq!(
        s.conns.begin_request(
            &mut s.accounts,
            &mut svc::Budget::new(1 << 20),
            k,
            1,
            1,
            false
        ),
        Some(Begin::New)
    );
}
