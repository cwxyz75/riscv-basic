//! How many frames a window of the kernel's page table holds (T227): the formulas the leak oracle adds to the free count, for the kernel-stack
//! window (slots made, each with its stack pages at the top of the slot while it holds frames; a trimmed slot keeps only the tables above it,
//! T303) and the grown heap (pages mapped from the window's base up). Pure arithmetic, proved by Kani against a page-by-page count of the tables
//! those mappings need, for every value up to a bound (130 slots, with any of them trimmed, and 1100 pages: every case of the rounding; the
//! formulas are linear past it) (`cargo kani -p kcore`, by hand: OD177, OD182), and checked in the kernel, at the real values, against a walk of
//! the real table (`PageTable::frames_in_range`).

/// Bytes a level-0 table spans (512 pages of 4 KiB).
const SPAN0: u64 = 2 * 1024 * 1024;

/// The frames the stack window holds when `made` slots were made (slots `0..made`) and `mapped` of them hold their frames, each slot
/// `slot_bytes` long with `stack_pages` pages mapped at its top while it holds frames, in a window that one level-1 table covers and that starts
/// on a 2 MiB boundary: the mapped slots' stack pages, the level-1 table, and one level-0 table per 2 MiB of slots made. A trimmed slot (T303)
/// gives its pages back and keeps its tables: kernel table frames are never freed. `slot_bytes` divides 2 MiB (the kernel's is 32 KiB: 64 slots
/// a table).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: mapped <= made <= the window's slot count, stack_pages a handful, slot_bytes a power of two dividing 2 MiB
pub fn stack_window(made: u64, mapped: u64, stack_pages: u64, slot_bytes: u64) -> u64 {
    if made == 0 {
        return 0;
    }
    mapped * stack_pages + 1 + made.div_ceil(SPAN0 / slot_bytes)
}

/// The frames a grown heap of `pages` pages holds, mapped from the start of a window that one level-1 table covers and that starts on a
/// 2 MiB boundary: the pages, the level-1 table, and one level-0 table per 2 MiB.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: pages is at most the window's page count
pub fn heap_window(pages: u64) -> u64 {
    if pages == 0 {
        0
    } else {
        pages + 1 + pages.div_ceil(512)
    }
}

/// How many words of a kernel stack the free poisons (T164), counted from its lowest word: the whole stack (`words` words from `bottom`),
/// unless the stack pointer `sp` of the code that frees it is inside the stack (a thread freeing the stack it runs on: a premature free,
/// or the `fault-early-reap` control), in which case only the words wholly below `sp - margin` (the frames the freeing call is still
/// using, and the ones it is about to push, are above that line). So the poisoned range never covers a live frame of the caller.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: every subtraction is guarded by the comparison before it; the division is by 8
pub fn poison_words(bottom: u64, words: u64, sp: u64, margin: u64) -> u64 {
    let Some(top) = words.checked_mul(8).and_then(|b| bottom.checked_add(b)) else {
        return 0;
    };
    if sp < bottom || sp > top {
        return words;
    }
    let line = sp.saturating_sub(margin);
    if line <= bottom {
        0
    } else {
        (line - bottom) / 8
    }
}

#[cfg(kani)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: proof harnesses over bounded values (at most 130 slots, 1100 pages) of the kernel's windows
mod proofs {
    use super::*;

    /// The tables a sorted run of page addresses needs, counted the way a walk would find them: a level-0 table for each new 2 MiB
    /// span the run enters, and a level-1 table for each new 1 GiB span (the formulas' independent oracle).
    #[derive(Default)]
    struct Spans {
        last0: Option<u64>,
        last1: Option<u64>,
        tables: u64,
    }

    impl Spans {
        fn add(&mut self, va: u64) {
            if self.last0 != Some(va >> 21) {
                self.last0 = Some(va >> 21);
                self.tables += 1;
            }
            if self.last1 != Some(va >> 30) {
                self.last1 = Some(va >> 30);
                self.tables += 1;
            }
        }
    }

    const STACK_BASE: u64 = 0xffff_ffe0_0000_0000; // (abi::layout::KSTACK_WINDOW_BASE)
    const HEAP_BASE: u64 = 0xffff_ffe8_0000_0000; // (abi::layout::HEAP_WINDOW_BASE)

    /// The stack formula, for the kernel's slot geometry (32 KiB slots, four pages at the top), for every slot count up to 130 (two level-0
    /// tables and two slots more: none, one, a table's worth, one more, and past the second) and every choice of which of them are trimmed (T303:
    /// a window with holes). The pages of every slot made are generated one by one, four per slot, and fed to the same span count as the heap's:
    /// a trimmed slot's tables stay (they were built when it was made and are never freed), its pages are not counted.
    #[kani::proof]
    #[kani::unwind(131)]
    fn the_stack_formula_counts_every_frame_the_slots_map() {
        let made: u64 = kani::any();
        kani::assume(made <= 130);
        // (bit s % 64 of word s / 64: slot s holds its frames)
        let holds: [u64; 3] = kani::any();
        let (slot, pages) = (32 * 1024u64, 4u64);
        let mut c = Spans::default();
        let (mut s, mut leaves, mut mapped) = (0, 0, 0);
        while s < made {
            let top = STACK_BASE + s * slot + slot;
            c.add(top - 4 * 4096);
            c.add(top - 3 * 4096);
            c.add(top - 2 * 4096);
            c.add(top - 4096);
            if holds[(s / 64) as usize] >> (s % 64) & 1 == 1 {
                leaves += pages;
                mapped += 1;
            }
            s += 1;
        }
        assert_eq!(stack_window(made, mapped, pages, slot), leaves + c.tables);
    }

    /// The heap formula for every page count up to 1100 (two level-0 tables and a part of a third).
    #[kani::proof]
    #[kani::unwind(1102)]
    fn the_heap_formula_counts_every_frame_the_window_maps() {
        let pages: u64 = kani::any();
        kani::assume(pages <= 1100);
        let mut c = Spans::default();
        let mut k = 0;
        while k < pages {
            c.add(HEAP_BASE + k * 4096);
            k += 1;
        }
        assert_eq!(heap_window(pages), pages + c.tables);
    }

    /// T164: the poisoned words of a freed stack never reach a live frame of the code that freed it. For every stack (8-aligned, up to
    /// 4096 words, anywhere it fits), every stack pointer and every margin up to a page: with `sp` inside the stack, the poisoned words
    /// end at or below `sp - margin` (and inside the stack); with `sp` outside it, the whole stack is poisoned.
    #[kani::proof]
    fn the_poison_of_a_freed_stack_never_covers_the_callers_frames() {
        let bottom: u64 = kani::any();
        let words: u64 = kani::any();
        let sp: u64 = kani::any();
        let margin: u64 = kani::any();
        kani::assume(bottom % 8 == 0 && words <= 4096 && margin <= 4096);
        kani::assume(bottom.checked_add(words * 8 + 8 + 4096).is_some());
        let top = bottom + words * 8;
        let n = poison_words(bottom, words, sp, margin);
        assert!(n <= words);
        if sp >= bottom && sp <= top {
            assert!(n == 0 || bottom + n * 8 + margin <= sp);
            // (and it is the most it may be: one more word would reach the line)
            assert!(bottom + (n + 1) * 8 + margin > sp || n == words);
        } else {
            assert_eq!(n, words);
        }
    }
}
