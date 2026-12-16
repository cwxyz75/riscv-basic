//! The step counts of the descriptor table's searches (LLIM4, OD408), each at two sizes: the lowest free number is a bitmap search (the
//! words read are at most 2 plus one word of `full` for every 4,096 numbers, where the walk it replaces read about half the table), and a
//! claim of a shared description resumes from its hint, reads one count for a full chunk and probes none of its slots.

use fdtable::{claim, Chunks, Table};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::sync::atomic::AtomicUsize;

fn rnd(s: &mut u64, n: u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s % n
}

fn lowest_is_a_bitmap_search(n: usize) {
    let mut t: Table<u32> = Table::new();
    for i in 0..n {
        assert_eq!(t.insert(0, 1 << 22, 0).ok(), Some(i));
    }
    // the reference: the free numbers below `n`, and the end
    let mut free: BTreeSet<usize> = BTreeSet::new();
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let bound = |t: &Table<u32>| 2 + t.len().div_ceil(4096) as u64;
    for round in 0..10_000 {
        let k = rnd(&mut s, n as u64) as usize;
        if !free.contains(&k) {
            assert!(t.take(k).is_some());
            free.insert(k);
        }
        for _ in 0..2 {
            let want = free.iter().next().copied().unwrap_or(t.len());
            let before = t.steps();
            assert_eq!(t.insert(0, 1 << 22, 1).ok(), Some(want), "round {round}");
            assert!(
                t.steps() - before <= bound(&t),
                "{} words",
                t.steps() - before
            );
            free.remove(&want);
        }
        // the last number out and back: the table's end moves by one
        let last = t.len() - 1;
        if t.take(last).is_some() {
            free.insert(last);
            let want = *free.iter().next().unwrap();
            let before = t.steps();
            assert_eq!(t.insert(0, 1 << 22, 1).ok(), Some(want));
            assert!(t.steps() - before <= bound(&t));
            free.remove(&want);
        }
    }
    // F_DUPFD from the middle with everything below the end open: the free number is the end
    let mut t: Table<u32> = Table::new();
    for _ in 0..n {
        t.insert(0, 1 << 22, 0).ok().unwrap();
    }
    let before = t.steps();
    assert_eq!(t.insert(n / 2, 1 << 22, 1).ok(), Some(n));
    assert!(
        t.steps() - before <= bound(&t),
        "F_DUPFD read {} words",
        t.steps() - before
    );
    assert!(t.bits_agree());
}

#[test]
fn lowest_is_a_bitmap_search_at_10_000() {
    lowest_is_a_bitmap_search(10_000);
}

#[test]
fn lowest_is_a_bitmap_search_at_100_000() {
    lowest_is_a_bitmap_search(100_000);
}

const PER: usize = 256;

/// A pool of `chunks` chunks (`made` of them made) with the meters the tests read. Slots are bits; `used` is kept as the real count.
struct Pool {
    chunks: usize,
    made: Cell<usize>,
    taken: RefCell<Vec<[bool; PER]>>,
    used_reads: Cell<u64>,
    tries: Cell<u64>,
    used_reads_by_chunk: RefCell<Vec<u64>>,
    cannot_make: Cell<bool>,
}

impl Pool {
    fn new(chunks: usize, made: usize) -> Pool {
        Pool {
            chunks,
            made: Cell::new(made),
            taken: RefCell::new(vec![[false; PER]; chunks]),
            used_reads: Cell::new(0),
            tries: Cell::new(0),
            used_reads_by_chunk: RefCell::new(vec![0; chunks]),
            cannot_make: Cell::new(false),
        }
    }
    fn fill(&self, c: usize) {
        self.taken.borrow_mut()[c] = [true; PER];
    }
}

