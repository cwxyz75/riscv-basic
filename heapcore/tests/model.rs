//! The allocator against a reference (LSC1): a simulated machine (`Env`) whose memory exists only where the allocator mapped it,
//! and a reference that knows every live block. Checked on every step: blocks are mapped, aligned and disjoint; the allocator
//! reads and writes no word of a live block, and none outside what it mapped; a block keeps what was written in it; the lock is
//! never held across `map`, `map_anywhere` or `unmap`; the chunk bitmaps (`fits`) say, after every step, what each chunk's own mask does;
//! and at the end everything has gone back but the one chunk and the one large run kept.

use heapcore::*;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

const BASE: usize = 0x1_0000_0000 + 5 * PAGE;
/// Where the Sim places what `map_anywhere` makes: the mapping arena.
const ARENA: usize = 0x9_0000_0000;
const GIB: usize = 1 << 30;
const MIB: usize = 1 << 20;

thread_local!(static LOCKED: Cell<bool> = const { Cell::new(false) });
thread_local!(static FAILED: Cell<usize> = const { Cell::new(0) });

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
    /// Where the next `map_anywhere` is placed.
    arena: Mutex<usize>,
    /// RESERVE placeholders made by `map_anywhere` for an aligned block, and how many are still there (none outlives its call).
    placeholders: AtomicUsize,
    placeholders_live: AtomicUsize,
    /// The program's own mappings in the chunk range (start, end), which a chunk's map overlaps; and every chunk address asked for.
    foreign: Mutex<Vec<(usize, usize)>>,
    chunk_asks: Mutex<Vec<usize>>,
    /// The chunks mapped now (start of each): by a map at an address of the range, or `map_anywhere` of a chunk's size and alignment.
    chunks: Mutex<BTreeSet<usize>>,
    /// Reads of the first word of a chunk (its free-page mask).
    mask_reads: AtomicUsize,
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
            arena: Mutex::new(ARENA),
            placeholders: AtomicUsize::new(0),
            placeholders_live: AtomicUsize::new(0),
            foreign: Mutex::new(Vec::new()),
            chunk_asks: Mutex::new(Vec::new()),
            mask_reads: AtomicUsize::new(0),
            chunks: Mutex::new(BTreeSet::new()),
        }
    }

    /// Bytes charged now: every mapping (a placeholder is not one: it is a RESERVE VMO, charged nothing).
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
        if in_window(addr) && (addr - BASE).is_multiple_of(CHUNK) {
            self.mask_reads.fetch_add(1, Ordering::Relaxed);
        }
        self.peek(addr)
    }

    fn write(&self, addr: usize, v: usize) {
        assert_eq!(addr % 8, 0);
        self.not_live(addr);
        self.poke(addr, v);
    }

    fn map(&self, addr: usize, len: usize) -> Result<(), MapError> {
        assert!(!LOCKED.get(), "the lock held across a map");
        assert!(addr.is_multiple_of(PAGE) && len.is_multiple_of(PAGE) && len > 0);
        assert!(
            addr >= BASE && addr + len <= BASE + RANGE,
            "outside the range"
        );
        assert_eq!(len, CHUNK, "only chunks are mapped at an address of ours");
        assert!((addr - BASE).is_multiple_of(CHUNK), "a chunk off its slot");
        self.chunk_asks.lock().unwrap().push(addr);
        let hit = self
            .foreign
            .lock()
            .unwrap()
            .iter()
            .filter(|&&(from, to)| from < addr + len && addr < to)
            .min()
            .copied();
        if let Some((_, mut end)) = hit {
            // (as `rt` finds it: up to 8 mappings side by side, the heap's own chunks among them)
            let foreign = self.foreign.lock().unwrap();
            let regions = self.regions.lock().unwrap();
            for _ in 0..7 {
                let next = foreign
                    .iter()
                    .find(|&&(from, _)| from == end)
                    .map(|&(_, to)| to);
                match next.or_else(|| regions.get(&end).map(|r| end + r.0)) {
                    Some(to) => end = to,
                    None => break,
                }
            }
            return Err(MapError::Overlap(end));
        }
        let mut r = self.regions.lock().unwrap();
        if let Some((&at, region)) = r.range(..addr + len).next_back() {
            assert!(at + region.0 <= addr, "mapped over a mapping");
        }
        if r.values().map(|r| r.0).sum::<usize>() + len > self.limit.load(Ordering::Relaxed) {
            return Err(MapError::Refused);
        }
        self.maps.fetch_add(1, Ordering::Relaxed);
        r.insert(addr, (len, HashMap::new()));
        self.chunks.lock().unwrap().insert(addr);
        Ok(())
    }

    fn map_anywhere(&self, len: usize, align: usize) -> Option<usize> {
        assert!(!LOCKED.get(), "the lock held across a map_anywhere");
        assert!(len.is_multiple_of(PAGE) && len > 0);
        assert!(align.is_power_of_two() && align >= PAGE);
        let mut r = self.regions.lock().unwrap();
        // (the real VMO is charged whole, at once; refused before anything is placed)
        if r.values().map(|r| r.0).sum::<usize>() + len > self.limit.load(Ordering::Relaxed) {
            return None;
        }
        let mut cursor = self.arena.lock().unwrap();
        // The kernel's place: with an alignment, a RESERVE placeholder of `len + align - PAGE` finds room, the real mapping goes over
        // its aligned part, and the rest of the placeholder is unmapped (charged nothing).
        let span = len + align - PAGE;
        let start = *cursor;
        let at = start.next_multiple_of(align);
        if align > PAGE {
            self.placeholders.fetch_add(1, Ordering::Relaxed);
            self.placeholders_live.fetch_add(1, Ordering::Relaxed);
        }
        assert!(at + len <= start + span);
        assert!(at + len <= abi::user::STACK_ARENA_BASE as usize);
        r.insert(at, (len, HashMap::new()));
        if align > PAGE {
            self.placeholders_live.fetch_sub(1, Ordering::Relaxed);
        }
        // (one page apart, so that two mappings are never taken for one)
        *cursor = at + len + PAGE;
        self.maps.fetch_add(1, Ordering::Relaxed);
        if len == CHUNK && align == CHUNK {
            self.chunks.lock().unwrap().insert(at);
        }
        Some(at)
    }

    fn unmap(&self, addr: usize, len: usize) -> bool {
        assert!(!LOCKED.get(), "the lock held across an unmap");
        let mut r = self.regions.lock().unwrap();
        let region = r.remove(&addr).expect("unmapped something not mapped");
        self.chunks.lock().unwrap().remove(&addr);
        assert_eq!(region.0, len, "unmapped a part of a mapping");
        true
    }

    fn base(&self) -> usize {
        BASE
    }
}

