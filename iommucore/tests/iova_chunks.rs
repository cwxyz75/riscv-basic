//! IOL6 (OD410): the I/O address allocator over a window of 2^28 pages (1 TiB), in chunks of 2^15 pages with summaries.
//!
//! * a random sequence over a window of three and a half chunks follows a page-by-page reference (every answer is the lowest fit,
//!   across chunk edges), with the allocator's own bookkeeping (`audit`) checked after every step;
//! * the allocator holds memory only for the chunks touched (a counting allocator);
//! * `release` and `complete` allocate nothing, and `alloc` allocates nothing, even when every allocation fails (the T177 rule);
//! * **step counts at two sizes**: a map's search looks at about the same number of words after 100 live ranges as after 4200, and
//!   after 200 full chunks as after 2000; a 64-page release and complete look at a handful of words.
//!
//! The step bounds are the acceptance check of the ticket; `mutation checks` of them are in the ticket's report.
mod common;

use common::Rng;
use iommucore::iova::{
    AllocError, Iova, IovaError, PageState, Spare, CHUNK_BYTES, CHUNK_PAGES, GROUP_BYTES,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Every allocation of this thread fails while set.
    static FAIL: Cell<bool> = const { Cell::new(false) };
    /// Net bytes this thread holds.
    static LIVE: Cell<i64> = const { Cell::new(0) };
    /// Allocations this thread tried (the failing ones too).
    static ATTEMPTS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;
// SAFETY: forwards to the system allocator; the counters are per thread.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ATTEMPTS.with(|c| c.set(c.get() + 1));
        if FAIL.with(|f| f.get()) {
            return std::ptr::null_mut();
        }
        LIVE.with(|c| c.set(c.get() + l.size() as i64));
        // SAFETY: the caller's contract, passed on.
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        ATTEMPTS.with(|c| c.set(c.get() + 1));
        if FAIL.with(|f| f.get()) {
            return std::ptr::null_mut();
        }
        LIVE.with(|c| c.set(c.get() + l.size() as i64));
        // SAFETY: the caller's contract, passed on.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.with(|c| c.set(c.get() - l.size() as i64));
        // SAFETY: the caller's contract, passed on.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ATTEMPTS.with(|c| c.set(c.get() + 1));
        if FAIL.with(|f| f.get()) {
            return std::ptr::null_mut();
        }
        LIVE.with(|c| c.set(c.get() + n as i64 - l.size() as i64));
        // SAFETY: the caller's contract, passed on.
        unsafe { System.realloc(p, l, n) }
    }
}
#[global_allocator]
static A: Counting = Counting;

fn live() -> i64 {
    LIVE.with(|c| c.get())
}

/// Run `f` with every allocation failing.
fn failing<T>(f: impl FnOnce() -> T) -> T {
    FAIL.with(|c| c.set(true));
    let r = f();
    FAIL.with(|c| c.set(false));
    r
}

/// Run `f` with every allocation failing, and assert it did not even try to allocate.
fn no_alloc<T>(f: impl FnOnce() -> T) -> T {
    let c0 = ATTEMPTS.with(|c| c.get());
    let r = failing(f);
    assert_eq!(
        ATTEMPTS.with(|c| c.get()),
        c0,
        "an allocation was attempted"
    );
    r
}

/// A size for a normal run, and a smaller one under Miri (which is two orders of magnitude slower).
const fn sized(normal: u64, miri: u64) -> u64 {
    if cfg!(miri) {
        miri
    } else {
        normal
    }
}

/// The real window: `IO_BASE` is 2^40, so page 2^28, and the whole of Sv39x4's top half.
const BASE: u64 = 1 << 28;
const WINDOW: u64 = 1 << 28;
/// The interrupt window at the bottom (IOL5).
const VECTORS: u64 = 2048;

fn real() -> Iova {
    let mut a = Iova::new(BASE, WINDOW).unwrap();
    assert_eq!(a.alloc_growing(VECTORS), Ok(BASE));
    a
}

