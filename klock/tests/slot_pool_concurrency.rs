//! The pool of free object slots under loom and shuttle (OSP5, OD316): model harts take slots (from their caches, refilled from the shared list, or
//! from a chunk grown now), free them through the epoch, reclaim them into their caches (which drain to the list), and read a slot pinned, against a
//! reference allocator. Checked: no slot is handed out twice; none is lost (at the end every slot made is in a cache, on the list or held, exactly
//! once); and a slot freed through the epoch is never handed out again while a pinned reader that saw its old object can still reach it (the reader
//! pins, reads the slot's published word and its stamp, and finds the stamp unchanged before it unpins). Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p klock --release --test slot_pool_concurrency --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test slot_pool_concurrency --target-dir target/shuttle
//! and, for each negative control (each must FAIL; `make os-models-loom`, `make os-models-shuttle`):
//!   --features fault-slot-reuse-no-epoch   a freed slot goes straight back to its hart's cache, not through the epoch
//!   --features fault-slot-list-unlocked    a refill reads the shared list under one take of its lock and cuts it under a second
//!   --features fault-slot-drain-unlocked   a drain reads the list's head under one take of its lock and links its batch in under a second
//!
//! The pool is `klock::slotpool::SlotPool` itself, with the kernel's code and small sizes (a cache of 2, batches of 1, chunks of 2 or 4), so that a
//! few steps refill, drain and grow. The links are the model's own atomics, read `Relaxed`: the order comes from the list's lock.
#![cfg(any(loom, shuttle))]
use kcore::sync::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use klock::epoch::{Config, Domain};
use klock::slotpool::{Links, PoolConfig, SlotPool, NIL};
use klock::{Class, Machine};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

struct M;
#[cfg(loom)]
loom::thread_local!(static ME: std::cell::Cell<usize> = std::cell::Cell::new(usize::MAX));
#[cfg(shuttle)]
shuttle::thread_local!(static ME: std::cell::Cell<usize> = std::cell::Cell::new(usize::MAX));
impl Machine for M {
    fn irq_save() -> bool {
        true
    }
    fn irq_restore(_: bool) {}
    fn hart() -> usize {
        ME.with(|m| m.get())
    }
    fn relax() {
        thread::yield_now();
    }
    fn acquired(_: Class, _: u32) {}
    fn released(_: Class, _: u32) {}
}

fn be(hart: usize) {
    ME.with(|m| m.set(hart));
}

/// The model's harts (each a thread, or the main thread acting as one).
const HARTS: usize = 3;
/// The most slots the model's table may hold (the loom models'; the churn's is twice it).
const MAX: usize = 8;

struct Lk(Vec<AtomicU32>);
impl Links for Lk {
    fn next(&self, i: u32) -> u32 {
        self.0[i as usize].load(Ordering::Relaxed)
    }
    fn set_next(&self, i: u32, next: u32) {
        self.0[i as usize].store(next, Ordering::Relaxed)
    }
}

struct World {
    pool: SlotPool<M>,
    domain: Domain<M, u32>,
    links: Lk,
    chunk: usize,
    /// The most slots the table may hold.
    max: usize,
    /// The reference allocator: set while a hart holds the slot.
    held: Vec<AtomicBool>,
    /// The slot's published word: its generation times two, plus one while it holds an object.
    word: Vec<AtomicU64>,
    /// What the object in the slot wrote when it was made (unique per object).
    stamp: Vec<AtomicU64>,
    /// The slot the reader looks at (NIL: none yet).
    target: AtomicU32,
}

fn world(chunk: usize, max: usize) -> Arc<World> {
    Arc::new(World {
        pool: SlotPool::new(
            HARTS,
            PoolConfig {
                cache: 2,
                batch: 1,
                chunk,
            },
        ),
        domain: Domain::new(
            HARTS,
            Config {
                bag_cap: 4,
                trigger: 4,
            },
        ),
        links: Lk((0..max).map(|_| AtomicU32::new(NIL)).collect()),
        chunk,
        max,
        held: (0..max).map(|_| AtomicBool::new(false)).collect(),
        word: (0..max).map(|_| AtomicU64::new(0)).collect(),
        stamp: (0..max).map(|_| AtomicU64::new(0)).collect(),
        target: AtomicU32::new(NIL),
    })
}

