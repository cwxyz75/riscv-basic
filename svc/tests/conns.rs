//! The connection table against QDEF2's rules: reaping asks for one account's subtree (never every connection), the child links of the
//! accounts survive any order of closes, and what admitting a connection or an account holds of the heap is within the figure it is charged
//! (`conn_bytes`, `ACCOUNT_BYTES`).
use svc::{conn_bytes, AccountId, Accounts, ConnTable, Limits, ACCOUNT_BYTES, ROOT};

#[test]
fn reap_walks_only_the_full_accounts_subtree() {
    let mut steps = vec![];
    for others in [10usize, 10_000] {
        let mut acc = Accounts::new(Limits::NONE).unwrap();
        let mut t: ConnTable<()> = ConnTable::new();
        let top = acc
            .open(
                ROOT,
                Limits {
                    conns: 4,
                    ..Limits::NONE
                },
            )
            .unwrap();
        // (one of the four is in an account below it)
        let below = acc.open(top, Limits::NONE).unwrap();
        let mut mine = vec![];
        for i in 0..4 {
            let a = if i == 0 { below } else { top };
            mine.push(t.insert(&mut acc, a, ()).unwrap());
        }
        // ten and then ten thousand connections of other accounts, one account each, beside it
        for _ in 0..others {
            let o = acc.open(ROOT, Limits::NONE).unwrap();
            t.insert(&mut acc, o, ()).unwrap();
        }
        assert_eq!(acc.full_for_conn(below), Some(top));
        let before = acc.steps();
        let mut got: Vec<u64> = t.keys_within(&acc, top).collect();
        got.sort_unstable();
        assert_eq!(got, mine, "the four, and only them");
        steps.push(acc.steps() - before);
    }
    assert_eq!(steps[0], steps[1], "the walk does not grow with the others");
}

/// A small generator (the test needs a seeded order, nothing more).
fn next(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

#[test]
fn child_links_survive_any_close_order() {
    for seed in 1..40u64 {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut acc = Accounts::new(Limits::NONE).unwrap();
        let parent = acc.open(ROOT, Limits::NONE).unwrap();
        // 50 children, some with a child of their own (the subtree is more than a list)
        let mut living: Vec<AccountId> = vec![parent];
        let mut kids: Vec<AccountId> = vec![];
        for i in 0..50 {
            let c = acc.open(parent, Limits::NONE).unwrap();
            kids.push(c);
            living.push(c);
            if i % 3 == 0 {
                living.push(acc.open(c, Limits::NONE).unwrap());
            }
        }
        let mut order = living.clone();
        order.retain(|&a| a != parent);
        // close the grandchildren first where there are any (a close of an account with a child is refused), in a shuffled order
        for i in (1..order.len()).rev() {
            order.swap(i, (next(&mut x) % (i as u64 + 1)) as usize);
        }
        let check = |acc: &Accounts, living: &Vec<AccountId>| {
            let mut got: Vec<_> = acc.subtree(parent).collect();
            let mut want = living.clone();
            got.sort();
            want.sort();
            assert_eq!(got, want, "seed {seed}");
        };
        check(&acc, &living);
        let mut pending = order;
        while !pending.is_empty() {
            let mut left = vec![];
            for a in pending {
                if acc.close(a).is_ok() {
                    living.retain(|&l| l != a);
                    check(&acc, &living);
                } else {
                    left.push(a);
                }
            }
            pending = left;
        }
        assert_eq!(acc.subtree(parent).collect::<Vec<_>>(), vec![parent]);
    }
}

// ---- what the heap is asked for ----

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static BYTES: Cell<usize> = const { Cell::new(0) };
    /// What is allocated now (allocations less frees).
    static LIVE: Cell<isize> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: forwards to the system allocator and only adds to a thread-local counter.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        BYTES.with(|b| b.set(b.get() + l.size()));
        LIVE.with(|b| b.set(b.get() + l.size() as isize));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.with(|b| b.set(b.get() - l.size() as isize));
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        BYTES.with(|b| b.set(b.get() + n));
        LIVE.with(|b| b.set(b.get() + n as isize - l.size() as isize));
        System.realloc(p, l, n)
    }
}

#[global_allocator]
static A: Counting = Counting;

/// What a map holds whatever its size: its first chunk, a spare chunk and the vectors' first blocks (paid with the record that owns the map, as
/// `falloc::fmap` says). A generous bound, for the three maps of a table.
const FIXED: isize = 3 * 4096 * 4;