// ---- the reference ----------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum S {
    Free,
    Live,
    Pending,
}

fn lowest_fit(pages: &[S], n: usize) -> Option<usize> {
    let mut run = 0;
    for (i, s) in pages.iter().enumerate() {
        if *s == S::Free {
            run += 1;
            if run == n {
                return Some(i + 1 - n);
            }
        } else {
            run = 0;
        }
    }
    None
}

#[test]
fn a_window_of_several_chunks_follows_the_reference() {
    // 3 chunks and a partial fourth: runs cross chunk edges and the window's end.
    let size = 3 * CHUNK_PAGES + 1000;
    let seeds = if cfg!(miri) { 1 } else { 6 };
    for seed in 0..seeds {
        let mut rng = Rng::new(seed + 77);
        let first = 1 + rng.below(1 << 30);
        let mut a = Iova::new(first, size).unwrap();
        let mut pages = vec![S::Free; size as usize];
        let mut live: Vec<(u64, u64)> = vec![];
        let mut pending: Vec<(u64, u64)> = vec![];
        let mut crossed = 0;
        for step in 0..sized(260, 40) {
            let ctx = format!("seed {seed} step {step}");
            match rng.below(10) {
                0..=4 => {
                    let n = match rng.below(10) {
                        0..=4 => 1 + rng.below(70),
                        5 | 6 => 20_000 + rng.below(20_000),
                        7 | 8 => CHUNK_PAGES - 3 + rng.below(7),
                        _ => 60_000 + rng.below(40_000),
                    };
                    let got = a.alloc_growing(n);
                    let want = lowest_fit(&pages, n as usize);
                    match (got, want) {
                        (Ok(p), Some(i)) => {
                            assert_eq!(p, first + i as u64, "{ctx}: alloc {n}");
                            let (lo, hi) =
                                (i as u64 / CHUNK_PAGES, (i as u64 + n - 1) / CHUNK_PAGES);
                            crossed += u64::from(lo != hi);
                            for s in &mut pages[i..i + n as usize] {
                                *s = S::Live;
                            }
                            live.push((p, n));
                        }
                        (Err(AllocError::NoSpace), None) => {}
                        other => panic!("{ctx}: alloc {n}: {other:?}"),
                    }
                }
                5..=7 if !live.is_empty() => {
                    let (p, n) = live.swap_remove(rng.below(live.len() as u64) as usize);
                    assert_eq!(a.release(p, n), Ok(()), "{ctx}");
                    for s in &mut pages[(p - first) as usize..(p - first + n) as usize] {
                        *s = S::Pending;
                    }
                    pending.push((p, n));
                }
                8 | 9 if !pending.is_empty() => {
                    let (p, n) = pending.swap_remove(rng.below(pending.len() as u64) as usize);
                    assert_eq!(a.complete(p, n), Ok(()), "{ctx}");
                    for s in &mut pages[(p - first) as usize..(p - first + n) as usize] {
                        *s = S::Free;
                    }
                }
                _ => {}
            }
            assert_eq!(a.audit(), Ok(()), "{ctx}");
            assert_eq!(
                a.free_pages(),
                pages.iter().filter(|s| **s == S::Free).count() as u64,
                "{ctx}"
            );
        }
        // every page's state, once, at the end
        for (i, s) in pages.iter().enumerate() {
            let want = match s {
                S::Free => PageState::Free,
                S::Live => PageState::Live,
                S::Pending => PageState::Pending,
            };
            assert_eq!(
                a.state(first + i as u64),
                Some(want),
                "seed {seed} page {i}"
            );
        }
        assert!(crossed > 0, "seed {seed}: no run crossed a chunk edge");
    }
}