fn in_window(addr: usize) -> bool {
    (BASE..BASE + RANGE).contains(&addr)
}

/// Every chunk is filed under the class its own mask says (the longest free run, by its power of two; none when it has no free page)
/// and under no other, no chunk that is gone is filed, a chunk of the range is in a taken slot, and the summary says what the words do.
fn check_fits(sim: &Sim) {
    let central = sim.central.lock().unwrap();
    assert!(central.summaries_hold(), "a summary out of step");
    let mut filed: Vec<Vec<usize>> = Vec::new();
    for class in 0..RUN_CLASSES {
        assert!(
            central.listed_exactly(class),
            "class {class}: the non-empty bit"
        );
        let mut v = Vec::new();
        central.each_filed(sim, class, |c| v.push(c));
        filed.push(v);
    }
    let chunks = sim.chunks.lock().unwrap().clone();
    let mut expect_total = 0;
    for &at in &chunks {
        if in_window(at) {
            assert!((at - BASE).is_multiple_of(CHUNK));
            assert!(
                central.taken((at - BASE) / CHUNK),
                "a chunk in a slot not taken"
            );
        } else {
            assert!(
                at.is_multiple_of(CHUNK),
                "a chunk the machine placed, off its alignment"
            );
        }
        let longest = longest_run(sim.peek(at) as u64);
        let class = (longest != 0).then(|| (longest as usize).min(RUN_CLASSES - 1));
        for (c, v) in filed.iter().enumerate() {
            assert_eq!(
                v.contains(&at),
                Some(c) == class,
                "chunk {at:#x}: mask {:#x}, class {c}",
                sim.peek(at)
            );
        }
        expect_total += usize::from(class.is_some());
    }
    assert_eq!(
        filed.iter().map(Vec::len).sum::<usize>(),
        expect_total,
        "a chunk filed that is not there"
    );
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
        FAILED.set(size);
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
        .filter(|&&(at, len)| len == CHUNK && sim.peek(at) == !1)
        .collect();
    assert!(chunks.len() <= 1, "empty chunks kept: {left:x?}");
    let runs = left.len() - chunks.len();
    assert!(runs <= 1, "more than the one kept run is mapped: {left:x?}");
    assert!(sim.mapped_bytes() <= CHUNK + SPARE_MAX_PAGES * PAGE);
    assert_eq!(sim.placeholders_live.load(Ordering::Relaxed), 0);
    check_fits(sim);
}