/// Take a slot and make an object in it (stamp, then publish live).
fn alloc(w: &World, tag: u64) -> u32 {
    let (chunk, max) = (w.chunk, w.max);
    let i = w
        .pool
        .take(&w.links, |n| {
            if (n + 1) * chunk <= max {
                Ok(())
            } else {
                Err(kcore::fmap::NoMem)
            }
        })
        .expect("the model's table has room");
    assert!(
        !w.held[i as usize].swap(true, Ordering::AcqRel),
        "slot {i} handed out twice"
    );
    w.stamp[i as usize].store(tag, Ordering::Relaxed);
    let old = w.word[i as usize].load(Ordering::Relaxed);
    w.word[i as usize].store(old | 1, Ordering::Release);
    i
}

/// Destroy the object in slot `i` (its generation moves on, not live) and retire the slot through the epoch.
fn free(w: &World, i: u32) {
    let old = w.word[i as usize].load(Ordering::Relaxed);
    w.word[i as usize].store((old | 1) + 1, Ordering::Release);
    w.held[i as usize].store(false, Ordering::Release);
    w.pool.retire(&w.links, i, |i| match w.domain.retire(i) {
        Ok(_) => true,
        Err(_) => panic!("the model's bag is full"),
    });
}

/// Give back a slot that was never published (a create that gave up): no epoch.
fn give_unused(w: &World, i: u32) {
    w.held[i as usize].store(false, Ordering::Release);
    w.pool.give(&w.links, i);
}

/// A safe point: what the epoch says is due goes to this hart's cache.
fn reclaim(w: &World) {
    w.domain.reclaim(|i| w.pool.give(&w.links, i));
}

/// A pinned reader of the target slot: an object it saw live keeps its stamp until the section ends.
fn read(w: &World) {
    let _pin = w.domain.pin();
    let r = w.target.load(Ordering::Acquire);
    if r == NIL {
        return;
    }
    let word = w.word[r as usize].load(Ordering::Acquire);
    if word & 1 == 1 {
        let s1 = w.stamp[r as usize].load(Ordering::Relaxed);
        thread::yield_now();
        let s2 = w.stamp[r as usize].load(Ordering::Relaxed);
        assert_eq!(
            s1, s2,
            "slot {r} was handed out again while a pinned reader that saw its object could reach it"
        );
    }
}

/// The end: every hart's bag reclaimed (no one is pinned now), then every slot made is in a cache, on the list or held, exactly once.
fn account(mut w: Arc<World>, still_held: &[u32]) {
    for h in 0..HARTS {
        be(h);
        w.domain.advance();
        w.domain.advance();
        reclaim(&w);
    }
    be(usize::MAX);
    let w = Arc::get_mut(&mut w).expect("the harts are gone");
    let made = w.pool.chunks() * w.chunk;
    let mut seen = w.pool.free_slots(&w.links);
    seen.extend_from_slice(still_held);
    seen.sort_unstable();
    let want: Vec<u32> = (0..made as u32).collect();
    assert_eq!(
        seen, want,
        "every slot made is free or held, exactly once (made {made})"
    );
}

/// The epoch: hart 0 makes an object, shows it to the reader, frees it, reclaims and makes another (a reuse of the first slot is legal only once
/// the reader cannot hold it); hart 1 reads it pinned; hart 2 takes and frees on its own (its refills and the growth race hart 0's).
fn epoch_model() {
    let w = world(2, MAX);
    let writer = {
        let w = w.clone();
        thread::spawn(move || {
            be(0);
            let x = alloc(&w, 1);
            w.target.store(x, Ordering::Release);
            free(&w, x);
            reclaim(&w);
            let y = alloc(&w, 2);
            free(&w, y);
        })
    };
    let reader = {
        let w = w.clone();
        thread::spawn(move || {
            be(1);
            read(&w);
        })
    };
    let other = {
        let w = w.clone();
        thread::spawn(move || {
            be(2);
            let a = alloc(&w, 3);
            free(&w, a);
        })
    };
    writer.join().unwrap();
    reader.join().unwrap();
    other.join().unwrap();
    account(w, &[]);
}

