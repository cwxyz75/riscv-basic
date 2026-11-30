//! Kernel stacks from frames (slice T, T-SPEC.md section 4). A kernel thread's stack is four frames
//! mapped into a window of its own (`abi::layout::KSTACK_WINDOW_BASE`), at the top of a 32 KiB slot whose
//! lower half stays **unmapped**: a stack that overflows runs into the guard and faults, and the trap
//! entry (`trap.rs`) recognises that and stops with a report on a per-hart emergency stack instead of
//! corrupting a neighbour. Stacks no longer come out of the kernel heap.
//!
//! A slot keeps its frames and its mapping for ever once made: freeing a stack puts the slot on a free
//! list, so a stale translation on another hart can never point a reused slot at the wrong frame, and
//! creating a thread after the first few costs no frame traffic. (Returning frames needs a shootdown;
//! a later step can add it.) The first slot is made at boot, so the window's top-level page-table entry
//! exists before the kernel half is snapshotted (OD41).
//!
//! **Poison (T164).** Because a freed stack stays mapped, a thread still running on a stack that was freed under it, or a stack handed
//! out to two threads, would go unnoticed: the memory is intact. So a kernel with debug assertions (or the `kstack-poison` feature)
//! fills a stack with [`POISON`] when it is freed, its guard words included (all of it, or only the words below the freeing code's own
//! frames when it frees the stack it runs on, `kcore::kwindow::poison_words`), records with the slot how many words it filled, and
//! checks every one of them when the slot is handed out again: a word that changed stops the kernel ("kernel stack slot N was written
//! after it was freed"). The `fault-early-reap` control is that bug, planted.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::unreachable
)] // KT3 (KERNEL-V1-SPEC 7.4): no panic a program can cause; remaining sites carry `#[allow] // INVARIANT:` (scripts/kernel_allows.py)

use abi::layout::{KSTACK_BYTES, KSTACK_SLOT_BYTES, KSTACK_WINDOW_BASE, KSTACK_WINDOW_SIZE};
use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};
use kcore::frame::PAGE_SIZE;
use kcore::pagetable::Perms;

const PAGES: u64 = KSTACK_BYTES / PAGE_SIZE;
/// How many slots the window holds.
pub const MAX_SLOTS: u32 = (KSTACK_WINDOW_SIZE / KSTACK_SLOT_BYTES) as u32;

struct Slots {
    /// The next slot never used.
    next: u32,
    /// Slots whose stacks are free (their frames stay mapped), each with the count of words its free poisoned (0 in a kernel without
    /// the poison). Its capacity is kept at `next` or more (`make_slot`), so the push of a free never allocates.
    free: Vec<(u32, u32)>,
    /// How many times a slot could not be made for want of memory (`debug_stat` 221, T160: the suite's frame-drain test checks that its
    /// refusal came from here).
    refused: u64,
    /// Kernel threads' slots made while the commit had no room for them (T255): the reserve has room for `RESERVE_KERNEL_THREADS` of them
    /// (`kcore::limits::kernel_reserve_frames`), and a debug kernel stops at one more rather than let the frame ledger's L4 fail later.
    over_commit: u64,
}

/// Whether this kernel poisons freed stacks (T164): every kernel with debug assertions, and any built with `kstack-poison`.
pub const POISONS: bool = cfg!(any(debug_assertions, feature = "kstack-poison"));

/// What a freed stack is filled with: neither 0 (a fresh stack) nor the guard's canary (`thread::CANARY`), and not an address.
pub const POISON: u64 = 0xf4ee_d57a_c4f4_ee00;

/// The bytes below the freeing code's stack pointer that a stack freed by the code running on it keeps unpoisoned: room for the frames
/// the poison loop's own callees push in an unoptimised build (the pointer arithmetic and the volatile write, with their debug checks),
/// with plenty to spare; the `Drop` and the push to the free list are above the line already.
const POISON_MARGIN: u64 = 1024;

/// The slot allocator, under its own lock (class `KSTACK`, instance 0; the kernel page table's lock, `kmem::KPT`, is instance 1 and comes after it).
static SLOTS: klock::Spin<Slots, crate::bkl::Machine> = klock::Spin::new(
    klock::Class::Kstack,
    0,
    Slots {
        next: 0,
        free: Vec::new(),
        refused: 0,
        over_commit: 0,
    },
);

