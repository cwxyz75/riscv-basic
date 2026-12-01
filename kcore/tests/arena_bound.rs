//! T271 PR B (KERNEL-V1-SPEC 4.2): the kernel heap's early-boot arena (`kcore::arena`). A random sequence of requests (sizes from a byte to
//! 16 KiB, alignments up to a page) and frees, counted against an independent tally: every block handed out is aligned, inside the region and
//! clear of every other block; the high-water mark is exactly the bytes handed out plus the padding the alignments cost, never more than the
//! region; a request is refused exactly when the block would not fit, and changes nothing then; a free is counted and never reused (the
//! mark never falls). Mutation: drop the fit check in `Arena::take` (blocks past the region are caught here).

use kcore::arena::Arena;

mod common;
use common::Rng;

#[test]
fn the_arena_stays_inside_its_bound_and_never_reuses_a_block() {
    for seed in 0..200u64 {
        let mut rng = Rng::new(seed);
        let cap = 4096 * (1 + rng.below(64) as usize);
        let base = 0x8020_0000usize + 8 * rng.below(512) as usize; // (8-aligned, like a `.bss` array of words)
        let mut a = Arena::new(cap);
        let mut blocks: Vec<(usize, usize, usize)> = Vec::new(); // (offset, size, align)
        let (mut frees, mut freed) = (0usize, 0usize);
        let mut refused = 0usize;
        for step in 0..400 {
            let ctx = format!("seed {seed} step {step}");
            if !blocks.is_empty() && rng.chance(25) {
                let (_, size, _) = blocks[rng.below(blocks.len() as u64) as usize];
                let used = a.used();
                a.give(size);
                frees += 1;
                freed += size;
                assert_eq!(a.used(), used, "{ctx}: a free gives nothing back");
                continue;
            }
            let size = 1 + rng.below(16 * 1024) as usize;
            let align = 1usize << rng.below(13);
            let before = a.used();
            // the independent tally: where the next block must start, and whether it fits
            let start = (base + before).next_multiple_of(align) - base;
            let fits = start + size <= cap;
            match a.take(base, size, align) {
                Some(off) => {
                    assert!(fits, "{ctx}: a block past the region");
                    assert_eq!(off, start, "{ctx}: the block is the next one, aligned");
                    assert_eq!((base + off) % align, 0, "{ctx}: aligned to {align}");
                    assert!(
                        a.holds(off) && off + size <= cap,
                        "{ctx}: inside the region"
                    );
                    for &(o, s, _) in &blocks {
                        assert!(off >= o + s || off + size <= o, "{ctx}: blocks overlap");
                    }
                    assert_eq!(a.used(), off + size, "{ctx}: the mark is the block's end");
                    blocks.push((off, size, align));
                }
                None => {
                    assert!(!fits, "{ctx}: a block that fits was refused");
                    assert_eq!(a.used(), before, "{ctx}: a refusal changes nothing");
                    refused += 1;
                }
            }
            assert!(a.used() <= a.cap(), "{ctx}: the mark is inside the region");
        }
        assert_eq!(a.frees(), (frees, freed), "seed {seed}");
        assert_eq!(a.refused(), refused, "seed {seed}");
        // the mark is what was handed out plus the padding: the blocks laid end to end with their alignment, from the start
        let mut at = 0usize;
        for &(o, s, al) in &blocks {
            at = (base + at).next_multiple_of(al) - base;
            assert_eq!(o, at, "seed {seed}: no block is reused or skipped");
            at += s;
        }
        assert_eq!(a.used(), at, "seed {seed}");
    }
}

#[test]
fn a_bad_alignment_or_an_overflowing_request_is_refused() {
    let mut a = Arena::new(4096);
    assert_eq!(a.take(0x1000, 16, 3), None);
    assert_eq!(a.take(0x1000, usize::MAX, 8), None);
    assert_eq!(a.take(usize::MAX - 4, 16, 4096), None);
    assert_eq!(a.used(), 0);
    assert_eq!(a.refused(), 3);
    assert_eq!(
        a.take(0x1000, 0, 1),
        Some(0),
        "a zero-sized request takes a byte"
    );
    assert_eq!(a.used(), 1);
}