impl Chunks for Pool {
    fn per_chunk(&self) -> usize {
        PER
    }
    fn chunks(&self) -> usize {
        self.chunks
    }
    fn made(&self, c: usize) -> bool {
        c < self.made.get()
    }
    fn used(&self, c: usize) -> usize {
        self.used_reads.set(self.used_reads.get() + 1);
        self.used_reads_by_chunk.borrow_mut()[c] += 1;
        self.taken.borrow()[c].iter().filter(|&&b| b).count()
    }
    fn try_in(&self, c: usize) -> Option<usize> {
        self.tries.set(self.tries.get() + 1);
        let mut t = self.taken.borrow_mut();
        let k = t[c].iter().position(|&b| !b)?;
        t[c][k] = true;
        Some(k)
    }
    fn try_slot(&self, i: usize) -> bool {
        self.tries.set(self.tries.get() + 1);
        let mut t = self.taken.borrow_mut();
        let b = &mut t[i / PER][i % PER];
        !std::mem::replace(b, true)
    }
    fn make(&self, c: usize) -> bool {
        if self.cannot_make.get() {
            return false;
        }
        assert_eq!(c, self.made.get(), "chunks are made in order");
        self.made.set(c + 1);
        true
    }
}

#[test]
fn claim_resumes_from_its_hint() {
    for chunks in [100, 1000] {
        let pool = Pool::new(chunks, 0);
        let hint = AtomicUsize::new(0);
        let claims = chunks * PER * 2 / 5;
        for i in 0..claims {
            assert_eq!(claim(&pool, &hint, || None), Some(i));
        }
        assert!(pool.tries.get() <= 2 * claims as u64);
        // a chunk's count is read at most twice a chunk in all (once, when the search moves on to it)
        assert!(
            pool.used_reads_by_chunk.borrow().iter().all(|&r| r <= 2),
            "a count was read more than twice"
        );
    }
}

#[test]
fn a_full_chunk_costs_one_read() {
    for k in [100usize, 1000] {
        // `k` chunks, all made and full, the pool's end reached; "another process" frees a slot of the one before the hint (not on the freed list)
        let pool = Pool::new(k, k);
        for c in 0..k {
            pool.fill(c);
        }
        pool.taken.borrow_mut()[k - 2][17] = false; // (the worst place: the last chunk the wrap reads)
        let hint = AtomicUsize::new(k - 1);
        assert_eq!(claim(&pool, &hint, || None), Some((k - 2) * PER + 17));
        assert_eq!(
            pool.used_reads.get(),
            k as u64 - 1,
            "one read a full chunk, each once"
        );
        assert_eq!(
            pool.tries.get(),
            2,
            "the full hint chunk, then the one slot"
        );
        // with a chunk after the hint not made, it is made and claimed from, and no wrap reads the others
        let pool = Pool::new(k + 1, k);
        for c in 0..k {
            pool.fill(c);
        }
        pool.taken.borrow_mut()[0][17] = false;
        let hint = AtomicUsize::new(k - 1);
        assert_eq!(claim(&pool, &hint, || None), Some(k * PER));
        assert!(pool.used_reads.get() <= 2);
        // a chunk that cannot be made is no reason to fail while a slot is free elsewhere
        let pool = Pool::new(k + 1, k);
        pool.cannot_make.set(true);
        for c in 0..k {
            pool.fill(c);
        }
        pool.taken.borrow_mut()[3][5] = false;
        let hint = AtomicUsize::new(k - 1);
        assert_eq!(claim(&pool, &hint, || None), Some(3 * PER + 5));
        // and a pool that is full is full
        pool.taken.borrow_mut()[3][5] = true;
        assert_eq!(claim(&pool, &hint, || None), None);
    }
}

#[test]
fn a_slot_this_process_freed_is_reused_first() {
    for k in [100usize, 1000] {
        let pool = Pool::new(k, k);
        for c in 0..k {
            pool.fill(c);
        }
        let hint = AtomicUsize::new(k - 1);
        let slot = 3 * PER + 9;
        pool.taken.borrow_mut()[3][9] = false;
        let mut freed = vec![slot];
        let tries = pool.tries.get();
        for _ in 0..10_000 {
            let got = claim(&pool, &hint, || freed.pop()).unwrap();
            assert_eq!(got, slot);
            // released: the bit goes, and the slot is on the list
            pool.taken.borrow_mut()[3][9] = false;
            freed.push(slot);
        }
        assert_eq!(pool.tries.get() - tries, 10_000, "one slot tried a claim");
        assert_eq!(pool.used_reads.get(), 0);
        // a slot another process took meanwhile is passed over for the next
        pool.taken.borrow_mut()[3][9] = true;
        pool.taken.borrow_mut()[5][1] = false;
        let mut freed = vec![5 * PER + 1, slot];
        assert_eq!(claim(&pool, &hint, || freed.pop()), Some(5 * PER + 1));
    }
}