/// The slot state.
fn slots() -> klock::Guard<'static, Slots, crate::bkl::Machine> {
    SLOTS.lock()
}

/// One kernel stack: a slot of the window. Dereferences to the stack's words (lowest address first).
pub struct KStack {
    slot: u32,
}

impl KStack {
    /// The lowest address of the usable stack (just above the guard).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: slot_base is inside the kernel-stack window, so adding a stack's size stays a kernel address
    pub fn bottom(&self) -> usize {
        slot_base(self.slot) as usize + KSTACK_BYTES as usize
    }

    /// One past the highest address of the stack: where the stack pointer starts.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: slot_base is inside the kernel-stack window, so adding a stack's size stays a kernel address
    pub fn top(&self) -> usize {
        self.bottom() + KSTACK_BYTES as usize
    }
}

#[allow(clippy::arithmetic_side_effects)] // INVARIANT: slot < the window's slot count (the allocator hands out indices below it)
fn slot_base(slot: u32) -> u64 {
    KSTACK_WINDOW_BASE + u64::from(slot) * KSTACK_SLOT_BYTES
}

impl Deref for KStack {
    type Target = [u64];
    fn deref(&self) -> &[u64] {
        // SAFETY: the slot's four stack pages are mapped read-write for as long as the kernel runs (slots are never unmapped) and the pointer is page-aligned, so the
        // reads are valid. Exclusive ownership of the contents does NOT hold while a thread runs on this stack: `stacks_intact`, the switch path and `current_stack_use`
        // form this slice while the thread (or another hart's thread) writes the live frames; only the guard words and the words below the live frames are
        // read in those uses, which is harmless in practice and not sound by the letter of the aliasing rules (T242).
        unsafe {
            core::slice::from_raw_parts(self.bottom() as *const u64, KSTACK_BYTES as usize / 8)
        }
    }
}

impl DerefMut for KStack {
    fn deref_mut(&mut self) -> &mut [u64] {
        // SAFETY: as in `deref`; `&mut self` makes the access exclusive.
        unsafe {
            core::slice::from_raw_parts_mut(self.bottom() as *mut u64, KSTACK_BYTES as usize / 8)
        }
    }
}

impl Drop for KStack {
    fn drop(&mut self) {
        let slot = self.slot;
        let poisoned = poison(self.bottom());
        LIVE.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
        // (no allocation: `make_slot` keeps the capacity at the slot count, and every slot is either live or on this list)
        slots().free.push((slot, poisoned));
    }
}

/// Fill a freed stack (its lowest word at `bottom`) with [`POISON`]: the whole stack, or the words below this frame less
/// [`POISON_MARGIN`] when it is the stack this code runs on. Returns the count of words filled (0 in a kernel without the poison).
#[inline(never)] // (its own frame, so the stack pointer read here is below the caller's frames)
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: i < n <= the stack's word count, so bottom + 8 * i is a word of the stack
fn poison(bottom: usize) -> u32 {
    if !POISONS {
        return 0;
    }
    let words = KSTACK_BYTES / 8;
    let n = kcore::kwindow::poison_words(
        bottom as u64,
        words,
        crate::arch::stack_pointer() as u64,
        POISON_MARGIN,
    );
    let at = bottom as *mut u64;
    for i in 0..n as usize {
        // SAFETY: the slot's stack pages stay mapped read-write for good (slots are never unmapped) and `i` is below the stack's word
        // count; the stack is being freed, so nothing may use these words now except a thread that is still running on it, which is the
        // bug this detects, and below this frame's stack pointer less the margin (`poison_words`), so not this code's own frames.
        unsafe { core::ptr::write_volatile(at.add(i), POISON) };
    }
    n as u32
}

