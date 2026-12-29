//! FA11 (NLIM2): what a receive buffer charges is what the heap commits for it: the ring and the room made for the most
//! out-of-order ranges, all of it made with the buffer, so that no segment changes it.
use nettcp::footprint::{block_footprint, heap_footprint};
use nettcp::reasm::{max_ranges, ranges_footprint, Reasm};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Allocated less freed on this thread, as footprints, modulo 2^N (see [`since`]), and the allocations it has made.
    static LIVE: Cell<usize> = const { Cell::new(0) };
    static MADE: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every call is the system allocator's; only thread-local counters are added.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let _ = LIVE.try_with(|b| b.set(b.get().wrapping_add(block_footprint(l.size()))));
        let _ = MADE.try_with(|b| b.set(b.get() + 1));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let _ = LIVE.try_with(|b| b.set(b.get().wrapping_sub(block_footprint(l.size()))));
        System.dealloc(p, l)
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn live() -> usize {
    LIVE.with(|b| b.get())
}

/// What has been allocated and not freed since `base = live()` was read. `LIVE` is a count modulo 2^N, "below zero" on a thread
/// that has freed blocks another made (the harness's, at its start), so the difference is taken wrapping; a net free since `base`
/// is a huge number, which no comparison below passes.
fn since(base: usize) -> usize {
    live().wrapping_sub(base)
}

/// Fill the buffer with as many ranges as it keeps, then some past the bound and nearer ones, without an allocation.
fn fill(r: &mut Reasm, cap: usize) {
    let n = max_ranges(cap);
    let step = (cap - 8) / (n + 1);
    let made = MADE.with(|m| m.get());
    for i in (1..=n).rev() {
        assert!(!r.insert(i * step, &[1]).dropped_ooo);
    }
    r.insert(cap - 2, &[2]);
    r.insert(2, &[3]);
    for i in 1..n / 2 {
        r.insert(i * step, &ONES[..step.min(ONES.len())]);
    }
    assert_eq!(MADE.with(|m| m.get()), made, "an insert allocates nothing");
}

static ONES: [u8; 512] = [1; 512];

/// `held` is what a buffer of `cap` is charged for: exactly while its lists are one block each (up to about 10 MiB), and
/// above that within a page and a half of it, never over.
fn holds(held: usize, cap: usize) {
    let charge = block_footprint(cap) + ranges_footprint(max_ranges(cap));
    if cap <= 10 << 20 {
        assert_eq!(held, charge, "{cap}");
    } else {
        assert!(
            held <= charge && charge - held <= 3 * 4200,
            "{cap}: {held} of {charge}"
        );
    }
}

#[test]
fn a_buffer_charges_what_the_heap_commits_for_it_and_no_segment_changes_that() {
    for cap in [16 * 1024, 64 * 1024, 128 * 1024, 1 << 20, 6 << 20, 16 << 20] {
        let before = live();
        let mut r = Reasm::try_with_slack(cap, 0).unwrap();
        let held = since(before);
        holds(held, cap);
        assert_eq!(
            r.charged(),
            heap_footprint(cap) + ranges_footprint(max_ranges(cap))
        );
        assert!(r.charged() >= held, "{cap}");
        fill(&mut r, cap);
        assert_eq!(since(before), held, "{cap}: filled");
        // grown: the charge is the larger buffer's, and nothing of the smaller one is kept
        assert!(r.grow(cap * 2));
        holds(since(before), cap * 2);
        drop(r);
        assert_eq!(live(), before, "{cap}: freed");
    }
}

/// The counter starts just "below zero", as a thread's does that has freed a block it did not make: the measure is the same.
#[test]
fn a_count_that_starts_below_zero_measures_the_same() {
    LIVE.with(|b| b.set(0usize.wrapping_sub(64)));
    let before = live();
    let r = Reasm::try_with_slack(16 * 1024, 0).unwrap();
    holds(since(before), 16 * 1024);
    drop(r);
    assert_eq!(since(before), 0);
}

#[test]
fn a_buffer_of_nothing_holds_nothing() {
    let before = live();
    let r = Reasm::try_with_slack(0, 0).unwrap();
    assert_eq!(
        (since(before), r.charged(), Reasm::charge_of(0, 0)),
        (0, 0, 0)
    );
}

#[test]
fn the_charge_never_falls_as_a_buffer_grows() {
    let mut last = 0;
    for cap in (1..(12 << 20)).step_by(977) {
        let c = Reasm::charge_of(cap, 0);
        assert!(c >= last, "{cap}: {c} after {last}");
        last = c;
    }
}

/// The price of a small block against the heap's own classing: however many of one class are held, what `block_footprint`
/// charges for them is at least the chunks `heapcore` cuts their spans from.
#[test]
fn a_small_block_is_charged_its_share_of_a_chunk() {
    use heapcore::{kind, span_pages, Kind, CHUNK, CHUNK_PAGES, PAGE, SIZES, SMALL_MAX};
    for n in 1..=SMALL_MAX {
        let Some(Kind::Small(c)) = kind(n, 8) else {
            panic!("{n} is a small request");
        };
        let per_span = span_pages(c) * PAGE / SIZES[c];
        // as many blocks as the spans of one chunk hold, its first page being bookkeeping
        let mut blocks = 0;
        let mut pages = 1;
        while pages + span_pages(c) <= CHUNK_PAGES {
            pages += span_pages(c);
            blocks += per_span;
        }
        assert!(block_footprint(n) * blocks >= CHUNK, "{n}");
        assert!((block_footprint(n) - 1) * blocks < CHUNK, "{n}: no more");
    }
}
