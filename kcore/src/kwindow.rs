//! The kernel-stack window: how big it is, where it goes, and how many frames its page tables and stacks hold (T227, OD293).
//!
//! **Size and place (OD289, OD293).** The window holds one 32 KiB slot for every user thread the backstop allows (RAM / 64 KiB,
//! `limits::Backstops`) and [`kernel_slots`] more for the kernel's own threads, so the thread backstop is the only limit on user threads and there is no second
//! cap. It is sized at boot from the RAM the kernel found ([`slots_for_ram`]) and placed at a random whole GiB inside the region the layout gives it
//! (`abi::layout::KSTACK_REGION_BASE`, 64 GiB: [`window_at`]; KASLR, HD3), so its base and size are values of the boot, not constants of the ABI. A machine of
//! the 64 GiB the direct map reaches has a window of 33 GiB, which leaves 32 positions.
//!
//! **Frames.** The window's top-level page-table entries are made when the window is (one level-1 table for each GiB it spans: the user address spaces
//! copy the kernel half's top-level entries, so they must exist before any is made, OD41); the level-0 tables and the stack pages are made as
//! slots are first used, and the tables are kept for good ([`stack_window`]).

use abi::layout::{KSTACK_REGION_BASE, KSTACK_REGION_SIZE, KSTACK_SLOT_BYTES};

/// Bytes of a top-level slot of the kernel half (one level-1 table covers it).
pub const GIB: u64 = 1 << 30;

/// The kernel threads that have a stack in the window, counted by what creates them (OD294): the idle thread of the boot hart (the other harts idle on
/// their boot stacks), the first thread of the program the boot loader starts as the first user process (the kernel makes it itself), and the serial
/// bridge the interactive console starts beside it (the release kernel runs it too), the collector (KSC6, OD297: made at boot, before the first user thread) and the three deferred-work workers (ODV1).
/// Each is a variant of [`BootKthread`], and the kernel makes none without one (`thread::spawn_boot`; `scripts/check_docs.py` refuses any other creation
/// of a kernel thread outside the self-tests): [`BOOT_THREADS`] is the number of variants, so a new boot thread cannot be made without a slot for it
/// (SFU2, OD303: the collector made the fourth thread while the constant, written by hand, stayed 3, and only the release smoke noticed). In a kernel with its
/// self-tests the threads those start, at most [`SELF_TEST_THREADS`] at once. No user call makes a kernel thread, and a user thread's stack is not one of these (it is counted
/// against the thread backstop, `kslots::Kind`), so these slots are never taken by a user pattern, and a kernel thread's creation never fails for want of
/// a slot.
pub const BOOT_THREADS: u64 = BootKthread::ALL.len() as u64;