/// A run that begins in the tail of one chunk and ends in the lead of the next, or crosses whole free chunks, is found by the
/// summaries; and the lowest fit is the one a scan from page 0 gives, on the real window with 2^28 pages.
#[test]
fn runs_of_every_size_are_lowest_fit_across_chunk_edges() {
    let mut a = real();
    let c = CHUNK_PAGES;
    // 1, 2^15 - 1, 2^15 + 7: each directly after the one before it
    let p1 = a.alloc_growing(1).unwrap();
    assert_eq!(p1, BASE + VECTORS);
    let p2 = a.alloc_growing(c - 1).unwrap();
    assert_eq!(p2, p1 + 1);
    let p3 = a.alloc_growing(c + 7).unwrap();
    assert_eq!(
        p3,
        p2 + c - 1,
        "directly after the one before it, across the edge of chunk 0"
    );
    assert_eq!(a.audit(), Ok(()));
    // free the first two: the hole is 2^15 pages at the lowest address; a 2^15 + 8 run does not fit it and goes after p3
    a.release(p1, 1).unwrap();
    a.release(p2, c - 1).unwrap();
    a.complete(p1, 1).unwrap();
    a.complete(p2, c - 1).unwrap();
    assert_eq!(a.alloc_growing(c + 8), Ok(p3 + c + 7));
    // 4096 x 64 pages: each is lowest fit (the hole first, then after the last run)
    let mut got = Vec::new();
    for _ in 0..sized(4096, 560) {
        got.push(a.alloc_growing(64).unwrap());
    }
    assert_eq!(got[0], BASE + VECTORS);
    for w in got.windows(2).take(c as usize / 64 - 2) {
        assert_eq!(w[1], w[0] + 64, "the hole is filled run after run");
    }
    assert_eq!(a.audit(), Ok(()));
    // the window's end: a run longer than what is left is NoSpace and changes nothing
    let before = a.clone();
    assert_eq!(a.alloc_growing(WINDOW), Err(AllocError::NoSpace));
    assert_eq!(a, before);
    assert_eq!(a.alloc_growing(WINDOW - VECTORS), Err(AllocError::NoSpace));
    assert_eq!(a, before);
}

#[test]
fn the_last_chunk_is_partial_and_the_window_ends_where_it_says() {
    let size = CHUNK_PAGES + 100;
    let mut a = Iova::new(10, size).unwrap();
    assert_eq!(a.alloc_growing(size + 1), Err(AllocError::NoSpace));
    assert_eq!(a.alloc_growing(size), Ok(10));
    assert_eq!(a.alloc_growing(1), Err(AllocError::NoSpace));
    assert_eq!(a.free_pages(), 0);
    a.release(10 + CHUNK_PAGES, 100).unwrap();
    a.complete(10 + CHUNK_PAGES, 100).unwrap();
    assert_eq!(a.alloc_growing(101), Err(AllocError::NoSpace));
    assert_eq!(a.alloc_growing(100), Ok(10 + CHUNK_PAGES));
    assert_eq!(a.audit(), Ok(()));
    assert_eq!(a.state(10 + size), None);
    assert_eq!(Iova::new(1, (1 << 28) + 1), Err(IovaError::BadWindow));
}

// ---- memory follows use; nothing after a chunk exists allocates --------------------------------------------------------------

#[test]
fn the_allocator_holds_memory_only_for_the_chunks_touched() {
    let before = live();
    let mut a = Iova::new(BASE, WINDOW).unwrap();
    let empty = live() - before;
    assert!(empty < 2560, "a fresh 1 TiB window holds {empty} bytes");
    assert_eq!(a.made(), (0, 0));
    a.alloc_growing(VECTORS).unwrap();
    let one = live() - before;
    // one chunk (8 KiB of bitmaps) and one group of 64 chunk records
    assert!(
        (8192..8192 + 8192).contains(&(one - empty)),
        "one chunk holds {}",
        one - empty
    );
    assert_eq!(a.made(), (1, 1));
    // 100 more chunks' worth: 100 chunks
    let more = sized(100, 10);
    for _ in 0..more {
        a.alloc_growing(CHUNK_PAGES).unwrap();
    }
    let many = live() - before;
    assert_eq!(a.made(), (more as u32 + 1, if more > 62 { 2 } else { 1 }));
    assert!(
        ((more as i64 + 1) * 8192..(more as i64 + 1) * 8192 + 8192 * 2).contains(&(many - empty)),
        "{many}"
    );
    drop(a);
    assert_eq!(live(), before, "everything comes back with the allocator");
}

