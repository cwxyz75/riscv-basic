//! The allocator against a reference (LSC1): a simulated machine (`Env`) whose memory exists only where the allocator mapped it,
//! and a reference that knows every live block. Checked on every step: blocks are mapped, aligned and disjoint; the allocator
//! reads and writes no word of a live block, and none outside what it mapped; a block keeps what was written in it; the lock is
//! never held across `map` or `unmap`; and at the end everything has gone back but the one chunk and the one large run kept.

use heapcore::*;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

const BASE: usize = 0x8_0000_0000 + 5 * PAGE;

thread_local!(static LOCKED: Cell<bool> = const { Cell::new(false) });

/// A mapping: its length and the words written in it.
type Region = (usize, HashMap<usize, usize>);

struct Sim {
    central: Mutex<Central>,
    /// The mapped regions: start to (length, the words written).
    regions: Mutex<BTreeMap<usize, Region>>,
    /// The live blocks the allocator may not touch (start to length); empty in the threaded test.
    live: Mutex<BTreeMap<usize, usize>>,
    takes: AtomicUsize,
    maps: AtomicUsize,
    /// The most bytes that may be mapped at once (a job's limit).
    limit: AtomicUsize,
}

impl Sim {
    fn new() -> Sim {
        Sim {
            central: Mutex::new(Central::new()),
            regions: Mutex::new(BTreeMap::new()),
            live: Mutex::new(BTreeMap::new()),
            takes: AtomicUsize::new(0),
            maps: AtomicUsize::new(0),
            limit: AtomicUsize::new(usize::MAX),
        }
    }

    fn mapped_bytes(&self) -> usize {
        self.regions.lock().unwrap().values().map(|r| r.0).sum()
    }

    fn regions(&self) -> Vec<(usize, usize)> {
        let r = self.regions.lock().unwrap();
        r.iter().map(|(&at, r)| (at, r.0)).collect()
    }

    fn is_mapped(&self, addr: usize, len: usize) -> bool {
        let r = self.regions.lock().unwrap();
        r.range(..=addr)
            .next_back()
            .is_some_and(|(&at, r)| addr + len <= at + r.0)
    }

    /// The program's own access to its block (not the allocator's).
    fn poke(&self, addr: usize, v: usize) {
        let mut r = self.regions.lock().unwrap();
        let (&at, region) = r.range_mut(..=addr).next_back().expect("mapped");
        assert!(addr + 8 <= at + region.0, "a store outside what is mapped");
        region.1.insert(addr, v);
    }

    fn peek(&self, addr: usize) -> usize {
        let r = self.regions.lock().unwrap();
        let (&at, region) = r.range(..=addr).next_back().expect("mapped");
        assert!(addr + 8 <= at + region.0, "a load outside what is mapped");
        region.1.get(&addr).copied().unwrap_or(0)
    }

    fn not_live(&self, addr: usize) {
        let live = self.live.lock().unwrap();
        if let Some((&at, &len)) = live.range(..=addr).next_back() {
            assert!(
                addr >= at + len,
                "the allocator touched {addr:#x}, inside the live block {at:#x}+{len}"
            );
        }
    }
}

impl Env for Sim {
    fn locked<R>(&self, f: impl FnOnce(&mut Central) -> R) -> R {
        assert!(!LOCKED.get(), "the lock taken twice");
        self.takes.fetch_add(1, Ordering::Relaxed);
        let mut c = self.central.lock().unwrap();
        LOCKED.set(true);
        let r = f(&mut c);
        LOCKED.set(false);
        r
    }

    fn read(&self, addr: usize) -> usize {
        assert_eq!(addr % 8, 0);
        self.not_live(addr);
        self.peek(addr)
    }

    fn write(&self, addr: usize, v: usize) {
        assert_eq!(addr % 8, 0);
        self.not_live(addr);
        self.poke(addr, v);
    }

    fn map(&self, addr: usize, len: usize) -> bool {
        assert!(!LOCKED.get(), "the lock held across a map");
        assert!(addr.is_multiple_of(PAGE) && len.is_multiple_of(PAGE) && len > 0);
        assert!(
            addr >= BASE && addr + len <= BASE + RANGE,
            "outside the range"
        );
        let mut r = self.regions.lock().unwrap();
        if let Some((&at, region)) = r.range(..addr + len).next_back() {
            assert!(at + region.0 <= addr, "mapped over a mapping");
        }
        if r.values().map(|r| r.0).sum::<usize>() + len > self.limit.load(Ordering::Relaxed) {
            return false;
        }
        self.maps.fetch_add(1, Ordering::Relaxed);
        r.insert(addr, (len, HashMap::new()));
        true
    }