#[test]
fn the_kinds_of_request() {
    for size in (0..=SMALL_MAX + 64).chain([MEDIUM_MAX, MEDIUM_MAX + 1, RANGE, RANGE + 1, 1 << 40])
    {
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
    // (nothing but the bound of Rust's `Layout` and the user half refuses a size or an alignment: the range does not)
    assert_eq!(kind(isize::MAX as usize + 1, 8), None);
    assert_eq!(kind(usize::MAX, 8), None);
    assert!(matches!(kind(isize::MAX as usize, 8), Some(Kind::Large(_))));
    assert!(matches!(kind(RANGE + 1, 8), Some(Kind::Large(_))));
    assert!(matches!(kind(8, 1 << 37), Some(Kind::Large(_))));
    assert_eq!(kind(8, abi::user::TOP as usize * 2), None);
    assert_eq!(kind(8, usize::MAX / 2 + 1), None);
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
            check_fits(&sim);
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
fn nothing_but_memory_is_the_cap() {
    let sim = Sim::new();
    sim.limit.store(GIB, Ordering::Relaxed);
    let mut cache = ThreadCache::new();
    let mut counts = [0; 2];
    for count in &mut counts {
        // a little first, so that a chunk is in the way, as in any program
        let small = take(&sim, Some(&mut cache), 40, 8, 1).unwrap();
        let mut held = Vec::new();
        while let Some(b) = take(&sim, Some(&mut cache), MIB, 8, 2) {
            held.push(b);
        }
        *count = held.len();
        // (refused, and the small requests still work)
        let more = take(&sim, Some(&mut cache), 40, 8, 3).unwrap();
        for b in held.into_iter().chain([small, more]) {
            give(&sim, Some(&mut cache), b);
        }
    }
    // (the memory, less the chunk the small requests hold: the heap's own range is no part of it)
    assert_eq!(counts, [(GIB - CHUNK) / MIB; 2], "1 GiB less a chunk");
    // the kept run does not stand in the way of another size, and one block of half the memory is no trouble
    let all = take(&sim, Some(&mut cache), 512 * MIB, 8, 4).unwrap();
    assert!(
        !in_window(all.at),
        "a large block is outside the chunk range"
    );
    give(&sim, Some(&mut cache), all);
    retire(&sim, &mut cache);
    all_returned(&sim);
}

#[test]
fn small_blocks_fill_more_than_the_old_range() {
    let sim = Sim::new();
    sim.limit.store(GIB, Ordering::Relaxed);
    let mut cache = ThreadCache::new();
    // (600 MiB of 4 KiB blocks: 2,400 chunks of 63 pages, where the old range had 512 slots)
    let blocks: Vec<Block> = (0..600 * MIB / 4096)
        .map(|i| take(&sim, Some(&mut cache), 4096, 8, i + 1).expect("the memory is there"))
        .collect();
    assert!(blocks.len() * 4096 > RANGE / 32);
    for b in &blocks {
        assert!(b.at >= BASE && b.at + 4096 <= BASE + RANGE, "{:#x}", b.at);
    }
    let mut at: Vec<usize> = blocks.iter().map(|b| b.at).collect();
    at.sort_unstable();
    at.dedup();
    assert_eq!(at.len(), blocks.len(), "every block distinct");
    check_fits(&sim);
    for b in blocks {
        give(&sim, Some(&mut cache), b);
    }
    retire(&sim, &mut cache);
    all_returned(&sim);
}

#[test]
fn more_than_4096_chunks_are_found_from_their_lists() {
    // (thousands of chunks, each found from its list: one block of 128 KiB to a chunk, 4,300 chunks, 1.05 GiB)
    let sim = Sim::new();
    let blocks: Vec<usize> = (0..4300)
        .map(|_| alloc(&sim, None, MEDIUM_MAX, 8))
        .collect();
    assert!(blocks.iter().all(|&at| at != 0 && in_window(at)));
    let top = blocks.iter().map(|&at| (at - BASE) / CHUNK).max().unwrap();
    assert!(top >= 4096, "slot {top}");
    check_fits(&sim);
    // every chunk has 31 free pages: 4,200 blocks of 16 pages are served from them with no new chunk,
    let maps = sim.maps.load(Ordering::Relaxed);
    let small: Vec<usize> = (0..4200).map(|_| alloc(&sim, None, 64 * 1024, 8)).collect();
    assert!(small.iter().all(|&at| at != 0));
    assert_eq!(
        sim.maps.load(Ordering::Relaxed),
        maps,
        "served from the holes"
    );
    assert!(small.iter().any(|&at| (at - BASE) / CHUNK >= 4096));
    check_fits(&sim);
    for &at in &small {
        free(&sim, None, at, 64 * 1024, 8);
    }
    for &at in &blocks {
        free(&sim, None, at, MEDIUM_MAX, 8);
    }
    all_returned(&sim);
}

#[test]
fn an_aligned_large_block_costs_its_size() {
    let sim = Sim::new();
    let mut held = Vec::new();
    for align in [64 << 10, 2 * MIB, 16 * MIB] {
        for size in [3 * PAGE, MIB + 1, 5 * MIB - 100, 40 * MIB] {
            let before = sim.mapped_bytes();
            let b = take(&sim, None, size, align, held.len() + 1).expect("memory");
            assert_eq!(b.at % align, 0, "size {size} align {align:#x}");
            assert_eq!(
                sim.mapped_bytes() - before,
                size.div_ceil(PAGE) * PAGE,
                "size {size} align {align:#x}: charged its size and no more"
            );
            held.push(b);
        }
    }
    // (an alignment past a page is a placeholder and a trim each time; a plain block has none)
    assert_eq!(sim.placeholders.load(Ordering::Relaxed), held.len());
    for b in held {
        give(&sim, None, b);
    }
    all_returned(&sim);
}

/// The calls of one allocation that touched the machine: chunk maps asked for, and every mapping made.
fn asks(sim: &Sim) -> usize {
    sim.chunk_asks.lock().unwrap().len()
}

#[test]
fn a_foreign_mapping_in_the_window_is_stepped_over() {
    // the first slot is a program's own: another is used, and the first is never asked for again
    let sim = Sim::new();
    sim.foreign.lock().unwrap().push((BASE, BASE + CHUNK));
    let a = take(&sim, None, 100, 8, 1).expect("stepped over");
    assert_ne!(
        a.at - (a.at - BASE) % CHUNK,
        BASE,
        "not in the slot that was refused"
    );
    assert!(sim.central.lock().unwrap().taken(0), "given up for good");
    for i in 0..300 {
        let b = take(&sim, None, 100 * 1024, 8, 2 + i).expect("more chunks");
        give(&sim, None, b);
    }
    let seen = sim.chunk_asks.lock().unwrap().clone();
    assert_eq!(
        seen.iter().filter(|&&at| at == BASE).count(),
        1,
        "{seen:x?}"
    );
    give(&sim, None, a);
    all_returned(&sim);

    // a refusal by the machine is no overlap: the slot is free again and the heap reclaims, as for any shortage
    let sim = Sim::new();
    sim.limit.store(0, Ordering::Relaxed);
    assert!(take(&sim, None, 100, 8, 1).is_none());
    assert!(!sim.central.lock().unwrap().taken(0));
    all_returned(&sim);
}

#[test]
fn a_foreign_run_of_any_length_is_one_step_and_no_refusal() {
    // (T376) a run of k slots at the start of the range: the call that meets it asks for the first slot, learns where the run ends,
    // gives the whole of it up at once and asks for the slot after it: two asks whatever k is, and the block is served
    let mut per_call = Vec::new();
    for k in [1, 2, 3, 1000, 4096, SLOTS - 1] {
        let sim = Sim::new();
        sim.foreign.lock().unwrap().push((BASE, BASE + k * CHUNK));
        let before = asks(&sim);
        let a = take(&sim, None, 100, 8, 1).expect("memory is free: no refusal");
        per_call.push(asks(&sim) - before);
        assert!(in_window(a.at) && (a.at - BASE) / CHUNK == k, "k {k}");
        for slot in [0, k - 1] {
            assert!(sim.central.lock().unwrap().taken(slot));
        }
        // (and from then on every request is served, with no further ask of the run)
        let mut held = vec![a];
        for i in 0..2000 {
            held.push(take(&sim, None, 100 * 1024, 8, 2 + i).expect("no refusal"));
        }
        // (the run is not asked for again while the range has a free slot; with none left it is asked again, once, for each chunk then placed)
        let again = sim
            .chunk_asks
            .lock()
            .unwrap()
            .iter()
            .filter(|&&at| at < BASE + k * CHUNK)
            .count();
        assert!(
            again == 1 || (k >= SLOTS - 2 && again <= sim.maps.load(Ordering::Relaxed) + 1),
            "k {k}: asked {again} times"
        );
        for b in held {
            give(&sim, None, b);
        }
        all_returned(&sim);
    }
    assert_eq!(
        per_call, [2; 6],
        "the work of the call is the same for every k"
    );
}

#[test]
fn the_whole_range_foreign_is_served_by_chunks_the_machine_places() {
    // a program that maps the whole range itself: every request is served, from chunks the machine placed (an 8 GiB mapping would
    // leave half the range; this is the case with none)
    let sim = Sim::new();
    sim.foreign.lock().unwrap().push((BASE, BASE + RANGE));
    let mut cache = ThreadCache::new();
    let mut held = Vec::new();
    for i in 0..100_000 {
        held.push(take(&sim, Some(&mut cache), 16 + i % 64, 8, i + 1).expect("no refusal"));
    }
    // (a chunk the machine places is preceded by one ask of the range, which is given up whole at once: the range may be free again)
    assert!(asks(&sim) <= sim.maps.load(Ordering::Relaxed) + 1);
    assert!(held.iter().all(|b| !in_window(b.at)));
    let mut big = Vec::new();
    for i in 0..500 {
        big.push(take(&sim, Some(&mut cache), MEDIUM_MAX, 8, 200_000 + i).expect("no refusal"));
    }
    assert!(big.iter().all(|b| !in_window(b.at)));
    // (a block and the run it is cut from are found again from the address alone: every one is freed and the heap is whole again)
    for b in held.into_iter().chain(big) {
        give(&sim, Some(&mut cache), b);
    }
    retire(&sim, &mut cache);
    all_returned(&sim);
    assert!(sim.mapped_bytes() <= CHUNK + SPARE_MAX_PAGES * PAGE);
}

#[test]
fn a_mapping_that_ends_beside_the_heaps_chunks_gives_up_only_free_slots() {
    // (T376 review) the machine's end of a program's mapping can run on through the heap's own chunks beside it: those slots are
    // not given up, so that trying the given-up slots again never frees one that holds a chunk
    let sim = Sim::new();
    sim.foreign.lock().unwrap().push((BASE, BASE + CHUNK));
    let mut held = Vec::new();
    // (the range fills but for slot 0: slot 1 to the last hold chunks)
    for i in 0..SLOTS - 1 {
        held.push(take(&sim, None, MEDIUM_MAX, 8, i + 1).expect("no refusal"));
    }
    // (no slot is free: the given-up one is tried, found taken by the program's mapping again, and its end runs through the chunks)
    for i in 0..50 {
        held.push(take(&sim, None, MEDIUM_MAX, 8, SLOTS + i).expect("no refusal"));
    }
    check_fits(&sim);
    // (the mapping goes: slot 0 comes back, and no chunk's slot is ever free)
    sim.foreign.lock().unwrap().clear();
    let back = take(&sim, None, MEDIUM_MAX, 8, 1).expect("no refusal");
    assert!(in_window(back.at));
    check_fits(&sim);
    held.push(back);
    for b in held {
        give(&sim, None, b);
    }
    all_returned(&sim);
}

/// Whether some chunk's own mask has a free run of `n` pages (the oracle: read from the chunks the model holds).
fn some_chunk_fits(sim: &Sim, n: usize) -> bool {
    let chunks = sim.chunks.lock().unwrap().clone();
    chunks.iter().any(|&at| {
        let mut run = sim.peek(at) as u64;
        for _ in 1..n {
            run &= run >> 1;
        }
        run != 0
    })
}

#[test]
fn no_request_is_refused_while_a_chunk_has_a_run_that_fits() {
    // (T376) the job is full (no chunk can be mapped); blocks are freed so that the chunks' longest runs are of every length; then a
    // request of every size from 3 to 32 pages (the medium sizes) is served whenever some chunk has a run of that many pages, however
    // the run's length falls among the heap's classes
    let sim = Sim::new();
    let chunks = 40;
    sim.limit.store(chunks * CHUNK, Ordering::Relaxed);
    let mut rng = Rng(0x5eed);
    let mut held = Vec::new();
    loop {
        let pages = 3 + rng.below(30);
        match take(&sim, None, pages * PAGE, 8, held.len() + 1) {
            Some(b) => held.push(b),
            None => break,
        }
        if held.len() > 10_000 {
            break;
        }
    }
    // (free blocks at random until the chunks hold runs of many lengths)
    for _ in 0..held.len() * 2 / 3 {
        let k = rng.below(held.len());
        let b = held.swap_remove(k);
        give(&sim, None, b);
    }
    // (what is mapped now is all the job has: a chunk that goes back leaves room for one to come again, and no more)
    let limit = sim.mapped_bytes();
    sim.limit.store(limit, Ordering::Relaxed);
    let mut served = std::collections::BTreeMap::new();
    for round in 0..40 {
        for pages in 3..=32 {
            let fits = some_chunk_fits(&sim, pages) || sim.mapped_bytes() + CHUNK <= limit;
            let got = take(&sim, None, pages * PAGE, 8, 1_000_000 + round);
            assert_eq!(
                got.is_some(),
                fits,
                "{pages} pages: a run that fits exists: {fits}"
            );
            if let Some(b) = got {
                *served.entry(pages).or_insert(0usize) += 1;
                // (kept for a few requests, so that the runs change shape)
                if rng.below(2) == 0 {
                    held.push(b);
                } else {
                    give(&sim, None, b);
                }
            }
        }
        // (and some of what is held goes back, so that the shapes keep changing)
        for _ in 0..held.len() / 8 {
            let k = rng.below(held.len());
            let b = held.swap_remove(k);
            give(&sim, None, b);
        }
    }
    assert!(
        (3..=32).all(|p| served.contains_key(&p)),
        "every size was served at least once: {served:?}"
    );
    for b in held {
        give(&sim, None, b);
    }
    all_returned(&sim);
}

#[test]
fn many_foreign_mappings_cost_a_bounded_step_each_call() {
    // the first 3,000 slots are 3,000 mappings of the program's own, side by side (the machine names the end of one at a time): a call
    // skips at most MAX_SKIPS of them and then takes a chunk the machine places, so the work of a call is bounded and none is refused;
    // the rest are skipped over later
    let sim = Sim::new();
    {
        let mut f = sim.foreign.lock().unwrap();
        for slot in 0..3000 {
            f.push((BASE + slot * CHUNK, BASE + (slot + 1) * CHUNK));
        }
    }
    let mut held = Vec::new();
    let mut worst = 0;
    for i in 0..4000 {
        let before = asks(&sim);
        held.push(take(&sim, None, MEDIUM_MAX, 8, i + 1).expect("no refusal"));
        worst = worst.max(asks(&sim) - before);
    }
    assert!(worst <= 5, "a call asked for {worst} slots");
    for b in held {
        give(&sim, None, b);
    }
    all_returned(&sim);
}

#[test]
fn foreign_mappings_arriving_and_leaving_between_calls() {
    let sim = Sim::new();
    let mut cache = ThreadCache::new();
    let mut held: Vec<Block> = Vec::new();
    let mut rng = Rng(0x7376);
    for round in 0..40 {
        match round % 4 {
            // a mapping arrives where the next chunks would go (a run of a random length, starting a little beyond the last chunk)
            0 => {
                let used = sim
                    .regions()
                    .iter()
                    .filter(|&&(at, _)| in_window(at))
                    .map(|&(at, _)| (at - BASE) / CHUNK)
                    .max()
                    .map_or(0, |m| m + 1);
                let from = BASE + (used + rng.below(3)) * CHUNK;
                let len = (1 + rng.below(3000)) * CHUNK;
                sim.foreign.lock().unwrap().push((from, from + len));
            }
            // it leaves again (the slots it covered stay given up: never asked again)
            2 => {
                sim.foreign.lock().unwrap().pop();
            }
            _ => {}
        }
        for i in 0..300 {
            let (size, align) = rng.request();
            let b = take(&sim, Some(&mut cache), size, align, round * 1000 + i + 1)
                .expect("memory is free: no refusal");
            held.push(b);
            if rng.below(3) == 0 {
                let k = rng.below(held.len());
                let b = held.swap_remove(k);
                give(&sim, Some(&mut cache), b);
            }
        }
    }
    for b in held {
        give(&sim, Some(&mut cache), b);
    }
    retire(&sim, &mut cache);
    all_returned(&sim);
}

#[test]
fn with_the_range_foreign_four_gib_of_small_and_medium_blocks_are_served() {
    // (T376) no count bounds the chunks the machine places: the range foreign, 4 GiB of blocks of 128 KiB (a chunk each) and 4 KiB
    // (two spans of 63 pages): not one refusal. Memory is the only limit.
    let sim = Sim::new();
    sim.foreign.lock().unwrap().push((BASE, BASE + RANGE));
    let mut cache = ThreadCache::new();
    let mut held = Vec::new();
    for i in 0..4 * GIB / (CHUNK) {
        held.push(
            take(&sim, Some(&mut cache), MEDIUM_MAX, 8, i + 1).expect("memory is free: no refusal"),
        );
    }
    for i in 0..100_000 {
        held.push(take(&sim, Some(&mut cache), 4096, 8, 100_000 + i).expect("no refusal"));
    }
    assert!(held.iter().all(|b| !in_window(b.at)));
    check_fits(&sim);
    // (and the memory is the cap: a limit gives a refusal, and room freed is room again)
    sim.limit.store(sim.mapped_bytes(), Ordering::Relaxed);
    assert!(take(&sim, Some(&mut cache), MEDIUM_MAX, 8, 0).is_none());
    for b in held {
        give(&sim, Some(&mut cache), b);
    }
    retire(&sim, &mut cache);
    all_returned(&sim);
}

#[test]
fn slots_given_up_for_a_foreign_mapping_come_back_when_it_is_gone() {
    // (T376) the whole range is a program's own mapping: chunks are placed by the machine. It goes away: the next chunk is in the range
    // again (and the program that maps and unmaps in the window over and over is never refused).
    let sim = Sim::new();
    for round in 0..5 {
        sim.foreign.lock().unwrap().push((BASE, BASE + RANGE));
        let outside = take(&sim, None, MEDIUM_MAX, 8, 1).expect("no refusal");
        assert!(!in_window(outside.at), "round {round}");
        sim.foreign.lock().unwrap().clear();
        // (a chunk is needed again: the range is probed again, and its first slot is free)
        let inside = take(&sim, None, MEDIUM_MAX, 8, 2).expect("no refusal");
        assert!(
            in_window(inside.at),
            "round {round}: the slots were given up for good"
        );
        give(&sim, None, outside);
        give(&sim, None, inside);
        all_returned(&sim);
    }
}

#[test]
fn a_fragmented_heap_reads_one_chunk_per_run() {
    // The step count: chunks that hold only runs of 16 pages (blocks of 64 KiB, every other one freed) are never read for a request
    // of 32 pages. At most one mask is read for an allocation, whatever the number of fragmented chunks.
    let mut totals = Vec::new();
    for k in [200usize, 2000] {
        let sim = Sim::new();
        let blocks: Vec<usize> = (0..3 * k)
            .map(|_| alloc(&sim, None, 64 * 1024, 8))
            .collect();
        assert!(blocks.iter().all(|&at| at != 0));
        for (i, &at) in blocks.iter().enumerate() {
            if i % 2 == 0 {
                free(&sim, None, at, 64 * 1024, 8);
            }
        }
        check_fits(&sim);
        let mut total = 0;
        let mut medium = Vec::new();
        for _ in 0..1000 {
            let reads = sim.mask_reads.load(Ordering::Relaxed);
            let at = alloc(&sim, None, MEDIUM_MAX, 8);
            assert_ne!(at, 0);
            let read = sim.mask_reads.load(Ordering::Relaxed) - reads;
            assert!(
                read <= 1,
                "{read} chunk masks read for one allocation (k = {k})"
            );
            total += read;
            medium.push(at);
        }
        // (and a request the fragmented chunks do serve is served by reading one, with no new chunk)
        let maps = sim.maps.load(Ordering::Relaxed);
        for _ in 0..100 {
            let reads = sim.mask_reads.load(Ordering::Relaxed);
            let at = alloc(&sim, None, 64 * 1024, 8);
            assert_ne!(at, 0);
            assert_eq!(sim.mask_reads.load(Ordering::Relaxed) - reads, 1);
            medium.push(at);
        }
        assert_eq!(
            sim.maps.load(Ordering::Relaxed),
            maps,
            "served from the holes"
        );
        totals.push(total);
        check_fits(&sim);
        for (i, &at) in blocks.iter().enumerate() {
            if i % 2 == 1 {
                free(&sim, None, at, 64 * 1024, 8);
            }
        }
        for (i, at) in medium.into_iter().enumerate() {
            let size = if i < 1000 { MEDIUM_MAX } else { 64 * 1024 };
            free(&sim, None, at, size, 8);
        }
        all_returned(&sim);
    }
    // (the counts equal at both sizes: one read for each of the 1,000 allocations that needed a new chunk)
    assert_eq!(totals, [1000, 1000]);
}

#[test]
fn longest_run_matches_a_bit_by_bit_count() {
    fn reference(mask: u64) -> u32 {
        let (mut best, mut run) = (0, 0);
        for i in 0..64 {
            if mask >> i & 1 == 1 {
                run += 1;
                best = best.max(run);
            } else {
                run = 0;
            }
        }
        best
    }
    for mask in [
        0,
        1,
        !0,
        !1,
        1 << 63,
        0b1011_0111,
        !0 >> 1,
        0x8000_0000_0000_0001,
    ] {
        assert_eq!(longest_run(mask), reference(mask), "{mask:#x}");
    }
    let mut rng = Rng(0xFACE_FEED);
    for i in 0..100_000 {
        // (dense, sparse and in between)
        let (a, b) = (rng.next(), rng.next());
        let mask = match i % 4 {
            0 => a,
            1 => a & b,
            2 => a | b,
            _ => a & b & rng.next(),
        };
        assert_eq!(longest_run(mask), reference(mask), "{mask:#x}");
    }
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

/// D20 (QDEF2): what a server's admission asks of its heap. Before each admission the runtime allocates and frees one block of `bytes +
/// 66 KiB` (the old `rt::service::HeapRoom`), or holds a few page-sized blocks at once (the new one); the admission itself then allocates a few small blocks that live as long as the connection, and now
/// and then a node of a table or the doubling of a vector, and each request makes a temporary buffer. The job has room for two chunks
/// beyond what the heap holds at the start. Rounds fill to the first refused probe, then free every long-lived block in a seeded order.
/// Returns, per round, how many admissions were made, the pages mapped after the closes, and the longest free run of each chunk at the refusal.
fn admission_rounds(
    rounds: usize,
    probe: Probe,
    seed: u64,
    trim_between: bool,
    base_blocks: usize,
) -> Vec<(usize, usize, Vec<u32>)> {
    let sim = Sim::new();
    let mut cache = ThreadCache::new();
    let mut rng = Rng(seed);
    // the heap starts with a chunk and a half's worth of the server's own long-lived state (a table, a root, a few files)
    let mut base = Vec::new();
    for _ in 0..base_blocks {
        let size = [48, 96, 160, 320, 1300][rng.below(5)];
        base.push(take(&sim, Some(&mut cache), size, 16, 7).expect("base"));
    }
    let start = sim.mapped_bytes();
    sim.limit.store(start + 4 * CHUNK, Ordering::Relaxed);
    let mut out = Vec::new();
    for _ in 0..rounds {
        // (the same requests every round: what differs between rounds is the heap's state alone)
        let mut rng = Rng(seed ^ 0x5555);
        let mut live: Vec<Block> = Vec::new();
        let mut vec_block: Option<Block> = None;
        let mut admitted = 0;
        let runs = loop {
            // the probe
            let mut held = Vec::new();
            let blocks = match probe {
                Probe::None => 0,
                Probe::Contiguous(_) => 1,
                Probe::Pieces(n) => n,
            };
            let size = match probe {
                Probe::Contiguous(bytes) => bytes,
                _ => PAGE,
            };
            let mut refused = false;
            for _ in 0..blocks {
                match take(&sim, Some(&mut cache), size, 16, 1) {
                    Some(b) => held.push(b),
                    None => {
                        refused = true;
                        break;
                    }
                }
            }
            for b in held {
                give(&sim, Some(&mut cache), b);
            }
            if refused {
                break chunk_runs(&sim);
            }
            // the admission: a connection's slot, its place in two indexes, an id table, and now and then a node or the vector doubling
            let mut ok = true;
            for size in [112usize, 48, 48, 200, 96] {
                match take(&sim, Some(&mut cache), size, 16, 2) {
                    Some(b) => live.push(b),
                    None => ok = false,
                }
            }
            if rng.below(8) == 0 {
                match take(&sim, Some(&mut cache), 1300 + 16 * rng.below(8), 16, 3) {
                    Some(b) => live.push(b),
                    None => ok = false,
                }
            }
            if rng.below(64) == 0 {
                // (up to 64 KiB, a medium block: a larger one is a mapping of its own, which the heap keeps as the one spare run)
                let want = vec_block.map_or(512, |b| (b.size * 2).min(64 * 1024));
                match take(&sim, Some(&mut cache), want, 16, 4) {
                    Some(b) => {
                        if let Some(old) = vec_block.replace(b) {
                            give(&sim, Some(&mut cache), old);
                        }
                    }
                    None => ok = false,
                }
            }
            // a request's temporary buffer
            if let Some(b) = take(&sim, Some(&mut cache), 64 + rng.below(4000), 16, 5) {
                give(&sim, Some(&mut cache), b);
            }
            if !ok {
                break chunk_runs(&sim);
            }
            admitted += 1;
        };
        // the closes, in a seeded order
        while !live.is_empty() {
            let i = rng.below(live.len());
            let b = live.swap_remove(i);
            give(&sim, Some(&mut cache), b);
        }
        if let Some(b) = vec_block.take() {
            give(&sim, Some(&mut cache), b);
        }
        let kept = sim.mapped_bytes() / PAGE;
        let mut runs = runs;
        {
            // (what the cache alone holds: retire it, look, and start a new one)
            retire(&sim, &mut cache);
            runs.push((sim.mapped_bytes() / PAGE) as u32);
            cache = ThreadCache::new();
        }
        out.push((admitted, kept, runs));
        if trim_between {
            // the thread's cache given back (as a shortage does: `reclaim`)
            retire(&sim, &mut cache);
            cache = ThreadCache::new();
        }
    }
    out
}

/// The longest free run of each chunk now, in pages.
fn chunk_runs(sim: &Sim) -> Vec<u32> {
    let chunks = sim.chunks.lock().unwrap().clone();
    let mut v: Vec<u32> = chunks
        .iter()
        .map(|&at| longest_run(sim.peek(at) as u64))
        .collect();
    // (then the pages free in all, and the size that was refused)
    let free: u32 = chunks
        .iter()
        .map(|&at| (sim.peek(at) as u64).count_ones())
        .sum();
    v.push(free);
    v.push(FAILED.get() as u32);
    v
}

#[derive(Clone, Copy)]
enum Probe {
    None,
    /// The old probe: one block of this many bytes.
    Contiguous(usize),
    /// The new one: this many blocks of a page, held at once.
    Pieces(usize),
}

/// D20: what the 66 KiB probe saw (the evidence), and what the page-piece probe changes. Requests are the same in every round, so what
/// differs between rounds is the heap's state alone. The refusal of the old probe came with most of the heap's pages free in
/// fragments (no run of 18 pages in a chunk, 50 to 70 pages free in all); the pieces need no run. What stays after the closes is
/// what the thread's cache pins by the blocks it holds (every chunk the round grew: a cached block pins its span, and the cache holds
/// up to 16 KiB of each of 32 classes) and the one empty chunk the heap keeps; nothing is pinned by anything else (retire the cache and
/// one chunk is left), and nothing grows from round to round.
#[test]
fn d20_a_probe_of_pages_needs_no_run_and_the_pins_are_the_spare_and_the_cache() {
    let growth_pages = 4 * CHUNK_PAGES;
    // the most a round can lose to the previous one: the chunk its thread cache pins, out of what the round fills
    let tolerance = CHUNK_PAGES as f64 / (growth_pages + CHUNK_PAGES) as f64;
    let (mut old_total, mut new_total, mut refused_with_free_pages) = (0, 0, 0);
    for seed in 1..=8u64 {
        for base in [0usize, 200] {
            let old = admission_rounds(5, Probe::Contiguous(17 * PAGE + 128), seed, false, base);
            let new = admission_rounds(5, Probe::Pieces(6), seed, false, base);
            let none = admission_rounds(5, Probe::None, seed, false, base);
            // (an upper figure for what the base blocks map: the bounds below are for the pages after the closes, which the limit does not decide)
            let start_pages = if base == 0 { 0 } else { 2 * CHUNK_PAGES };
            for (name, r) in [("old", &old), ("pieces", &new), ("none", &none)] {
                let first = r[0].0 as f64;
                for (i, (admitted, pages, runs)) in r.iter().enumerate() {
                    assert!(
                        *admitted as f64 >= first * (1.0 - tolerance) - 1.0 || name == "old",
                        "{name} seed {seed} base {base} round {i}: {admitted} of {first}"
                    );
                    assert!(
                        *pages == r[0].1,
                        "{name}: pages after the closes grew: {pages} against {}",
                        r[0].1
                    );
                    // retired, the cache pins nothing: the base blocks and the one empty chunk are all that is mapped
                    let retired = *runs.last().unwrap() as usize;
                    assert!(
                        retired <= start_pages + CHUNK_PAGES,
                        "{name} seed {seed} base {base} round {i}: {retired} pages with the cache retired"
                    );
                }
            }
            old_total += old.iter().map(|r| r.0).sum::<usize>();
            new_total += new.iter().map(|r| r.0).sum::<usize>();
            // the old probe's refusals: the pages free in all, and the bytes asked
            for (_, _, runs) in &old {
                let n = runs.len();
                let (free, asked) = (runs[n - 3] as usize, runs[n - 2] as usize);
                if asked > 64 * 1024 && free >= 18 {
                    refused_with_free_pages += 1;
                }
            }
        }
    }
    assert!(
        refused_with_free_pages > 0,
        "the old probe was never refused with the pages free"
    );
    assert!(
        new_total >= old_total,
        "pieces admitted {new_total}, the contiguous probe {old_total}"
    );
}