/// The list: two harts refill from one list (a chunk of 4: the grower keeps slot 0, the list has 1 to 3) and grow when it runs dry. No epoch (the
/// slots are never published). Neither hart drains here (each hart's cache holds 0, 1 and 1 slots at its gives, below the cache of 2): the drains
/// racing a refill are [`drain_model`]'s.
fn list_model() {
    let w = world(4, MAX);
    be(2);
    let first = alloc(&w, 9); // (hart 2 grows chunk 0 and holds slot 0 to the end)
    let hs: Vec<_> = [(0usize, 10u64), (1, 20)]
        .into_iter()
        .map(|(hart, tag)| {
            let w = w.clone();
            thread::spawn(move || {
                be(hart);
                let a = alloc(&w, tag);
                let b = alloc(&w, tag + 1);
                give_unused(&w, a);
                give_unused(&w, b);
                let c = alloc(&w, tag + 2);
                give_unused(&w, c);
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    account(w, &[first]);
}

/// A drain racing a refill: hart 0 takes three slots (each refill moves one: a chunk of 8, the grower keeps slot 0, the list has 1 to 7) and gives
/// them back, so its third give finds its cache full (2) and drains its oldest slot to the list; hart 1, its cache empty, refills from the same list
/// meanwhile and gives its slot back. Checked as the others, and that the drain happened (`SlotPool::drains`). No epoch.
fn drain_model() {
    let w = world(8, MAX);
    be(2);
    let first = alloc(&w, 9); // (hart 2 grows chunk 0 and holds slot 0 to the end)
    let giver = {
        let w = w.clone();
        thread::spawn(move || {
            be(0);
            let got = [alloc(&w, 10), alloc(&w, 11), alloc(&w, 12)];
            for i in got {
                give_unused(&w, i);
            }
        })
    };
    let refiller = {
        let w = w.clone();
        thread::spawn(move || {
            be(1);
            let a = alloc(&w, 20);
            give_unused(&w, a);
        })
    };
    giver.join().unwrap();
    refiller.join().unwrap();
    assert!(w.pool.drains() >= 1, "hart 0's third give drained");
    assert_eq!(
        w.pool.chunks(),
        1,
        "the list never ran dry: no second chunk"
    );
    account(w, &[first]);
}

/// Everything at once (shuttle only: loom's state space for it is large): three harts take, free through the epoch, read pinned, reclaim, and
/// grow, with caches that drain.
#[cfg(shuttle)]
fn churn_model() {
    let w = world(2, 2 * MAX);
    let hs: Vec<_> = (0..HARTS)
        .map(|hart| {
            let w = w.clone();
            thread::spawn(move || {
                be(hart);
                let tag = (hart as u64 + 1) * 100;
                let a = alloc(&w, tag);
                if hart == 0 {
                    w.target.store(a, Ordering::Release);
                }
                read(&w);
                let b = alloc(&w, tag + 1);
                free(&w, a);
                reclaim(&w);
                read(&w);
                let c = alloc(&w, tag + 2);
                free(&w, b);
                free(&w, c);
                reclaim(&w);
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    account(w, &[]);
}

fn explore(f: fn()) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(2);
        b.check(f);
    }
    #[cfg(shuttle)]
    {
        shuttle::check_pct(f, 5000, 3);
        shuttle::check_random(f, 5000);
    }
}

#[test]
fn a_freed_slot_is_not_reused_under_a_pinned_reader() {
    explore(epoch_model);
}

#[test]
fn refills_drains_and_growth_never_lose_or_double_a_slot() {
    explore(list_model);
}

#[test]
fn a_drain_racing_a_refill_never_loses_or_doubles_a_slot() {
    explore(drain_model);
}

#[cfg(shuttle)]
#[test]
fn harts_churning_through_the_pool_and_the_epoch() {
    explore(churn_model);
}