/// The teardown frees the chunks a slice at a time (review of IOL6, F3): `free_chunks(k)` gives back the bitmaps of k chunks and no more.
#[test]
fn chunks_are_freed_in_slices() {
    let chunks = sized(150u64, 12);
    let mut a = Iova::new(BASE, WINDOW).unwrap();
    for _ in 0..chunks {
        a.alloc_growing(CHUNK_PAGES).unwrap();
    }
    let before = live();
    let expect = |k: u64| -> i64 {
        // k chunks freed: their bitmaps, and each group whose last chunk is among them
        let groups = k / 64 + u64::from(k == chunks && !chunks.is_multiple_of(64));
        (k * CHUNK_BYTES as u64 + groups * GROUP_BYTES as u64) as i64
    };
    let mut k = 0;
    while !a.free_chunks(5) {
        k += 5;
        assert_eq!(before - live(), expect(k), "after {k} chunks");
    }
    assert_eq!(k, (chunks - 1) / 5 * 5, "{chunks} chunks in slices of 5");
    assert_eq!(before - live(), expect(chunks), "the last slice");
    assert!(a.free_chunks(5), "nothing is left");
}

#[test]
fn release_and_complete_allocate_nothing_and_alloc_needs_chunks_only_beyond_the_made() {
    let mut a = real();
    let p = a.alloc_growing(CHUNK_PAGES + 7).unwrap();
    let q = a.alloc_growing(64).unwrap();
    // under an allocator that fails every allocation, and counts the attempts: none are made
    no_alloc(|| {
        a.release(p, CHUNK_PAGES + 7).unwrap();
        a.complete(p, CHUNK_PAGES + 7).unwrap();
        // a run that fits what is made allocates nothing
        assert_eq!(a.alloc(100), Ok(p));
        a.release(p, 100).unwrap();
        a.complete(p, 100).unwrap();
        a.release(q, 64).unwrap();
        a.complete(q, 64).unwrap();
        // wrong calls change nothing and allocate nothing
        assert_eq!(a.release(q, 64), Err(IovaError::WrongState));
        assert_eq!(a.complete(q, 64), Err(IovaError::WrongState));
        assert_eq!(a.alloc(0), Err(AllocError::NoSpace));
        // a run that goes above the made chunks asks for chunks and changes nothing
        assert_eq!(a.alloc(10 * CHUNK_PAGES), Err(AllocError::NeedChunks));
        assert_eq!(
            a.alloc_with(10 * CHUNK_PAGES, &mut Spare::empty()),
            Err(AllocError::NeedChunks)
        );
    });
    let before = a.clone();
    assert_eq!(a.alloc(10 * CHUNK_PAGES), Err(AllocError::NeedChunks));
    assert_eq!(a, before);
    // a refused spare: nothing is changed
    failing(|| {
        let (c, g) = a.spare_need(10 * CHUNK_PAGES);
        let mut spare = Spare::empty();
        assert_eq!(spare.fill(c, g), Err(IovaError::NoMemory));
        assert_eq!(a.alloc_growing(10 * CHUNK_PAGES), Err(AllocError::NoMemory));
    });
    assert_eq!(a, before);
    assert_eq!(a.audit(), Ok(()));
    // with the spare made first, `alloc_with` allocates nothing, takes what the run needs and no more
    let n = 3 * CHUNK_PAGES + 5;
    let (c, g) = a.spare_need(n);
    let mut spare = Spare::empty();
    spare.fill(c, g).unwrap();
    let made = a.made();
    let r = no_alloc(|| a.alloc_with(n, &mut spare)).unwrap();
    let (uc, ug) = spare.used();
    assert_eq!(a.made().0 - made.0, uc);
    assert_eq!(a.made().1 - made.1, ug);
    assert!(uc as usize <= c && ug as usize <= g);
    assert!(r >= BASE + VECTORS);
    assert_eq!(a.audit(), Ok(()));
    drop(spare);
}

