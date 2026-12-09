//! A slot pool made for one hart and sized later for the machine's (`SlotPool::size_for`, MLK3's fix): the kernel's families' table is made at boot,
//! before the device tree's hart count is known, and until it is sized a hart past the first takes and gives through the shared list's lock on
//! every call (the lock census showed `SLOTLIST` on every path that made or ended a family). Not a model: plain threads of control, one at a time.
#![cfg(not(any(loom, shuttle)))]
use klock::slotpool::{Links, PoolConfig, SlotPool, NIL};
use klock::{Class, Machine};
use std::cell::Cell;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

struct M;
thread_local!(static ME: Cell<usize> = const { Cell::new(0) });
/// Takes of the shared list's lock outside a refill or a drain, counted by the machine's hook.
static LIST_TAKES: AtomicUsize = AtomicUsize::new(0);
thread_local!(static IN_BATCH: Cell<bool> = const { Cell::new(false) });
impl Machine for M {
    fn irq_save() -> bool {
        true
    }
    fn irq_restore(_: bool) {}
    fn hart() -> usize {
        ME.with(|m| m.get())
    }
    fn relax() {}
    fn acquired(c: Class, _: u32) {
        if c == Class::SlotList && !IN_BATCH.with(|b| b.get()) {
            LIST_TAKES.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn released(_: Class, _: u32) {}
    fn refill_begin() {
        IN_BATCH.with(|b| b.set(true));
    }
    fn refill_end() {
        IN_BATCH.with(|b| b.set(false));
    }
}

struct Lk(Vec<AtomicU32>);
impl Links for Lk {
    fn next(&self, i: u32) -> u32 {
        self.0[i as usize].load(Ordering::Relaxed)
    }
    fn set_next(&self, i: u32, next: u32) {
        self.0[i as usize].store(next, Ordering::Relaxed)
    }
}

fn cfg() -> PoolConfig {
    PoolConfig {
        cache: 8,
        batch: 4,
        chunk: 64,
    }
}

/// Take `n` slots on `hart` and give them all back.
fn churn(pool: &SlotPool<M>, links: &Lk, hart: usize, n: usize) {
    ME.with(|m| m.set(hart));
    let got: Vec<u32> = (0..n)
        .map(|_| pool.take(links, |_| Ok(())).expect("a slot"))
        .collect();
    for i in got {
        pool.give(links, i);
    }
}

#[test]
fn a_pool_sized_after_it_was_made_gives_every_hart_a_cache() {
    let links = Lk((0..64).map(|_| AtomicU32::new(NIL)).collect());
    let mut pool = SlotPool::<M>::new(1, cfg());
    ME.with(|m| m.set(0));
    let first = pool.take(&links, |_| Ok(())).expect("a slot");
    pool.give(&links, first);
    assert_eq!(pool.harts(), 1);
    // (the control: a hart the pool has no cache for goes through the list's lock for each take and give)
    LIST_TAKES.store(0, Ordering::Relaxed);
    ME.with(|m| m.set(2));
    let s = pool.take(&links, |_| Ok(())).expect("a slot");
    pool.give(&links, s);
    assert!(
        LIST_TAKES.load(Ordering::Relaxed) >= 2,
        "a hart with no cache takes the list's lock"
    );
    pool.size_for(3);
    assert_eq!(pool.harts(), 3);
    // (the slot cached for hart 0 is still there: sizing keeps the caches)
    ME.with(|m| m.set(0));
    assert_eq!(pool.take(&links, |_| Ok(())), Some(first));
    pool.give(&links, first);
    // (a smaller count changes nothing)
    pool.size_for(2);
    assert_eq!(pool.harts(), 3);
    // the harts past the first now move slots through their caches: the list's lock is taken only by a refill or a drain
    LIST_TAKES.store(0, Ordering::Relaxed);
    for hart in 0..3 {
        churn(&pool, &links, hart, 20);
    }
    assert_eq!(
        LIST_TAKES.load(Ordering::Relaxed),
        0,
        "a take or a give outside a refill or a drain took the list's lock"
    );
}
