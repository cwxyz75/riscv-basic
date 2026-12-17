//! The connection table against QDEF2's rules: reaping asks for one account's subtree (never every connection), the child links of the
//! accounts survive any order of closes, and what admitting a connection or an account costs the heap is within the figure the server
//! asks its heap for first (`conn_bytes`, `ACCOUNT_BYTES`).
use svc::{
    conn_bytes, split_bytes, AccountId, Accounts, Always, ConnTable, Limits, Room, ACCOUNT_BYTES,
    ROOT,
};

#[test]
fn reap_walks_only_the_full_accounts_subtree() {
    let mut steps = vec![];
    for others in [10usize, 10_000] {
        let mut acc = Accounts::new(Limits::NONE);
        let mut t: ConnTable<()> = ConnTable::new();
        let top = acc
            .open(
                &mut Always,
                ROOT,
                Limits {
                    conns: 4,
                    ..Limits::NONE
                },
            )
            .unwrap();
        // (one of the four is in an account below it)
        let below = acc.open(&mut Always, top, Limits::NONE).unwrap();
        let mut mine = vec![];
        for i in 0..4 {
            let a = if i == 0 { below } else { top };
            mine.push(t.insert(&mut acc, &mut Always, a, ()).unwrap());
        }
        // ten and then ten thousand connections of other accounts, one account each, beside it
        for _ in 0..others {
            let o = acc.open(&mut Always, ROOT, Limits::NONE).unwrap();
            t.insert(&mut acc, &mut Always, o, ()).unwrap();
        }
        assert_eq!(acc.full_for_conn(below), Some(top));
        let before = acc.steps();
        let mut got = t.keys_within(&acc, top);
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
        let mut acc = Accounts::new(Limits::NONE);
        let parent = acc.open(&mut Always, ROOT, Limits::NONE).unwrap();
        // 50 children, some with a child of their own (the subtree is more than a list)
        let mut living: Vec<AccountId> = vec![parent];
        let mut kids: Vec<AccountId> = vec![];
        for i in 0..50 {
            let c = acc.open(&mut Always, parent, Limits::NONE).unwrap();
            kids.push(c);
            living.push(c);
            if i % 3 == 0 {
                living.push(acc.open(&mut Always, c, Limits::NONE).unwrap());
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

fn allocated<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let before = BYTES.with(|b| b.get());
    let r = f();
    (r, BYTES.with(|b| b.get()) - before)
}

#[test]
fn what_a_connection_costs_is_within_conn_bytes() {
    let mut acc = Accounts::new(Limits::NONE);
    let mut t: ConnTable<[u64; 12]> = ConnTable::new();
    let (_, bytes) = allocated(|| t.insert(&mut acc, &mut Always, ROOT, [0; 12]).unwrap());
    assert!(bytes > 0);
    assert!(
        bytes <= conn_bytes::<[u64; 12]>(),
        "{bytes} > {}",
        conn_bytes::<[u64; 12]>()
    );
    // two thousand more: the bytes of all of them are within their figures (a node splits now and then, and a lone insert may
    // allocate a chain of nodes up the tree, which the runtime's admission slack covers)
    let (mut total, mut worst) = (bytes, bytes);
    for _ in 0..2000 {
        let (_, b) = allocated(|| t.insert(&mut acc, &mut Always, ROOT, [0; 12]).unwrap());
        total += b;
        worst = worst.max(b);
    }
    assert!(total <= 2001 * conn_bytes::<[u64; 12]>(), "{total}");
    assert!(worst <= 8 * conn_bytes::<[u64; 12]>(), "{worst}");
}

#[test]
fn an_account_record_is_within_account_bytes_and_a_multiple_of_64() {
    assert_eq!(ACCOUNT_BYTES % 64, 0);
    let mut acc = Accounts::new(Limits::NONE);
    // ten thousand siblings: the heap holds no more than they are charged for, in all and at every step of the way
    let live0 = LIVE.with(|b| b.get());
    let mut ids = vec![];
    for i in 1..=10_000isize {
        ids.push(acc.open(&mut Always, ROOT, Limits::NONE).unwrap());
        let held = LIVE.with(|b| b.get()) - live0;
        assert!(
            held <= i * ACCOUNT_BYTES as isize,
            "{held} bytes for {i} accounts"
        );
    }
}

/// SV1: nothing outlives its account. A thousand accounts made and closed in any order leave the heap where it was: no high-water mark
/// of records (the records were once a vector that did not shrink).
#[test]
fn closed_accounts_give_their_records_back_to_the_heap() {
    let mut acc = Accounts::new(Limits::NONE);
    // (one account of each kind first: the root's own bookkeeping, nothing else, may be left)
    let live0 = LIVE.with(|b| b.get());
    let mut x = 12345u64;
    for round in 0..3 {
        let mut ids: Vec<AccountId> = (0..20_000)
            .map(|_| acc.open(&mut Always, ROOT, Limits::NONE).unwrap())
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
            after.abs() < 512,
            "round {round}: {after} bytes left after closing them all"
        );
        assert_eq!(acc.count(), 1);
    }
}

/// What an insert allocates is within what it asked its heap for (QDEF2 review, finding 6; D20). The runtime probes the heap for
/// `split_bytes(len, conn_bytes)` before it admits, with no slack beyond it, and `BTreeMap` cannot report a refused allocation, so the
/// ask must cover the worst insert: a tree of `n` entries is at least half full below the root, its height is at most `ceil(log6 n) + 1`,
/// and one insert splits at most one node per level and adds a root. The test records the ask of every insert and holds what the
/// allocator saw within it, over a hundred thousand inserts.
struct Asked(usize);

impl Room for Asked {
    fn room(&mut self, bytes: usize) -> bool {
        self.0 += bytes;
        true
    }
}

#[test]
fn an_admissions_allocation_is_within_what_it_asked_for() {
    let mut acc = Accounts::new(Limits::NONE);
    let mut t: ConnTable<[u64; 12]> = ConnTable::new();
    let mut room = Asked(0);
    for i in 0..100_000u64 {
        room.0 = 0;
        let (_, b) = allocated(|| t.insert(&mut acc, &mut room, ROOT, [0; 12]).unwrap());
        assert!(b <= room.0, "insert {i}: {b} allocated, {} asked", room.0);
    }
    // (and the ask is the record and the chain: it grows with the count, by the height, and is a few nodes for a small table)
    // (the ask is the chain's nodes, the leaves of them the smaller blocks: at most what `split_bytes` bounds)
    assert!(room.0 <= split_bytes(100_000 - 1, conn_bytes::<[u64; 12]>()));
    assert!(split_bytes(0, conn_bytes::<[u64; 12]>()) <= 3 * conn_bytes::<[u64; 12]>());
    // the same for an account's record
    let mut acc = Accounts::new(Limits::NONE);
    let mut room = Asked(0);
    for i in 0..50_000u64 {
        room.0 = 0;
        let (r, b) = allocated(|| acc.open(&mut room, ROOT, Limits::NONE));
        r.unwrap();
        assert!(b <= room.0, "account {i}: {b} allocated, {} asked", room.0);
    }
}

/// The ask to hear a held reply delivered is a flag in the connection: made only while a reply is held, once, and taken back exactly once.
#[test]
fn the_ask_to_hear_a_delivery_is_a_flag_made_only_while_a_reply_is_held() {
    let mut acc = Accounts::new(Limits::NONE);
    let mut t: ConnTable<()> = ConnTable::new();
    let k = t.insert(&mut acc, &mut Always, ROOT, ()).unwrap();
    assert!(!t.watch_unheld(k), "nothing is held");
    t.hold(&mut acc, &mut Always, k, vec![1, 2], None, 0)
        .unwrap();
    assert!(t.watch_unheld(k));
    assert!(!t.watch_unheld(k), "once");
    assert!(t.take_watch(k));
    assert!(!t.take_watch(k), "taken back once");
    assert!(!t.take_watch(k + 1), "no such connection");
}