/// Whatever other calls make in between, a spare sized by `spare_need` is enough: the run above the highest chunk made needs at
/// most `ceil(n / CHUNK_PAGES)` fresh chunks, in the groups `spare_need` counts.
#[test]
fn a_spare_of_spare_need_is_always_enough() {
    let mut rng = Rng::new(5);
    for round in 0..sized(40, 5) {
        let mut a = Iova::new(1 + round, 200 * CHUNK_PAGES + 17).unwrap();
        // a ragged state: runs of random sizes, some freed
        let mut live = vec![];
        for _ in 0..12 {
            let n = 1 + rng.below(3 * CHUNK_PAGES);
            if let Ok(p) = a.alloc_growing(n) {
                live.push((p, n));
            }
        }
        for _ in 0..4 {
            if let Some((p, n)) = live.pop() {
                a.release(p, n).unwrap();
                a.complete(p, n).unwrap();
            }
        }
        let n = 1 + rng.below(70 * CHUNK_PAGES);
        let (c, g) = a.spare_need(n);
        let mut spare = Spare::empty();
        spare.fill(c, g).unwrap();
        // another call makes chunks meanwhile
        let m = 1 + rng.below(9 * CHUNK_PAGES);
        let _ = a.alloc_growing(m);
        match a.alloc_with(n, &mut spare) {
            Ok(_) | Err(AllocError::NoSpace) => {}
            Err(e) => panic!("round {round}: n {n}: {e:?} with {c} chunks and {g} groups"),
        }
        assert_eq!(a.audit(), Ok(()), "round {round}");
    }
}

// ---- step counts at two sizes ------------------------------------------------------------------------------------------------

/// The words and summaries one call looked at.
fn steps_of<T>(a: &mut Iova, f: impl FnOnce(&mut Iova) -> T) -> (T, u64) {
    let s0 = a.steps();
    let r = f(a);
    (r, a.steps() - s0)
}

#[test]
fn a_maps_search_does_not_grow_with_the_ranges_live() {
    // ticket: the 4201st 64-page alloc after 4200 live ones examines under 600 words, and the bound holds equally after 100
    let mut costs = vec![];
    for k in [sized(100, 20), sized(4200, 300)] {
        let mut a = real();
        for _ in 0..k {
            a.alloc_growing(64).unwrap();
        }
        // the next one needs no new chunk: it is a map that fits in what is made
        let (r, s) = steps_of(&mut a, |a| a.alloc(64));
        assert_eq!(r, Ok(BASE + VECTORS + 64 * k), "after {k}");
        assert!(
            s < 600,
            "after {k} live ranges the next alloc looked at {s} words"
        );
        costs.push(s);
        assert_eq!(a.audit(), Ok(()));
    }
    // at two sizes the cost differs by at most one chunk's words, not by the ranges between them (4100 more of them)
    assert!(costs[1] <= costs[0] + 512, "{costs:?}");
}

#[test]
fn full_chunks_are_skipped_by_the_room_bitmap() {
    // ticket: a 1-page alloc in a window whose first 2000 chunks are full looks at most 2000/64 + 600 words, and the same after 200
    let mut costs = vec![];
    for full in [sized(200, 20), sized(2000, 120)] {
        let mut a = Iova::new(BASE, WINDOW).unwrap();
        for _ in 0..full {
            a.alloc_growing(CHUNK_PAGES).unwrap();
        }
        assert_eq!(a.made().0 as u64, full);
        let (r, s) = steps_of(&mut a, |a| a.alloc_growing(1));
        assert_eq!(r, Ok(BASE + full * CHUNK_PAGES), "after {full} full chunks");
        assert!(s <= full / 64 + 600, "{full} full chunks: {s} words");
        costs.push(s);
        // a free page in an early chunk is found at once (`lowest` goes back down), whatever is above it
        a.release(BASE + 5 * CHUNK_PAGES + 64, 64).unwrap();
        a.complete(BASE + 5 * CHUNK_PAGES + 64, 64).unwrap();
        let (r, s) = steps_of(&mut a, |a| a.alloc(64));
        assert_eq!(r, Ok(BASE + 5 * CHUNK_PAGES + 64));
        assert!(s <= 600, "{s}");
        assert_eq!(a.audit(), Ok(()));
    }
    assert!(costs[1] <= costs[0] + sized(2000, 120) / 64, "{costs:?}");
}

