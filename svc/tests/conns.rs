//! The connection table against QDEF2's rules: reaping asks for one account's subtree (never every connection), the child links of the
//! accounts survive any order of closes, and what admitting a connection or an account costs the heap is within the figure the server
//! asks its heap for first (`conn_bytes`, `ACCOUNT_BYTES`).
use svc::{conn_bytes, AccountId, Accounts, Always, ConnTable, Limits, ACCOUNT_BYTES, ROOT};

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

/// The page-count bound of an admission (QDEF2 review, finding 6). The runtime asks its heap for one block of `conn_bytes + SLACK` before
/// it admits (`rt::service::HeapRoom`, `SLACK = 2 * proto::file::MAX_MESSAGE`); a success leaves a free run of that many bytes in a chunk,
/// from which every span the insert needs is cut. What the insert needs, at most: a B-tree of `n` entries is at least half full below the
/// root (a node has 5 to 11 entries, so 6 to 12 edges), so its height is at most `ceil(log6 n) + 1`, and one insert splits at most one node per
/// level and adds a root: `height + 1` new nodes in each of the three structures of `conn_bytes`, each no larger than the node it counts.
/// The test holds that product within the slack, for the connection counts a heap can hold (a connection costs more than 64 bytes, so a 4 GiB
/// heap holds under 2^26), and holds the measured worst insert within it.
const SLACK: usize = 2 * 33 * 1024;

fn height_bound(n: u64) -> usize {
    let mut h = 1;
    let mut reach = 6u64;
    while reach < n {
        reach *= 6;
        h += 1;
    }
    h + 1
}

#[test]
fn an_admissions_split_chain_is_within_the_probes_slack() {
    for n in [1u64, 100, 10_000, 1 << 20, 1 << 26] {
        let chain = (height_bound(n) + 1) * conn_bytes::<[u64; 12]>();
        assert!(
            chain <= SLACK + conn_bytes::<[u64; 12]>(),
            "n = {n}: {chain}"
        );
        let big = (height_bound(n) + 1) * conn_bytes::<[u64; 40]>();
        assert!(
            big <= SLACK + conn_bytes::<[u64; 40]>(),
            "n = {n}: {big} (a 320-byte state)"
        );
    }
    // and what the allocator saw, over a hundred thousand inserts, never exceeded the chain's bound for that count
    let mut acc = Accounts::new(Limits::NONE);
    let mut t: ConnTable<[u64; 12]> = ConnTable::new();
    for i in 0..100_000u64 {
        let (_, b) = allocated(|| t.insert(&mut acc, &mut Always, ROOT, [0; 12]).unwrap());
        assert!(
            b <= (height_bound(i + 1) + 1) * conn_bytes::<[u64; 12]>(),
            "insert {i}: {b}"
        );
    }
}