    fn unmap(&self, addr: usize, len: usize) -> bool {
        assert!(!LOCKED.get(), "the lock held across an unmap");
        let mut r = self.regions.lock().unwrap();
        let region = r.remove(&addr).expect("unmapped something not mapped");
        assert_eq!(region.0, len, "unmapped a part of a mapping");
        true
    }

    fn base(&self) -> usize {
        BASE
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn request(&mut self) -> (usize, usize) {
        let size = match self.below(100) {
            0..=59 => 1 + self.below(256),
            60..=84 => 1 + self.below(SMALL_MAX),
            85..=94 => SMALL_MAX + 1 + self.below(MEDIUM_MAX - SMALL_MAX),
            _ => MEDIUM_MAX + 1 + self.below(3 << 20),
        };
        let align = match self.below(20) {
            0 => 1 << self.below(13),
            1 => 1 << (12 + self.below(5)),
            _ => 8,
        };
        (size, align)
    }
}

#[derive(Clone, Copy)]
struct Block {
    at: usize,
    size: usize,
    align: usize,
    tag: usize,
}

/// The words of a block the test writes and checks: the first and the last whole one.
fn marks(b: &Block) -> impl Iterator<Item = usize> {
    let words = b.size / 8;
    let first = (words >= 1).then_some(b.at);
    let last = (words >= 2).then(|| b.at + (words - 1) * 8);
    first.into_iter().chain(last)
}

fn take(
    sim: &Sim,
    cache: Option<&mut ThreadCache>,
    size: usize,
    align: usize,
    tag: usize,
) -> Option<Block> {
    let at = alloc(sim, cache, size, align);
    if at == 0 {
        return None;
    }
    let b = Block {
        at,
        size,
        align,
        tag,
    };
    assert_eq!(at % align, 0, "size {size} align {align}: {at:#x}");
    assert!(sim.is_mapped(at, size), "not mapped: {at:#x}+{size}");
    let mut live = sim.live.lock().unwrap();
    if let Some((&before, &len)) = live.range(..at + size).next_back() {
        assert!(before + len <= at, "overlaps the block at {before:#x}");
    }
    live.insert(at, size);
    drop(live);
    for w in marks(&b) {
        sim.poke(w, tag);
    }
    Some(b)
}

fn give(sim: &Sim, cache: Option<&mut ThreadCache>, b: Block) {
    for w in marks(&b) {
        assert_eq!(
            sim.peek(w),
            b.tag,
            "the block at {:#x} was written over",
            b.at
        );
    }
    assert_eq!(sim.live.lock().unwrap().remove(&b.at), Some(b.size));
    free(sim, cache, b.at, b.size, b.align);
}

/// Everything is freed and every cache retired: what is mapped is at most the one empty chunk and the one kept run.
fn all_returned(sim: &Sim) {
    assert!(sim.live.lock().unwrap().is_empty());
    let left = sim.regions();
    assert_eq!(
        sim.mapped_bytes(),
        sim.central.lock().unwrap().mapped(),
        "the count of mapped bytes"
    );
    let chunks: Vec<_> = left
        .iter()
        .filter(|&&(at, len)| {
            len == CHUNK && (at - BASE).is_multiple_of(CHUNK) && sim.peek(at) == !1
        })
        .collect();
    assert!(chunks.len() <= 1, "empty chunks kept: {left:x?}");
    let runs = left.len() - chunks.len();
    assert!(runs <= 1, "more than the one kept run is mapped: {left:x?}");
    assert!(sim.mapped_bytes() <= CHUNK + SPARE_MAX_PAGES * PAGE);
}

#[test]
fn the_kinds_of_request() {
    for size in (0..=SMALL_MAX + 64).chain([MEDIUM_MAX, MEDIUM_MAX + 1, RANGE]) {
        for shift in 0..=14 {
            let align = 1 << shift;
            match kind(size, align).expect("fits") {
                Kind::Small(c) => {
                    assert!(SIZES[c] >= size && SIZES[c].is_multiple_of(align));
                    // (the smallest class that serves it)
                    assert!(SIZES[..c]
                        .iter()
                        .all(|&s| s < size.max(1) || !s.is_multiple_of(align)));
                }
                Kind::Medium(n) => {
                    assert!(size > SMALL_MAX && size <= MEDIUM_MAX && align <= PAGE);
                    assert_eq!(n, size.div_ceil(PAGE));
                }
                Kind::Large(n) => {
                    assert!(size > MEDIUM_MAX || align > PAGE);
                    assert_eq!(n, size.max(1).div_ceil(PAGE));
                }
            }
        }
    }
    assert_eq!(kind(RANGE + 1, 8), None);
    assert_eq!(kind(usize::MAX, 8), None);
    assert_eq!(kind(8, RANGE * 2), None);
    for (c, &size) in SIZES.iter().enumerate() {
        assert!(span_pages(c) * PAGE >= size && span_pages(c) < CHUNK_PAGES);
        assert!(batch(c) >= 1 && batch(c) <= cache_max(c) && cache_max(c) <= 64);
    }
}

#[test]
fn random_allocations_match_the_reference() {
    const THREADS: usize = 8;
    for seed in 1..=12u64 {
        let sim = Sim::new();
        // (every third run under a tight limit, so refusals and reclaims happen)
        if seed % 3 == 0 {
            sim.limit.store(6 << 20, Ordering::Relaxed);
        }
        let mut rng = Rng(seed * 0x9E37_79B9);
        let mut caches: Vec<ThreadCache> = (0..THREADS).map(|_| ThreadCache::new()).collect();
        let mut held: Vec<Block> = Vec::new();
        let mut outstanding = 0usize;
        let mut refused = 0;
        for step in 0..6000 {
            let t = rng.below(THREADS);
            let tag = step + 1;
            // (waves: mostly filling, then mostly freeing, so that spans and chunks empty)
            let filling = (step / 1000) % 2 == 0;
            match rng.below(100) {
                n if n < if filling { 60 } else { 25 } => {
                    let (size, align) = rng.request();
                    let cache = (rng.below(10) != 0).then(|| &mut caches[t]);
                    match take(&sim, cache, size, align, tag) {
                        Some(b) => {
                            outstanding += b.size;
                            held.push(b);
                        }
                        None => refused += 1,
                    }
                }
                // a free by whichever thread this is: mostly not the one that allocated
                n if n < 90 => {
                    if !held.is_empty() {
                        let b = held.swap_remove(rng.below(held.len()));
                        outstanding -= b.size;
                        let cache = (rng.below(10) != 0).then(|| &mut caches[t]);
                        give(&sim, cache, b);
                    }
                }
                // a realloc: in place when the kind is the same, else a new block, a copy and a free
                n if n < 98 => {
                    if !held.is_empty() {
                        let i = rng.below(held.len());
                        let old = held[i];
                        let (size, _) = rng.request();
                        if same_block(old.size, old.align, size) {
                            sim.live.lock().unwrap().insert(old.at, size);
                            let mut b = old;
                            b.size = size;
                            assert!(sim.is_mapped(b.at, size));
                            for w in marks(&b) {
                                sim.poke(w, b.tag);
                            }
                            outstanding = outstanding - old.size + size;
                            held[i] = b;
                        } else if let Some(b) =
                            take(&sim, Some(&mut caches[t]), size, old.align, tag)
                        {
                            outstanding = outstanding - old.size + size;
                            held[i] = b;
                            give(&sim, Some(&mut caches[t]), old);
                        }
                    }
                }
                // a thread ends and another starts
                _ => {
                    retire(&sim, &mut caches[t]);
                    assert_eq!(caches[t].blocks(), 0);
                    caches[t] = ThreadCache::new();
                }
            }
            assert_eq!(
                outstanding,
                sim.live.lock().unwrap().values().sum::<usize>(),
                "bytes outstanding"
            );
        }
        if !seed.is_multiple_of(3) {
            assert_eq!(refused, 0, "seed {seed}: refused with no limit");
        }
        while let Some(b) = held.pop() {
            let t = rng.below(THREADS);
            give(&sim, Some(&mut caches[t]), b);
        }
        for c in &mut caches {
            retire(&sim, c);
        }
        all_returned(&sim);
    }
}

#[test]
fn the_fast_path_takes_no_lock() {
    let sim = Sim::new();
    let mut cache = ThreadCache::new();
    for size in [1, 16, 100, 512, 4096, 8192] {
        // (the first allocation refills the cache)
        let a = alloc(&sim, Some(&mut cache), size, 8);
        assert_ne!(a, 0);
        free(&sim, Some(&mut cache), a, size, 8);
        let (takes, maps) = (
            sim.takes.load(Ordering::Relaxed),
            sim.maps.load(Ordering::Relaxed),
        );
        for _ in 0..1000 {
            let a = alloc(&sim, Some(&mut cache), size, 8);
            free(&sim, Some(&mut cache), a, size, 8);
        }
        assert_eq!(
            sim.takes.load(Ordering::Relaxed) - takes,
            0,
            "size {size}: the lock"
        );
        assert_eq!(sim.maps.load(Ordering::Relaxed), maps);
    }
    retire(&sim, &mut cache);
    all_returned(&sim);
}

#[test]
fn a_cache_is_bounded_and_the_lock_is_taken_once_a_batch() {
    let sim = Sim::new();
    let (mut a, mut b) = (ThreadCache::new(), ThreadCache::new());
    let c = match kind(64, 8) {
        Some(Kind::Small(c)) => c,
        k => panic!("{k:?}"),
    };
    let blocks: Vec<usize> = (0..10_000)
        .map(|_| alloc(&sim, Some(&mut a), 64, 8))
        .collect();
    let takes = sim.takes.load(Ordering::Relaxed);
    // every one freed by the other thread: its cache stays bounded, and the rest goes back a batch at a time
    for &at in &blocks {
        free(&sim, Some(&mut b), at, 64, 8);
        assert!(b.blocks() <= cache_max(c));
    }
    let taken = sim.takes.load(Ordering::Relaxed) - takes;
    assert!(
        taken <= blocks.len() / batch(c) + 8,
        "{taken} takes for {} frees, batches of {}",
        blocks.len(),
        batch(c)
    );
    retire(&sim, &mut a);
    retire(&sim, &mut b);
    // (a retired cache holds nothing and takes nothing)
    let x = alloc(&sim, Some(&mut a), 64, 8);
    assert_ne!(x, 0);
    free(&sim, Some(&mut a), x, 64, 8);
    assert_eq!(a.blocks(), 0);
    all_returned(&sim);
}

#[test]
fn a_freed_block_of_a_full_span_is_used_again() {
    for size in [64, 1024, 3000, 5000] {
        let sim = Sim::new();
        // no cache: every request goes to the spans. Enough blocks to fill several of them.
        let blocks: Vec<Block> = (0..600)
            .map(|i| take(&sim, None, size, 8, i + 1).unwrap())
            .collect();
        let mapped = sim.mapped_bytes();
        let (freed, held): (Vec<_>, Vec<_>) = blocks.into_iter().partition(|b| b.tag % 3 == 0);
        let mut addresses: Vec<usize> = freed.iter().map(|b| b.at).collect();
        for b in freed {
            give(&sim, None, b);
        }
        let again: Vec<Block> = (0..addresses.len())
            .map(|i| take(&sim, None, size, 8, 1000 + i).unwrap())
            .collect();
        let mut got: Vec<usize> = again.iter().map(|b| b.at).collect();
        addresses.sort_unstable();
        got.sort_unstable();
        // (the blocks given back are the ones handed out again, but for what the last span had never handed out)
        let reused = got
            .iter()
            .filter(|a| addresses.binary_search(a).is_ok())
            .count();
        let spare_blocks = span_capacity(size);
        assert!(
            reused + spare_blocks >= got.len(),
            "size {size}: {reused} of {}",
            got.len()
        );
        assert_eq!(sim.mapped_bytes(), mapped);
        for b in held.into_iter().chain(again) {
            give(&sim, None, b);
        }
        all_returned(&sim);
    }
}

/// The blocks of one span of the class that serves `size`.
fn span_capacity(size: usize) -> usize {
    let Some(Kind::Small(c)) = kind(size, 8) else {
        panic!("small")
    };
    span_pages(c) * PAGE / SIZES[c]
}

#[test]
fn a_loop_of_a_big_buffer_maps_once() {
    let sim = Sim::new();
    let a = alloc(&sim, None, 1 << 20, 8);
    free(&sim, None, a, 1 << 20, 8);
    let maps = sim.maps.load(Ordering::Relaxed);
    for _ in 0..100 {
        let b = alloc(&sim, None, 1 << 20, 8);
        assert_eq!(a, b);
        free(&sim, None, b, 1 << 20, 8);
    }
    assert_eq!(sim.maps.load(Ordering::Relaxed), maps);
    // one too big to keep is unmapped at once
    let big = (SPARE_MAX_PAGES + 1) * PAGE;
    let b = alloc(&sim, None, big, 8);
    free(&sim, None, b, big, 8);
    assert_eq!(sim.mapped_bytes(), 1 << 20);
    all_returned(&sim);
}

#[test]
fn the_range_is_the_cap_and_all_of_it_comes_back() {
    let sim = Sim::new();
    let mut cache = ThreadCache::new();
    let mut counts = [0; 2];
    for count in &mut counts {
        // a little first, so that a chunk is in the way, as in any program
        let small = take(&sim, Some(&mut cache), 40, 8, 1).unwrap();
        let mut held = Vec::new();
        while let Some(b) = take(&sim, Some(&mut cache), 1 << 20, 8, 2) {
            held.push(b);
        }
        *count = held.len();
        // (refused, and the small requests still work)
        let more = take(&sim, Some(&mut cache), 40, 8, 3).unwrap();
        for b in held.into_iter().chain([small, more]) {
            give(&sim, Some(&mut cache), b);
        }
    }
    assert_eq!(counts, [RANGE / (1 << 20) - 1; 2], "127 MiB of 128");
    // the kept run does not stand in the way of another size
    let all = take(&sim, Some(&mut cache), 100 << 20, 8, 4).unwrap();
    give(&sim, Some(&mut cache), all);
    retire(&sim, &mut cache);
    all_returned(&sim);
}

#[test]
fn a_shortage_gives_back_what_is_only_kept() {
    let sim = Sim::new();
    let mut cache = ThreadCache::new();
    sim.limit.store(CHUNK + (1 << 20), Ordering::Relaxed);
    // a chunk in the thread's cache and a kept run of 1 MiB: the limit is reached
    let a = take(&sim, Some(&mut cache), 100, 8, 1).unwrap();
    let big = take(&sim, Some(&mut cache), 1 << 20, 8, 2).unwrap();
    give(&sim, Some(&mut cache), big);
    give(&sim, Some(&mut cache), a);
    assert_eq!(sim.mapped_bytes(), CHUNK + (1 << 20));
    // another size needs both given back
    let other = take(&sim, Some(&mut cache), CHUNK + (1 << 19), 8, 3).expect("reclaimed");
    give(&sim, Some(&mut cache), other);
    // and a small request at the limit with only the kept run in the way
    sim.limit.store(sim.mapped_bytes(), Ordering::Relaxed);
    let b = take(&sim, Some(&mut cache), 100, 8, 4).expect("the kept run goes");
    // at a limit nothing fits under, a refusal, and no more than that
    sim.limit.store(0, Ordering::Relaxed);
    assert!(take(&sim, Some(&mut cache), 1 << 20, 8, 5).is_none());
    give(&sim, Some(&mut cache), b);
    retire(&sim, &mut cache);
    all_returned(&sim);
}

#[test]
fn threads_allocating_and_freeing_each_others_blocks() {
    const THREADS: usize = 8;
    let sim = Sim::new();
    let passed: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());
    let owned: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());
    std::thread::scope(|s| {
        for t in 0..THREADS {
            let (sim, passed, owned) = (&sim, &passed, &owned);
            s.spawn(move || {
                let mut rng = Rng(0x5151 + t as u64);
                let mut cache = ThreadCache::new();
                for step in 0..3000 {
                    if rng.below(2) == 0 {
                        let (size, align) = rng.request();
                        let size = size.min(1 << 18);
                        let at = alloc(sim, Some(&mut cache), size, align);
                        assert_ne!(at, 0);
                        let mut o = owned.lock().unwrap();
                        if let Some((&before, &len)) = o.range(..at + size).next_back() {
                            assert!(before + len <= at, "two live blocks overlap");
                        }
                        o.insert(at, size);
                        drop(o);
                        passed.lock().unwrap().push((at, size, align));
                    } else {
                        let mut p = passed.lock().unwrap();
                        if p.is_empty() {
                            continue;
                        }
                        let i = rng.below(p.len());
                        let (at, size, align) = p.swap_remove(i);
                        drop(p);
                        owned.lock().unwrap().remove(&at);
                        free(sim, Some(&mut cache), at, size, align);
                    }
                    if step % 1000 == 999 {
                        retire(sim, &mut cache);
                        cache = ThreadCache::new();
                    }
                }
                retire(sim, &mut cache);
            });
        }
    });
    for (at, size, align) in passed.into_inner().unwrap() {
        free(&sim, None, at, size, align);
    }
    all_returned(&sim);
}