#[test]
fn release_and_complete_cost_a_few_words() {
    for k in [10u64, sized(4000, 300)] {
        let mut a = real();
        let runs: Vec<u64> = (0..k).map(|_| a.alloc_growing(64).unwrap()).collect();
        let mid = runs[(k / 2) as usize];
        let ((), s) = steps_of(&mut a, |a| a.release(mid, 64).unwrap());
        assert!(s <= 4, "release of 64 pages after {k} ranges: {s}");
        let ((), s) = steps_of(&mut a, |a| a.complete(mid, 64).unwrap());
        assert!(s <= 4, "complete of 64 pages after {k} ranges: {s}");
        assert_eq!(a.alloc(64), Ok(mid), "the hole is the lowest fit");
        assert_eq!(a.audit(), Ok(()));
    }
}

/// The most common unmap, the highest of the live ranges (review of IOL6, F1): a neighbour that is the chunk's free tail (or lead) costs nothing to find.
#[test]
fn complete_next_to_the_free_tail_or_lead_costs_a_few_words() {
    let mut a = real();
    let _vectors = a.alloc_growing(2048).unwrap();
    let r1 = a.alloc(64).unwrap();
    let r2 = a.alloc(64).unwrap();
    let r3 = a.alloc(64).unwrap();
    let ((), s) = steps_of(&mut a, |a| a.release(r3, 64).unwrap());
    assert!(s <= 4, "{s}");
    let ((), s) = steps_of(&mut a, |a| a.complete(r3, 64).unwrap());
    assert!(s <= 4, "complete beside the free tail of the chunk: {s}");
    let _ = (r1, r2);
    assert_eq!(a.audit(), Ok(()));
    // beside the chunk's free lead (the first range freed, then the next: no vectors range below)
    let mut a = Iova::new(BASE, WINDOW).unwrap();
    let big = a.alloc_growing(8192).unwrap();
    let next = a.alloc(64).unwrap();
    let _live = a.alloc(64).unwrap();
    a.release(big, 8192).unwrap();
    a.complete(big, 8192).unwrap();
    a.release(next, 64).unwrap();
    // (a lead of 128 words: found by the chunk's summary, not by walking it)
    let ((), s) = steps_of(&mut a, |a| a.complete(next, 64).unwrap());
    assert!(s <= 6, "complete beside the chunk's free lead: {s}");
    assert_eq!(a.audit(), Ok(()));
}

/// A run across many chunks costs the chunks it crosses (one summary each), not their words; a run that does not fit is skipped by
/// the summaries and the search does not start over at each chunk of a long free stretch.
#[test]
fn a_run_across_free_chunks_and_a_failed_crossing_cost_summaries() {
    let mut a = Iova::new(BASE, WINDOW).unwrap();
    // 40 chunks, then free the middle 30 (a long free stretch with a tail in front and a lead behind)
    let all = a.alloc_growing(40 * CHUNK_PAGES).unwrap();
    a.release(all + 5 * CHUNK_PAGES, 30 * CHUNK_PAGES).unwrap();
    a.complete(all + 5 * CHUNK_PAGES, 30 * CHUNK_PAGES).unwrap();
    // a run of 31 chunks does not fit the stretch (30): the search crosses it once and goes above, not once per chunk
    let (r, s) = steps_of(&mut a, |a| a.alloc_growing(31 * CHUNK_PAGES));
    assert_eq!(r, Ok(all + 40 * CHUNK_PAGES));
    // (the run itself costs its words, n / 64 and two; the search costs the summaries it crosses)
    assert!(
        s < 31 * 512 + 4 * 40 + 100,
        "a failed crossing of 30 chunks and a run of 31: {s} steps"
    );
    // a run of exactly the stretch fits it, and costs its chunks' summaries
    let (r, s) = steps_of(&mut a, |a| a.alloc_growing(30 * CHUNK_PAGES));
    assert_eq!(r, Ok(all + 5 * CHUNK_PAGES));
    assert!(s < 30 * 512 + 4 * 30 + 100, "{s}");
    assert_eq!(a.audit(), Ok(()));
}