/// Check the `n` poisoned words of a freed stack (at `bottom`, in slot `slot`) as it is handed out again: a word that is no longer
/// [`POISON`] was written after the free (a thread ran on a freed stack, or one stack was handed to two threads), and the kernel stops.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: i < n <= the stack's word count, so bottom + 8 * i is a word of the stack
fn check_poison(slot: u32, bottom: usize, n: u32) {
    let at = bottom as *const u64;
    for i in 0..n as usize {
        // SAFETY: as in `poison`: a word of the slot's stack, mapped for good; the slot is now this caller's alone (just taken from the
        // free list), unless a thread still runs on it, which is what the check is for. A volatile read, so every word is read.
        let w = unsafe { core::ptr::read_volatile(at.add(i)) };
        if w != POISON {
            poison_broken(slot, i, n, w);
            return;
        }
    }
}

/// A poisoned word of slot `slot` changed: stop the kernel, unless the self-test armed the catch for that slot (then it is recorded).
#[allow(clippy::panic)]
// INVARIANT: a freed kernel stack was written: a thread ran on a stack after its free, or a stack was handed out twice; nothing a program can cause, and nothing to recover
#[cold]
fn poison_broken(slot: u32, word: usize, n: u32, value: u64) {
    #[cfg(not(feature = "release"))]
    {
        let armed = u64::from(slot).wrapping_add(1) << 32;
        let hit = armed | (word as u64).wrapping_add(1);
        if CATCH
            .compare_exchange(
                armed,
                hit,
                core::sync::atomic::Ordering::SeqCst,
                core::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
        {
            return;
        }
    }
    panic!(
        "kernel stack slot {slot} was written after it was freed (word {word} of the {n} poisoned is {value:#x})"
    );
}

/// The self-test's catch (`a_freed_stack_that_is_written_is_caught`): 0 off; (slot + 1) << 32 armed for that slot; with the word it caught + 1
/// in the low half once it has caught one (and then disarmed: a second broken poison stops the kernel as usual).
#[cfg(not(feature = "release"))]
static CATCH: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// (self-test) The next broken poison found in `slot` is recorded instead of stopping the kernel; once, and for that slot only.
#[cfg(not(feature = "release"))]
pub fn catch_poison(slot: u32) {
    CATCH.store(
        u64::from(slot).wrapping_add(1) << 32,
        core::sync::atomic::Ordering::SeqCst,
    );
}

/// (self-test) Disarm the catch; the word it caught, if any.
#[cfg(not(feature = "release"))]
pub fn caught_poison() -> Option<usize> {
    let w = CATCH.swap(0, core::sync::atomic::Ordering::SeqCst) & 0xffff_ffff;
    w.checked_sub(1).map(|w| w as usize)
}

/// Make a slot with frames: map the four stack pages of the next unused slot. `None` if the window is
/// full or no frames (or page-table frames) are left; nothing is changed then.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: i < PAGES indexes the frames array of PAGES entries; the addresses are inside the kernel-stack window; the slot counter is far below u32::MAX
fn make_slot(s: &mut Slots) -> Option<u32> {
    if s.next >= MAX_SLOTS {
        return None;
    }
    // (room on the free list for every slot that will exist, so that freeing a stack never allocates: `Drop`)
    if s.free
        .try_reserve(s.next as usize + 1 - s.free.len())
        .is_err()
    {
        s.refused = s.refused.saturating_add(1);
        return None;
    }
    let slot = s.next;
    let _kpt = crate::kmem::KPT.lock();
    let mut frames = [0u64; PAGES as usize];
    if !slot_frames(&mut frames) || !map_slot(slot, &frames) {
        s.refused = s.refused.saturating_add(1);
        return None;
    }
    // (a mapping that was invalid is now valid: no remote flush is needed for that, and this hart is the
    // only one that can touch the slot until the stack is handed out)
    // (a hart that cached the entry while it was invalid and is handed the memory later takes a fault the kernel's trap handler answers with a local flush: T241)
    crate::arch::tlb_flush_all();
    s.next += 1;
    NEXT_SLOT.store(s.next, core::sync::atomic::Ordering::Release);
    Some(slot)
}

/// The frames of a new slot (all or none: `false` with every frame given back). Each step of `make_slot` a frame of its own (KT13).
#[allow(clippy::indexing_slicing)] // INVARIANT: i < frames.len()
#[inline(never)]
fn slot_frames(frames: &mut [u64; PAGES as usize]) -> bool {
    let mut k_g = crate::kmem::frames();
    let k = k_g.parts();
    for i in 0..frames.len() {
        match k.mm.db.alloc() {
            Some(f) => frames[i] = f,
            None => {
                for &f in &frames[..i] {
                    let _ = k.mm.db.dec(f);
                }
                return false;
            }
        }
    }
    true
}

/// Map `frames` as the stack pages of `slot` (the caller holds `KPT`); on a failure the slot's mappings so far are undone and every frame is
/// given back.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the addresses are inside the kernel-stack window
#[inline(never)]
fn map_slot(slot: u32, frames: &[u64; PAGES as usize]) -> bool {
    let mut k_g = crate::kmem::frames();
    let k = k_g.parts();
    let mut pt = crate::kmem::kernel_table();
    let top = slot_base(slot) + KSTACK_SLOT_BYTES;
    for (i, &f) in frames.iter().enumerate() {
        let va = top - (PAGES - i as u64) * PAGE_SIZE;
        if pt.map(k.mm, va, f, Perms::RW).is_err() {
            for j in 0..i {
                let _ = pt.unmap(k.mm, top - (PAGES - j as u64) * PAGE_SIZE);
            }
            for &f in frames {
                let _ = k.mm.db.dec(f);
            }
            return false;
        }
    }
    true
}

/// How many kernel stacks are in use (one per thread): the allocator's reserve for the allocations that cannot be refused grows with it (KT9, `heap::reserve`).
pub static LIVE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// A zeroed kernel stack for a kernel thread, or `None` if there is no slot or no memory. A new slot is made whatever the commit says (a kernel
/// thread is the kernel's own; the reserve keeps room for a few, `limits::kernel_reserve_frames`).
pub fn alloc() -> Option<KStack> {
    alloc_in(false)
}

/// A zeroed kernel stack for a user thread (`thread::prepare_user_thread`), or `None` if there is no slot, no memory, or (when a slot must be
/// made) no room in the machine's commit for its frames: the call that wanted the thread is refused with NO_MEMORY, nothing done (T255).
pub fn alloc_for_user() -> Option<KStack> {
    alloc_in(true)
}

/// The slots' frames are inside the machine's commit (T255, OD216): a user thread pays for its stack while it lives (`ksys::charge_thread`,
/// `charge_frames`), and the frames of a free slot or of a kernel thread's stack are the kernel's own charge (`Jobs::stack_own`), counted from the
/// frames the slots hold, which this module tells the job ledger as it makes a slot (`Jobs::set_stack_frames`, under `JOBS`, which is taken before
/// the slot lock). A free slot is reused with no lock but the slot lock.
fn alloc_in(metered: bool) -> Option<KStack> {
    let reused = slots().free.pop();
    let (slot, poisoned) = match reused {
        Some(x) => x,
        None => {
            let mut jobs_g = crate::kmem::jobs();
            let jobs = jobs_g.parts();
            let mut s = slots();
            match s.free.pop() {
                Some(x) => x,
                None => {
                    if !jobs.jobs.commit_fits(PAGES) {
                        if metered {
                            s.refused = s.refused.saturating_add(1);
                            return None;
                        }
                        s.over_commit = s.over_commit.saturating_add(1);
                        debug_assert!(
                            s.over_commit <= kcore::limits::RESERVE_KERNEL_THREADS,
                            "more kernel threads' stacks made past the commit than the kernel's reserve has room for"
                        );
                    }
                    let slot = make_slot(&mut s)?;
                    jobs.jobs
                        .set_stack_frames(u64::from(s.next).saturating_mul(PAGES));
                    (slot, 0)
                }
            }
        }
    };
    LIVE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut stack = KStack { slot };
    check_poison(slot, stack.bottom(), poisoned);
    stack.fill(0); // a recycled stack starts clean (and `thread::stack_high_water` relies on it)
    Some(stack)
}

impl KStack {
    /// The slot this stack is (for the poison's self-test).
    #[cfg(not(feature = "release"))]
    pub fn slot(&self) -> u32 {
        self.slot
    }
}

/// Make the first slot now (boot, before the kernel half is snapshotted), so the window's top-level
/// page-table entry exists; the slot goes on the free list.
#[allow(clippy::expect_used)] // INVARIANT: boot code: the first slot must exist for the boot thread to get a stack
pub fn init() {
    let mut jobs_g = crate::kmem::jobs();
    let jobs = jobs_g.parts();
    let mut s = slots();
    let slot = make_slot(&mut s).expect("memory for the first kernel stack slot");
    s.free.push((slot, 0));
    jobs.jobs
        .set_stack_frames(u64::from(s.next).saturating_mul(PAGES));
}

/// The slots whose stacks are free (`debug_stat` 220, T160).
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub fn free_slots() -> usize {
    slots().free.len()
}

/// How many times a slot could not be made for want of memory (`debug_stat` 221, T160).
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub fn slots_refused() -> u64 {
    slots().refused
}

/// (self-test) Free `stack` as `Drop` does, but write `value` to its word `word` after the poison and before the slot goes back on the free
/// list: the write of a thread still running on a freed stack, made where no other hart can have taken the slot yet.
#[cfg(not(feature = "release"))]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the caller passes a word index inside the stack (checked below)
pub fn free_written(stack: KStack, word: usize, value: u64) {
    let (slot, bottom) = (stack.slot, stack.bottom());
    core::mem::forget(stack); // (freed here, by hand)
    let poisoned = poison(bottom);
    if word < (KSTACK_BYTES / 8) as usize {
        // SAFETY: the slot's stack pages stay mapped read-write for good, `word` is inside the stack, and the slot is on no list and in
        // no thread's hands (its `KStack` was consumed above): the planted write of a thread on a freed stack.
        unsafe { core::ptr::write_volatile((bottom as *mut u64).add(word), value) };
    }
    LIVE.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
    slots().free.push((slot, poisoned));
}

/// Frames held by slots (made and kept): leak checks add this to the free count.
pub fn frames_held() -> usize {
    formula(slots().next as usize)
}

/// The stack pages the made slots hold, without the page-table frames under the window (those are counted with the kernel's table: the frame
/// ledger's audit, T294).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the slot count is far below the window's, and a handful of pages each
pub fn leaf_frames_held() -> usize {
    NEXT_SLOT.load(core::sync::atomic::Ordering::Acquire) as usize * (PAGES as usize)
}

/// The slots made, mirrored for the frame ledger's audit, which reads it under `KPT` (a slot is made, and this set, with `KPT` held).
static NEXT_SLOT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// The frames `made` slots hold: the stack pages, plus the page-table frames under them: one level-1 table for the window and one level-0
/// table per 64 slots (2 MiB of window). The arithmetic is `kcore::kwindow::stack_window`, proved by Kani against a page-by-page count.
fn formula(made: usize) -> usize {
    usize::try_from(kcore::kwindow::stack_window(
        made as u64,
        PAGES,
        KSTACK_SLOT_BYTES,
    ))
    .unwrap_or(usize::MAX)
}

/// T227's walk oracle for the stack window: `(walked, formula)`, the frames the kernel's table holds under the window (its tables and its
/// leaves, `PageTable::frames_in_range`) and what [`frames_held`] derives from the slot counter, read under the slot lock and the kernel
/// table's lock, so no slot is half made. Equal unless a path maps or leaves a frame there that the formula does not count.
#[cfg(any(not(feature = "release"), feature = "release-suite"))] // (the leak checks of `user_tests` and the boot self-tests)
pub fn frames_walked() -> (usize, usize) {
    let s = slots();
    let _kpt = crate::kmem::KPT.lock();
    let mut k_g = crate::kmem::frames();
    let k = k_g.parts();
    let walked = crate::kmem::kernel_table()
        .frames_in_range(
            k.mm,
            KSTACK_WINDOW_BASE,
            KSTACK_WINDOW_BASE.wrapping_add(KSTACK_WINDOW_SIZE),
        )
        .total();
    (
        usize::try_from(walked).unwrap_or(usize::MAX),
        formula(s.next as usize),
    )
}