/// Declares [`BootKthread`] and its list in one place, so that the count is the list's length.
macro_rules! boot_kthreads {
    ($($(#[$doc:meta])* $variant:ident),+ $(,)?) => {
        /// A kernel thread the boot makes (each has a slot in the window's kernel part: [`BOOT_THREADS`]).
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum BootKthread {
            $($(#[$doc])* $variant),+
        }
        impl BootKthread {
            /// Every boot kernel thread.
            pub const ALL: &'static [BootKthread] = &[$(BootKthread::$variant),+];
        }
    };
}

boot_kthreads! {
    /// The idle thread of the boot hart.
    BootIdle,
    /// The first thread of a program the boot loader starts (`user::start`: the first process at boot, and a test kernel's programs one at a time).
    FirstUser,
    /// The thread that carries the interactive console's bytes between the serial port and the first program.
    SerialBridge,
    /// The collector (KSC6, OD297).
    Collector,
    /// The deferred-work workers (ODV1): the device worker (destructions, vector settling, moves), the memory worker and the teardown worker, one thread
    /// each, machine-wide, made at boot beside the collector.
    DeviceWorker,
    MemoryWorker,
    TeardownWorker,
}

impl BootKthread {
    /// Is it made with the first user thread or after it, rather than before (the boot hart's idle thread and the collector are in place before the first
    /// user thread)? No wildcard: a new variant must say.
    pub const fn with_first_user(self) -> bool {
        match self {
            BootKthread::BootIdle
            | BootKthread::Collector
            | BootKthread::DeviceWorker
            | BootKthread::MemoryWorker
            | BootKthread::TeardownWorker => false,
            BootKthread::FirstUser | BootKthread::SerialBridge => true,
        }
    }
}

/// The boot kernel threads in place before the first user thread, which a kernel with no self-test thread left alive has exactly when the first user program is
/// about to start (`kstack::kernel_in_use`).
pub const BOOT_THREADS_BEFORE_FIRST_USER: u64 = before_first_user(BootKthread::ALL);

#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a count of a handful of variants
const fn before_first_user(list: &[BootKthread]) -> u64 {
    match list {
        [] => 0,
        [first, rest @ ..] => {
            (if first.with_first_user() { 0 } else { 1 }) + before_first_user(rest)
        }
    }
}
/// The kernel threads a test kernel's self-tests have at once, at most: the largest set is a thread for each hart of a test machine (the matrix runs one to four; the self-tests are for those, and a larger machine runs the release kernel's boot) beside a dozen others,
/// twice over. A debug kernel's assertion in `kstack::alloc` stops on the first kernel stack refused.
pub const SELF_TEST_THREADS: u64 = 128;

/// The slots of the window for kernel threads' stacks: [`BOOT_THREADS`], and in a kernel with self-tests ([`SELF_TEST_THREADS`] more).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: two small constants
pub fn kernel_slots(self_tests: bool) -> u64 {
    BOOT_THREADS + if self_tests { SELF_TEST_THREADS } else { 0 }
}

/// The slots of the window for user threads' stacks: the user-thread backstop (RAM / 64 KiB, at least `abi::limits::MAX_USER_THREADS`, as
/// `limits::Backstops::for_ram` has it). A user thread's stack is counted until it is reaped, so the threads that live and those that ended and are not
/// reaped yet together never pass it.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: ram >> 16 is below 2^48
pub fn user_slots(ram: u64) -> u64 {
    (ram >> 16).max(abi::limits::MAX_USER_THREADS as u64)
}

/// The slots of the window of a machine with `ram` bytes of memory: [`user_slots`] and [`kernel_slots`].
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: both parts are far below 2^40
pub fn slots_for_ram(ram: u64, self_tests: bool) -> u64 {
    user_slots(ram) + kernel_slots(self_tests)
}

/// The GiB of top-level slots a window of `slots` slots spans (one level-1 table each).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: slots below 2^40, so the product is below 2^55
pub fn gibs(slots: u64) -> u64 {
    (slots * KSTACK_SLOT_BYTES).div_ceil(GIB).max(1)
}

/// The places a window of `slots` slots can start at in the region (whole GiB; 0 when it does not fit: it always does for a machine the direct map
/// reaches, `slots_for_ram` of 64 GiB).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: gibs(slots) is checked against the region first
pub fn positions(slots: u64) -> u64 {
    let g = gibs(slots);
    if g > KSTACK_REGION_SIZE / GIB {
        0
    } else {
        KSTACK_REGION_SIZE / GIB - g + 1
    }
}

/// The kernel-stack window: its first address and its slot count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub base: u64,
    pub slots: u64,
}

impl Window {
    /// One past the last byte of the last slot.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a window made by `window_at` ends inside the region, below 2^64
    pub fn end(&self) -> u64 {
        self.base + self.slots * KSTACK_SLOT_BYTES
    }

    /// Is `va` in a slot of the window?
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: va >= base is checked first
    pub fn contains(&self, va: u64) -> bool {
        va >= self.base && va - self.base < self.slots * KSTACK_SLOT_BYTES
    }

    /// The GiB of top-level slots the window spans.
    pub fn gibs(&self) -> u64 {
        gibs(self.slots)
    }
}

/// The window of `slots` slots at position `pick` (below [`positions`]) of the region: `pick` whole GiB above the region's start. `None` when `pick` is
/// out of range.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: pick < positions(slots), so the window ends inside the region
pub fn window_at(slots: u64, pick: u64) -> Option<Window> {
    if pick >= positions(slots) {
        return None;
    }
    Some(Window {
        base: KSTACK_REGION_BASE + pick * GIB,
        slots,
    })
}

/// Bytes a level-0 table spans (512 pages of 4 KiB).
const SPAN0: u64 = 2 * 1024 * 1024;

/// The frames the stack window holds when `made` slots were made (slots `0..made`) and `mapped` of them hold their frames, each slot
/// `slot_bytes` long with `stack_pages` pages mapped at its top while it holds frames, in a window of `gibs` GiB that starts on a GiB boundary (a
/// level-1 table covers each; they are made with the window, before the first slot, OD293): the mapped slots' stack pages, the `gibs` level-1 tables, and
/// one level-0 table per 2 MiB of slots made. A trimmed slot (T303) gives its pages back and keeps its tables: kernel table frames are never freed.
/// `slot_bytes` divides 2 MiB (the kernel's is 32 KiB: 64 slots a table). 0 until the first slot is made (the level-1 tables are made with the window, just before it).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: mapped <= made <= the window's slot count, stack_pages a handful, slot_bytes a power of two dividing 2 MiB
pub fn stack_window(made: u64, mapped: u64, stack_pages: u64, slot_bytes: u64, gibs: u64) -> u64 {
    if made == 0 {
        return 0;
    }
    mapped * stack_pages + gibs + made.div_ceil(SPAN0 / slot_bytes)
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
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: proof harnesses over bounded values (at most 130 slots) of the kernel's windows
mod proofs {
    use super::*;

    /// The level-0 tables a sorted run of page addresses needs, counted the way a walk would find them: one for each new 2 MiB span the run enters (the
    /// formula's independent oracle for them; the level-1 tables are made with the window, one for each GiB of it, and the proof adds them).
    #[derive(Default)]
    struct Spans {
        last0: Option<u64>,
        tables: u64,
    }

    impl Spans {
        fn add(&mut self, va: u64) {
            if self.last0 != Some(va >> 21) {
                self.last0 = Some(va >> 21);
                self.tables += 1;
            }
        }
    }

    const STACK_BASE: u64 = 0xffff_ffe0_0000_0000; // (abi::layout::KSTACK_REGION_BASE: the first position of a window)

    /// The stack formula, for the kernel's slot geometry (32 KiB slots, four pages at the top), for every slot count up to 130 (two level-0
    /// tables and two slots more: none, one, a table's worth, one more, and past the second), any window of one to three GiB (the level-1 tables
    /// are the window's, made first) and every choice of which of the slots are trimmed (T303: a window with holes). The pages of every slot made are
    /// generated one by one, four per slot, and fed to the span count: a trimmed slot's tables stay (they were built when it was made and are never
    /// freed), its pages are not counted.
    #[kani::proof]
    #[kani::unwind(131)]
    fn the_stack_formula_counts_every_frame_the_slots_map() {
        let made: u64 = kani::any();
        kani::assume(made <= 130);
        let gibs: u64 = kani::any();
        kani::assume(gibs >= 1 && gibs <= 3);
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
        let level1 = if made == 0 { 0 } else { gibs };
        assert_eq!(
            stack_window(made, mapped, pages, slot, gibs),
            leaves + c.tables + level1
        );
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

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    /// The sizing: a slot for every thread the backstop allows (RAM / 64 KiB) and the kernel's few, and the window fits the region with room to move.
    #[test]
    fn the_window_holds_a_slot_for_every_thread_the_backstop_allows() {
        for ram in [256 * MIB, 4 * GIB, 64 * GIB] {
            let threads = crate::limits::Backstops::for_ram(ram, usize::MAX).user_threads as u64;
            let slots = slots_for_ram(ram, true);
            assert_eq!(threads, ram / (64 * 1024), "RAM / 64 KiB at {ram}");
            assert_eq!(user_slots(ram), threads);
            assert_eq!(slots, threads + BOOT_THREADS + SELF_TEST_THREADS);
            assert_eq!(slots_for_ram(ram, false), threads + BOOT_THREADS);
            let w = window_at(slots, 0).expect("it fits the region");
            assert_eq!(w.base, KSTACK_REGION_BASE);
            assert!(w.end() <= KSTACK_REGION_BASE + KSTACK_REGION_SIZE);
            assert!(positions(slots) >= 32, "a window of {slots} slots can move");
        }
        // the boot's kernel threads: idle, the first program, the serial bridge and the collector (a release kernel has no others, and boots with exactly these)
        assert_eq!(BOOT_THREADS, BootKthread::ALL.len() as u64);
        assert_eq!(BOOT_THREADS, 7);
        assert_eq!(BOOT_THREADS_BEFORE_FIRST_USER, 5);
        assert_eq!(user_slots(256 * MIB), 4096);
        assert_eq!(user_slots(4 * GIB), 65536);
        assert_eq!(user_slots(64 * GIB), 1 << 20);
        // (a small machine keeps the old backstop's floor)
        assert_eq!(
            slots_for_ram(16 * MIB, false),
            abi::limits::MAX_USER_THREADS as u64 + BOOT_THREADS
        );
        // the machine the direct map reaches at most
        assert_eq!(gibs(slots_for_ram(64 * GIB, true)), 33);
        assert_eq!(positions(slots_for_ram(64 * GIB, true)), 32);
    }

    /// Every position keeps the window in the region, on a GiB and so on a slot boundary, clear of the direct map and the self-test region.
    #[test]
    fn every_position_fits_the_region_and_a_slot_boundary() {
        use abi::layout::{DIRECT_BASE, DIRECT_MAP_PHYS_LIMIT, LAZY_TEST_BASE};
        for ram in [16 * MIB, 256 * MIB, 4 * GIB, 64 * GIB] {
            let slots = slots_for_ram(ram, true);
            for pick in 0..positions(slots) {
                let w = window_at(slots, pick).unwrap();
                assert_eq!(w.base % GIB, 0);
                assert_eq!(w.base % KSTACK_SLOT_BYTES, 0);
                assert!(w.base >= DIRECT_BASE + (64 << 30) + DIRECT_MAP_PHYS_LIMIT);
                assert!(w.end() <= LAZY_TEST_BASE, "ram {ram} pick {pick}");
                assert_eq!(w.gibs(), gibs(slots));
                assert!(w.contains(w.base) && w.contains(w.end() - 1));
                assert!(!w.contains(w.base - 1) && !w.contains(w.end()));
            }
            assert_eq!(window_at(slots, positions(slots)), None);
        }
    }

    /// A window too big for the region has no position (the machine is bigger than the direct map reaches).
    #[test]
    fn a_window_that_does_not_fit_has_no_place() {
        let slots = slots_for_ram(128 * GIB, true);
        assert_eq!(positions(slots), 0);
        assert_eq!(window_at(slots, 0), None);
    }

    /// The frames: the level-1 tables of every GiB are in from the first slot, and a level-0 table for each 64 slots made.
    #[test]
    fn the_formula_counts_a_level_one_table_for_each_gib() {
        assert_eq!(stack_window(0, 0, 4, 32 * 1024, 33), 0);
        assert_eq!(stack_window(1, 1, 4, 32 * 1024, 1), 4 + 1 + 1);
        assert_eq!(stack_window(1, 1, 4, 32 * 1024, 33), 4 + 33 + 1);
        assert_eq!(stack_window(65, 0, 4, 32 * 1024, 2), 2 + 2);
    }
}