#[test]
fn what_a_connection_holds_is_within_conn_bytes() {
    let mut acc = Accounts::new(Limits::NONE).unwrap();
    let mut t: ConnTable<[u64; 12]> = ConnTable::new();
    let live0 = LIVE.with(|b| b.get());
    // (the connections the table holds, at every size: the heap holds no more than the fixed part and each connection's charged share)
    let mut n = 0isize;
    for target in [1isize, 2, 10, 100, 2000, 20_000] {
        while n < target {
            t.insert(&mut acc, ROOT, [0; 12]).unwrap();
            n += 1;
        }
        let held = LIVE.with(|b| b.get()) - live0;
        assert!(
            held <= FIXED + n * conn_bytes::<[u64; 12]>() as isize,
            "{held} bytes for {n} connections, charged {} each",
            conn_bytes::<[u64; 12]>()
        );
    }
}

#[test]
fn an_account_record_is_within_account_bytes_and_a_multiple_of_64() {
    assert_eq!(ACCOUNT_BYTES % 64, 0);
    let mut acc = Accounts::new(Limits::NONE).unwrap();
    // ten thousand siblings: the heap holds no more than they are charged for, in all and at every step of the way
    let live0 = LIVE.with(|b| b.get());
    let mut ids = vec![];
    for i in 1..=10_000isize {
        ids.push(acc.open(ROOT, Limits::NONE).unwrap());
        let held = LIVE.with(|b| b.get()) - live0;
        assert!(
            held <= FIXED + i * ACCOUNT_BYTES as isize,
            "{held} bytes for {i} accounts"
        );
    }
}

/// SV1: nothing outlives its account. A thousand accounts made and closed in any order leave the heap where it was: no high-water mark
/// of records (the records were once a vector that did not shrink).
#[test]
fn closed_accounts_give_their_records_back_to_the_heap() {
    let mut acc = Accounts::new(Limits::NONE).unwrap();
    // (one account of each kind first: the root's own bookkeeping, nothing else, may be left)
    let live0 = LIVE.with(|b| b.get());
    let mut x = 12345u64;
    for round in 0..3 {
        let mut ids: Vec<AccountId> = (0..20_000)
            .map(|_| acc.open(ROOT, Limits::NONE).unwrap())
            .collect();
        // a seeded shuffle, so that the closes are in no order they were made in
        for i in (1..ids.len()).rev() {
            ids.swap(i, (next(&mut x) % (i as u64 + 1)) as usize);
        }
        let peak = LIVE.with(|b| b.get()) - live0;
        assert!(
            peak > 20_000 * 100,
            "round {round}: the records are on the heap ({peak})"
        );
        for id in ids {
            acc.close(id).unwrap();
        }
        let after = LIVE.with(|b| b.get()) - live0;
        assert!(
            after.abs() < 4096, // (the one spare chunk the map keeps, and its lists' first blocks)
            "round {round}: {after} bytes left after closing them all"
        );
        assert_eq!(acc.count(), 1);
    }
}

/// The ask to hear a held reply delivered is a flag in the connection: made only while a reply is held, once, and taken back exactly once.
#[test]
fn the_ask_to_hear_a_delivery_is_a_flag_made_only_while_a_reply_is_held() {
    let mut acc = Accounts::new(Limits::NONE).unwrap();
    let mut t: ConnTable<()> = ConnTable::new();
    let k = t.insert(&mut acc, ROOT, ()).unwrap();
    assert!(!t.watch_unheld(k), "nothing is held");
    t.hold(
        &mut acc,
        k,
        falloc::FVec::try_from_slice(&[1, 2]).unwrap(),
        None,
        0,
    )
    .unwrap();
    assert!(t.watch_unheld(k));
    assert!(!t.watch_unheld(k), "once");
    assert!(t.take_watch(k));
    assert!(!t.take_watch(k), "taken back once");
    assert!(!t.take_watch(k + 1), "no such connection");
}

/// The cookies of a channel: what the heap holds for the pending and the answered ones is within what the account is charged (`ENTRY_BYTES + RESERVE` each).
#[test]
fn what_a_cookie_table_holds_is_within_what_it_is_charged() {
    use svc::cookies::{CookieBegin, ENTRY_BYTES, MAX_ANSWERED, RESERVE};
    let mut acc = Accounts::new(Limits::NONE).unwrap();
    let mut t = svc::CookieTable::new();
    let live0 = LIVE.with(|b| b.get());
    let mut n = 0isize;
    for target in [1isize, 2, 10, 100, 2000] {
        while n < target {
            assert_eq!(t.begin(&mut acc, ROOT, n as u32), CookieBegin::New);
            // (every one past the sixteenth that is answered is an answered row: the first sixteen are)
            if (n as usize) < MAX_ANSWERED {
                t.record(&mut acc, ROOT, n as u32, b"notice");
            }
            n += 1;
        }
        let held = LIVE.with(|b| b.get()) - live0;
        assert!(
            held <= FIXED + n * (ENTRY_BYTES + RESERVE) as isize,
            "{held} bytes for {n} cookies, charged {} each",
            ENTRY_BYTES + RESERVE
        );
    }
}