/// Chunks that have room but no run long enough are told apart by their summaries, not their words: 200 chunks with one hole of 32 pages
/// each, and a run of 64 goes above them all for the cost of a summary a chunk.
#[test]
fn chunks_with_room_but_no_long_enough_run_are_skipped_by_their_summaries() {
    for chunks in [sized(20, 8), sized(200, 40)] {
        let mut a = Iova::new(BASE, WINDOW).unwrap();
        for i in 0..chunks {
            let p = a.alloc_growing(CHUNK_PAGES).unwrap();
            assert_eq!(p, BASE + i * CHUNK_PAGES);
            a.release(p + 1000, 32).unwrap();
            a.complete(p + 1000, 32).unwrap();
        }
        assert_eq!(a.audit(), Ok(()));
        let (r, s) = steps_of(&mut a, |a| a.alloc_growing(64));
        assert_eq!(
            r,
            Ok(BASE + chunks * CHUNK_PAGES),
            "{chunks} chunks with holes of 32: the run goes above them"
        );
        assert!(
            s <= 4 * chunks + 600,
            "{chunks} chunks with holes: {s} steps (a summary a chunk, not 512 words)"
        );
        // and a run that fits a hole is the lowest one
        assert_eq!(a.alloc(32), Ok(BASE + 1000));
        assert_eq!(a.audit(), Ok(()));
    }
}

/// A chunk's `longest` is exact after every call, so no call looks at the words of more than the one chunk it cuts a run from (review of IOL6, F2): in each of
/// K chunks, a hole of 4 + 2i pages and 100 single free pages; a run of 3 + 2i pages goes into chunk i's hole and leaves the chunk's longest run at 1. A run of 2
/// afterwards skips every chunk by its summary, at the same cost whatever K.
#[test]
fn every_alloc_looks_at_one_chunk_and_the_next_skips_the_rest_by_summary() {
    let mut costs = Vec::new();
    for k in [sized(8, 4), sized(32, 8)] {
        let mut a = Iova::new(BASE, k * CHUNK_PAGES).unwrap();
        let all = a.alloc_growing(k * CHUNK_PAGES).unwrap();
        for i in 0..k {
            let c = all + i * CHUNK_PAGES;
            for j in 0..100 {
                a.release(c + 1000 + 2 * j, 1).unwrap();
                a.complete(c + 1000 + 2 * j, 1).unwrap();
            }
            let s = 4 + 2 * i;
            a.release(c + 5000, s).unwrap();
            a.complete(c + 5000, s).unwrap();
        }
        for i in 0..k {
            let (r, s) = steps_of(&mut a, |a| a.alloc(3 + 2 * i));
            assert_eq!(r, Ok(all + i * CHUNK_PAGES + 5000));
            assert!(s < 600, "the alloc into chunk {i}: {s} words");
            assert_eq!(a.audit(), Ok(()));
        }
        // chunk i now has no run of 2 beyond its single pages and the leftover of its hole (1): skipped by summaries, except the single page runs of 1 do not fit 2
        let (r, s) = steps_of(&mut a, |a| a.alloc(2));
        assert_eq!(r, Err(AllocError::NoSpace));
        assert!(s <= 2 * k + 10, "{k} chunks: {s} steps");
        costs.push(s);
    }
    assert!(costs[1] <= costs[0] * 8, "{costs:?}");
}
