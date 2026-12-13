//! Kernel stacks from frames (slice T, T-SPEC.md section 4). A kernel thread's stack is four frames
//! mapped into a window of its own (sized and placed at boot, below), at the top of a 32 KiB slot whose
//! lower half stays **unmapped**: a stack that overflows runs into the guard and faults, and the trap
//! entry (`trap.rs`) recognises that and stops with a report on a per-hart emergency stack instead of
//! corrupting a neighbour. Stacks no longer come out of the kernel heap.
//!
//! **Slots (T303, OD210).** The bookkeeping is `kcore::kslots::SlotSet`; this module is its machine side. Freeing a stack puts its slot on a
//! free list with its frames still mapped, so creating a thread after the first few costs no frame traffic and no shootdown. When more slots
//! are free than the set keeps (`kcore::kslots::KEEP_MIN`, or a quarter of the stacks in use), a **trim** at a safe point with no lock held (the
//! idle loop: [`needs_trim`], [`trim`]) takes the slots free longest, unmaps their stack pages under `KPT`, has every other online hart flush
//! (`smp::shootdown`, TLB2: a stale translation on another hart must never reach a frame that was given back) and only then frees the frames;
//! the slot goes on an unmapped list, and a later stack maps fresh frames into it before a new slot is made, as NT frees the kernel stacks it
//! no longer caches. **Kernel table frames are never freed**: the tables under a trimmed slot stay (the stale-entry walk of `trap.rs` and the
//! lock-free reads rely on it), so the window's frames are its mapped slots' pages and the tables of every slot made
//! (`kcore::kwindow::stack_window`). The first slot is made at boot, so the window's top-level page-table entry exists before the kernel half
//! is snapshotted (OD41).
//!
//! **Poison (T164).** Because a freed stack stays mapped, a thread still running on a stack that was freed under it, or a stack handed
//! out to two threads, would go unnoticed: the memory is intact. So a kernel with debug assertions (or the `kstack-poison` feature)
//! fills a stack with [`POISON`] when it is freed, its guard words included (all of it, or only the words below the freeing code's own
//! frames when it frees the stack it runs on, `kcore::kwindow::poison_words`), records with the slot how many words it filled, and
//! checks every one of them when the slot is handed out again, or trimmed: a word that changed stops the kernel ("kernel stack slot N was
//! written after it was freed"). A trimmed slot has no poisoned words (its frames are fresh when it is mapped again). The `fault-early-reap`
//! control is that bug, planted.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::unreachable
)] // KT3 (KERNEL-V1-SPEC 7.4): no panic a program can cause; remaining sites carry `#[allow] // INVARIANT:` (scripts/kernel_allows.py)

use abi::layout::{KSTACK_BYTES, KSTACK_SLOT_BYTES};
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use kcore::frame::PAGE_SIZE;
use kcore::kslots::{Admission, Kind, Mapped, Refused, SlotPages, SlotSet, TRIM_BATCH};
use kcore::kwindow::Window;
use kcore::pagetable::Perms;
use kcore::slotcache::{Slot, SlotShared};

const PAGES: u64 = KSTACK_BYTES / PAGE_SIZE;
/// The window's first address and its slot count: boot-time values (OD293), set once by [`init`] on the boot hart before any slot is made and read
/// with no lock afterwards.
static WINDOW_BASE: AtomicU64 = AtomicU64::new(0);
static WINDOW_SLOTS: AtomicU64 = AtomicU64::new(0);

/// The kernel-stack window of this boot (empty until [`init`] places it).
pub fn window() -> Window {
    Window {
        base: WINDOW_BASE.load(Ordering::Relaxed),
        slots: WINDOW_SLOTS.load(Ordering::Relaxed),
    }
}

/// How many slots the window holds: a slot for every user thread the backstop allows and a part of its own for the kernel's own threads (`kcore::kwindow::kernel_slots`, OD294).
pub fn max_slots() -> u32 {
    u32::try_from(
        WINDOW_SLOTS
            .load(Ordering::Relaxed)
            .saturating_sub(spare_slots()),
    )
    .unwrap_or(u32::MAX)
}

/// The slots the window holds beyond the stacks that can be admitted (MLK4): every hart's cache can hold `slotcache::CACHE_MAX` free slots that no other hart can
/// reach, so a stack that was admitted still finds a slot (OD294) only if the window has these in hand.
fn spare_slots() -> u64 {
    (crate::percpu::count() as u64).saturating_mul(kcore::slotcache::CACHE_MAX as u64)
}

struct Slots {
    /// Which slots are in use, free (mapped) and unmapped (`kcore::kslots`). Both its lists keep room for every slot made, so a free or a trim
    /// never allocates.
    set: SlotSet,
    /// How many times a slot could not be made (or mapped again) for want of memory (`debug_stat` 221, T160: the suite's frame-drain test checks
    /// that its refusal came from here).
    refused: u64,
    /// Kernel threads' slots mapped while the commit had no room for them (T255): the reserve has room for `RESERVE_KERNEL_THREADS` of them
    /// (`kcore::limits::kernel_reserve_frames`), and a debug kernel stops at one more rather than let the frame ledger's L4 fail later. A trim
    /// gives commit back, and takes as many off.
    over_commit: u64,
    /// Slots trimmed since boot (`debug_stat` 245).
    trimmed: u64,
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
static SLOTS: klock::Spin<Slots, crate::lockcheck::Machine> = klock::Spin::new(
    klock::Class::Kstack,
    0,
    Slots {
        set: SlotSet::new(0), // (sized by `init`)
        refused: 0,
        over_commit: 0,
        trimmed: 0,
    },
);

/// The slot state.
fn slots() -> klock::Guard<'static, Slots, crate::lockcheck::Machine> {
    SLOTS.lock()
}

/// The admission of stacks (OD294): how many are out for user threads and for kernel threads and the most of each, atomics so that a thread's creation and the
/// reap of its stack take no lock (MLK4).
static ADMISSION: Admission = Admission::new();

/// The slot set as a hart's cache of slots sees it (`kcore::slotcache`, MLK4): the slot lock, a batch a take, bracketed as the census's refill column (exception 1).
struct SetSide;

impl SlotShared for SetSide {
    fn refill(&mut self, out: &mut [Slot]) -> usize {
        crate::census::refill_begin();
        let mut s = slots();
        let mut n: usize = 0;
        for slot in out.iter_mut() {
            match s.set.take_free() {
                Some(x) => {
                    *slot = x;
                    n = n.saturating_add(1);
                }
                None => break,
            }
        }
        note(&s);
        drop(s);
        crate::census::refill_end();
        n
    }
    fn drain(&mut self, back: &[Slot]) {
        crate::census::refill_begin();
        let mut s = slots();
        for &(slot, poisoned) in back {
            s.set.free(slot, poisoned);
        }
        note(&s);
        drop(s);
        crate::census::refill_end();
    }
}

/// A free slot from this hart's cache (refilled a batch at a time from the set; straight from it while frames are tight, the cache emptied first). Interrupts are
/// off for the cache and back as they were.
fn cached_slot() -> Option<Slot> {
    let tight = crate::kmem::frames_tight();
    let was = crate::irq::save_and_disable();
    // SAFETY: this hart's own cache, interrupts off, and nothing under `with` re-enters it.
    let got = unsafe {
        crate::percpu::this().slot_cache.with(|c| {
            if tight {
                c.alloc_direct(&mut SetSide)
            } else {
                c.alloc(&mut SetSide)
            }
        })
    };
    crate::irq::restore(was);
    got
}

/// A freed stack's slot, to this hart's cache (a batch drained to the set when it is full; straight to it while frames are tight).
fn cache_slot(slot: Slot) {
    let tight = crate::kmem::frames_tight();
    let was = crate::irq::save_and_disable();
    // SAFETY: as in `cached_slot`.
    unsafe {
        crate::percpu::this().slot_cache.with(|c| {
            if tight {
                c.free_direct(slot, &mut SetSide)
            } else {
                c.free(slot, &mut SetSide)
            }
        })
    };
    crate::irq::restore(was);
}

/// Give every slot in this hart's cache back to the set (frames are tight, the hart idles for long while they are, or goes offline): the set trims the ones free longest as before.
pub fn flush_cache() {
    let was = crate::irq::save_and_disable();
    crate::percpu::this()
        .slot_flush
        .store(false, Ordering::Relaxed);
    // SAFETY: as in `cached_slot`.
    unsafe {
        crate::percpu::this()
            .slot_cache
            .with(|c| c.flush(&mut SetSide))
    };
    crate::irq::restore(was);
}

/// Does this hart hold slots while frames are tight (its next safe point gives them back)?
pub fn cache_wants_flush() -> bool {
    let me = crate::percpu::this();
    me.slot_cache.mirror() != 0
        && (crate::kmem::frames_tight() || me.slot_flush.load(Ordering::Relaxed))
}

/// Ask every other hart that holds slots to give them back at its next safe point (a hart that found no free slot and a window short of room, the idle trim: the
/// slots a hart caches are free, and no other hart can reach them).
fn request_flush_all() {
    let me = crate::percpu::this().index.load(Ordering::Relaxed);
    for i in 0..crate::percpu::count() {
        let h = crate::percpu::hart(i);
        // (only a hart newly asked is told: an open request is not repeated, and a hart with nothing cached is left alone)
        if i != me && h.slot_cache.mirror() != 0 && !h.slot_flush.swap(true, Ordering::Relaxed) {
            crate::smp::send_ipi(i, crate::percpu::IPI_RESCHED);
        }
    }
}

/// One step of the idle trim (the idle loop, interrupts off, no lock held): this hart's own cached slots go back to the set first (the cached slots are free
/// slots, counted with the set's against the mark), else a batch of the free slots past the mark is trimmed, else the other harts are asked for theirs. True if
/// something was done and the loop should look again.
pub fn trim_step() -> bool {
    if crate::percpu::this().slot_cache.mirror() != 0 {
        flush_cache();
        return true;
    }
    if trim() > 0 {
        return true;
    }
    request_flush_all();
    false
}

/// The slots the harts' caches hold (free and mapped, on no list of the set).
fn cached_slots() -> usize {
    (0..crate::percpu::count())
        .map(|i| crate::percpu::hart(i).slot_cache.mirror())
        .sum()
}

/// More slots are free than the set keeps (`SlotSet::wants_trim`), mirrored under the slot lock so an idle hart can look with no lock.
static TRIM_WANTED: AtomicBool = AtomicBool::new(false);

/// The set's free slots and its mark, as of the last change (`note`), for a lock-free look that counts the slots the harts cache with them.
static FREE_LEN: AtomicUsize = AtomicUsize::new(0);
static KEEP: AtomicUsize = AtomicUsize::new(0);

/// The slots that hold frames (`SlotSet::mapped`), mirrored for the frame ledger's audit, which reads it under `KPT`: it changes only with `KPT`
/// held, in the same section as the frames it counts are mapped or freed.
static MAPPED: AtomicU32 = AtomicU32::new(0);

/// Say whether the set wants a trim (under the slot lock, after every change of the free list). When it starts to (the flag goes from false to
/// true), the other harts of the scheduler are told to look at their run state (`smp::kick_others`: a message each, no lock), so a hart idling
/// in `wfi` or the firmware's suspend wakes, passes through its idle loop and trims, even while the hart whose free crossed the mark stays busy.
fn note(s: &Slots) {
    let want = s.set.wants_trim();
    // (mirrored with the flag, so the idle loop can add the slots the harts cache, which are free too, without the lock: `needs_trim`)
    FREE_LEN.store(s.set.free_len(), Ordering::Relaxed);
    KEEP.store(s.set.keep(), Ordering::Relaxed);
    if TRIM_WANTED.swap(want, Ordering::Relaxed) != want && want {
        crate::smp::kick_others();
    }
}

/// One kernel stack: a slot of the window. Dereferences to the stack's words (lowest address first).
pub struct KStack {
    slot: u32,
    /// Whose stack it is: freeing it gives back that part of the window (`SlotSet::admit`, OD294).
    kind: Kind,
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

#[allow(clippy::arithmetic_side_effects)] // INVARIANT: slot < the window's slot count (the allocator hands out indices below it), and the window ends inside the region
fn slot_base(slot: u32) -> u64 {
    WINDOW_BASE.load(Ordering::Relaxed) + u64::from(slot) * KSTACK_SLOT_BYTES
}

/// The lowest stack page of `slot` (its stack pages are the top `PAGES` pages of the slot).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the slot is inside the window, and a slot is longer than its stack
fn stack_va(slot: u32) -> u64 {
    slot_base(slot) + KSTACK_SLOT_BYTES - PAGES * PAGE_SIZE
}

impl Deref for KStack {
    type Target = [u64];
    fn deref(&self) -> &[u64] {
        // SAFETY: the slot's four stack pages are mapped read-write while a `KStack` for it exists (a slot is unmapped only from the free list, by a
        // trim) and the pointer is page-aligned, so the reads are valid. Exclusive ownership of the contents does NOT hold while a thread runs on
        // this stack: `stacks_intact`, the switch path and `current_stack_use` form this slice while the thread (or another hart's thread) writes
        // the live frames; only the guard words and the words below the live frames are read in those uses, which is harmless in practice and not
        // sound by the letter of the aliasing rules (T242).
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
        LIVE.fetch_sub(1, Ordering::Relaxed);
        // (MLK4: no lock: the slot goes to this hart's cache, which drains a batch to the set only when it is full; no allocation either, the set keeps the list's
        // room at the slot count, `SlotSet::free`; a trim is left to a safe point, `trim`)
        cache_slot((slot, poisoned));
        ADMISSION.release(self.kind);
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
    // SAFETY: the slot's stack pages are mapped read-write (the stack is being freed and is not on the free list yet, so no trim has it) and the
    // `n` words from `bottom` are the stack's (aligned: a stack's bottom is a page); the stack is being freed, so nothing may use these words now
    // except a thread that is still running on it, which is the bug this detects, and they are below this frame's stack pointer less the margin
    // (`poison_words`), so not this code's own frames. (Every word written, by the machine's own loop: `arch::fill_words`.)
    unsafe { crate::arch::fill_words(bottom as *mut u64, n as usize, POISON) };
    n as u32
}

/// Check the `n` poisoned words of a freed stack (at `bottom`, in slot `slot`) as it is handed out again or trimmed: a word that is no longer
/// [`POISON`] was written after the free (a thread ran on a freed stack, or one stack was handed to two threads), and the kernel stops.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: i < n <= the stack's word count, so bottom + 8 * i is a word of the stack
fn check_poison(slot: u32, bottom: usize, n: u32) {
    let at = bottom as *const u64;
    // SAFETY: as in `poison`: the slot's stack words, mapped (the slot was just taken from the free list, or is being trimmed under the slot lock
    // and is unmapped only after this check) and aligned; the slot is now this caller's alone, unless a thread still runs on it, which is what the
    // check is for. Every word is read, by the machine's own loop (`arch::first_word_not`).
    let i = unsafe { crate::arch::first_word_not(at, n as usize, POISON) };
    if i < n as usize {
        // SAFETY: `i` is below `n`, a word of the same stack, as above.
        let w = unsafe { core::ptr::read_volatile(at.add(i)) };
        // (`w` is read again for the report: a thread still writing the stack may have changed it since the loop saw it differ, even back to
        // POISON; the index is the word that broke)
        poison_broken(slot, i, n, w);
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
            .compare_exchange(armed, hit, Ordering::SeqCst, Ordering::SeqCst)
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
    CATCH.store(u64::from(slot).wrapping_add(1) << 32, Ordering::SeqCst);
}

/// (self-test) Disarm the catch; the word it caught, if any.
#[cfg(not(feature = "release"))]
pub fn caught_poison() -> Option<usize> {
    let w = CATCH.swap(0, Ordering::SeqCst) & 0xffff_ffff;
    w.checked_sub(1).map(|w| w as usize)
}

/// The machine side of the slot set for a stack being handed out: map fresh frames into a slot (the caller is inside the ledger's gate and holds the slot lock; this
/// takes `KPT`, then the frame guard (no lock) for each step).
struct Map;

impl SlotPages for Map {
    fn map(&mut self, slot: u32, new: bool) -> Mapped {
        let _kpt = crate::kmem::KPT.lock();
        if new && !slot_tables(slot) {
            return Mapped::NoTables;
        }
        let mut frames = [0u64; PAGES as usize];
        if !slot_frames(&mut frames) || !map_slot(slot, &frames) {
            return Mapped::NoFrames;
        }
        // (a mapping that was invalid is now valid: no remote flush is needed for that, and this hart is the only one that can touch the slot
        // until the stack is handed out; a hart that cached the entry while it was invalid and is handed the memory later takes a fault the
        // kernel's trap handler answers with a local flush: T241. A slot mapped again after a trim was flushed from every hart by the trim.)
        crate::arch::tlb_flush_all();
        MAPPED.fetch_add(1, Ordering::Relaxed);
        Mapped::Yes
    }
    fn unmap(&mut self, _: u32, _: u32) {}
    fn flush(&mut self) {}
    fn release(&mut self) {}
}

/// Build the tables a new slot's stack pages need (the caller holds `KPT`), all or nothing. They stay for good: kernel table frames are never
/// freed.
#[inline(never)]
fn slot_tables(slot: u32) -> bool {
    let mut k_g = crate::kmem::frame_ops();
    let k = k_g.parts();
    crate::kmem::kernel_table()
        .build_tables(k.mm, stack_va(slot), PAGES)
        .is_ok()
}

/// The frames of a slot (all or none: `false` with every frame given back). Each step of `Map::map` a frame of its own (KT13).
#[allow(clippy::indexing_slicing)] // INVARIANT: i < frames.len()
#[inline(never)]
fn slot_frames(frames: &mut [u64; PAGES as usize]) -> bool {
    let mut k_g = crate::kmem::frame_ops();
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

/// Map `frames` as the stack pages of `slot` (the caller holds `KPT`; the tables are there); on a failure the slot's mappings so far are
/// undone, its tables kept, and every frame is given back.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the addresses are inside the kernel-stack window
#[inline(never)]
fn map_slot(slot: u32, frames: &[u64; PAGES as usize]) -> bool {
    let mut k_g = crate::kmem::frame_ops();
    let k = k_g.parts();
    let mut pt = crate::kmem::kernel_table();
    let low = stack_va(slot);
    for (i, &f) in frames.iter().enumerate() {
        if pt
            .map(k.mm, low + i as u64 * PAGE_SIZE, f, Perms::RW)
            .is_err()
        {
            for j in 0..i {
                let _ = pt.unmap_keep(k.mm, low + j as u64 * PAGE_SIZE);
            }
            for &f in frames {
                let _ = k.mm.db.dec(f);
            }
            return false;
        }
    }
    true
}

/// The machine side of a trim (the caller is inside the ledger's gate and holds the slot lock): unmap a free slot's pages under `KPT`, keeping the frames in hand;
/// flush this hart and every other online one; then, under `KPT` and the frame guard, free the frames and tell the job ledger
/// (`Jobs::set_stack_frames`) in one section, so the frame ledger's audit (which stops the other harts, shuts the ledger's gate and holds `KPT` and `FRAME`) reads the frames in hand as
/// the slots' until they are free.
struct Trim<'j> {
    jobs: &'j kcore::job::Jobs,
    held: [u64; TRIM_BATCH * PAGES as usize],
    /// Frames in hand.
    n: usize,
    /// Slots unmapped (their frames in hand).
    slots: u32,
}

impl<'j> Trim<'j> {
    fn new(jobs: &'j kcore::job::Jobs) -> Trim<'j> {
        Trim {
            jobs,
            held: [0; TRIM_BATCH * PAGES as usize],
            n: 0,
            slots: 0,
        }
    }
}

impl SlotPages for Trim<'_> {
    fn map(&mut self, _: u32, _: bool) -> Mapped {
        Mapped::NoTables
    }

    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: the addresses are inside the kernel-stack window; n counts the frames in hand, at most the array's
    #[allow(clippy::panic)] // INVARIANT: a free slot's pages are all mapped and a batch's frames fit the array; otherwise frames would leak unseen
    fn unmap(&mut self, slot: u32, poisoned: u32) {
        // (a write after the free is caught here too, before the frames go: the check reads the pages, which are mapped until the lines below)
        check_poison(slot, stack_va(slot) as usize, poisoned);
        let _kpt = crate::kmem::KPT.lock();
        let mut k_g = crate::kmem::frame_ops();
        let k = k_g.parts();
        let mut pt = crate::kmem::kernel_table();
        for i in 0..PAGES {
            let va = stack_va(slot) + i * PAGE_SIZE;
            let Some((pfn, _)) = pt.unmap_keep(k.mm, va) else {
                panic!("trim: page {va:#x} of free kernel stack slot {slot} was not mapped");
            };
            let Some(h) = self.held.get_mut(self.n) else {
                panic!("trim: more frames in hand than a batch has ({})", self.n);
            };
            *h = pfn;
            self.n += 1;
        }
        self.slots += 1;
    }

    fn flush(&mut self) {
        crate::arch::tlb_flush_all();
        // (negative control `fault-kstack-trim-no-shootdown`: the other harts keep their translations of the pages, and the self-test
        // `a_trimmed_kernel_stack_is_gone_from_every_hart` must fail)
        if !cfg!(feature = "fault-kstack-trim-no-shootdown") {
            crate::smp::shootdown();
        }
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the frames in hand are whole slots' (PAGES each, `unmap`), and at least as many slots hold frames
    fn release(&mut self) {
        let _kpt = crate::kmem::KPT.lock();
        let mut k_g = crate::kmem::frame_ops();
        let k = k_g.parts();
        for &f in self.held.get(..self.n).unwrap_or(&[]) {
            let _ = k.mm.db.dec(f);
        }
        let slots = self.slots;
        let now = MAPPED.fetch_sub(slots, Ordering::Relaxed) - slots;
        self.jobs.set_stack_frames(u64::from(now) * PAGES);
        self.n = 0;
        self.slots = 0;
    }
}

/// How many kernel stacks are in use (one per thread).
pub static LIVE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// A zeroed kernel stack for a kernel thread, or `None` if there is no memory (a slot is always there: OD294). A slot is mapped whatever the commit says (a kernel
/// thread is the kernel's own; the reserve keeps room for a few, `limits::kernel_reserve_frames`).
pub fn alloc() -> Option<KStack> {
    alloc_in(false, Kind::Kernel)
}

/// A zeroed kernel stack for a user thread (`thread::prepare_user_thread`), or `None` if there is no slot, no memory, or (when a slot must be
/// mapped) no room in the machine's commit for its frames: the call that wanted the thread is refused with NO_MEMORY, nothing done (T255).
pub fn alloc_for_user() -> Option<KStack> {
    alloc_in(true, Kind::User)
}

/// The slots' frames are inside the machine's commit (T255, OD216): a user thread pays for its stack while it lives (`ksys::charge_thread`,
/// `charge_frames`), and the frames of a free slot or of a kernel thread's stack are the kernel's own charge (`Jobs::stack_own`), counted from the
/// frames the slots hold, which this module tells the job ledger as it maps or trims a slot (`Jobs::set_stack_frames`, inside the ledger's gate, which is
/// taken before the slot lock). A free slot is reused with no lock but the slot lock; a slot is mapped (an unmapped one first, else a new one)
/// only when none is free.
fn alloc_in(metered: bool, kind: Kind) -> Option<KStack> {
    // (OD294: the window has a part for user threads' stacks, as many as the thread backstop allows, which count until the stack is freed at the reap, and a
    // part for kernel threads', as many as the kernel's creators need: a stack is admitted against its own part first, so a user pattern cannot take a
    // kernel thread's slot, and a slot exists for every admitted stack)
    if !ADMISSION.admit(kind) {
        debug_assert!(
            kind == Kind::User,
            "more kernel threads' stacks than the window has slots for them (`kcore::kwindow::kernel_slots`)"
        );
        return None;
    }
    match alloc_slot(metered) {
        Some((slot, poisoned)) => {
            LIVE.fetch_add(1, Ordering::Relaxed);
            let mut stack = KStack { slot, kind };
            check_poison(slot, stack.bottom(), poisoned);
            stack.fill(0); // a recycled stack starts clean (and `thread::stack_high_water` relies on it)
            Some(stack)
        }
        None => {
            ADMISSION.release(kind);
            None
        }
    }
}

/// A slot for an admitted stack: from this hart's cache (MLK4: no lock but for a refill, a batch of the set's free slots a take), else a mapped one (an unmapped
/// slot first, else a new one: the ledger's gate, the slot lock and `KPT` inside a refill's bracket, one slot a take); `None` for want of memory (the stack is not made).
fn alloc_slot(metered: bool) -> Option<(u32, u32)> {
    if let Some(x) = cached_slot() {
        return Some(x);
    }
    crate::census::refill_begin(); // (a slot mapped anew is the cache's refill from the unmapped and the never-made slots, a batch of one)
    let got = map_slot_anew(metered);
    crate::census::refill_end();
    got
}

/// The slow path of [`alloc_slot`]: no slot was free in the cache or the set when this hart looked.
fn map_slot_anew(metered: bool) -> Option<(u32, u32)> {
    // (no free slot here or in the set: what other harts hold goes back, so the next stack made finds it; this one is made fresh)
    request_flush_all();
    let mut jobs_g = crate::kmem::jobs();
    let jobs = jobs_g.parts();
    let mut s = slots();
    match s.set.take_free() {
        Some(x) => {
            note(&s);
            Some(x)
        }
        None => {
            let past = !jobs.jobs.commit_fits(PAGES);
            if past && metered {
                s.refused = s.refused.saturating_add(1);
                return None;
            }
            let slot = match s.set.take_mapped(&mut Map) {
                Ok(slot) => slot,
                Err(Refused::Full) => {
                    debug_assert!(false, "a slot for an admitted stack (OD294)");
                    return None;
                }
                Err(Refused::NoMemory) => {
                    s.refused = s.refused.saturating_add(1);
                    return None;
                }
            };
            if past {
                s.over_commit = s.over_commit.saturating_add(1);
                debug_assert!(
                    s.over_commit <= kcore::limits::RESERVE_KERNEL_THREADS,
                    "more kernel threads' stacks made past the commit than the kernel's reserve has room for"
                );
            }
            jobs.jobs
                .set_stack_frames(u64::from(s.set.mapped()).saturating_mul(PAGES));
            Some((slot, 0))
        }
    }
}

/// Are more slots free than the set keeps? A lock-free look for the idle loop.
pub fn needs_trim() -> bool {
    // (the slots the harts cache are free too: they count against the mark with the set's, and the idle harts ask for them back, `trim_step`)
    TRIM_WANTED.load(Ordering::Relaxed)
        || FREE_LEN
            .load(Ordering::Relaxed)
            .saturating_add(cached_slots())
            > KEEP.load(Ordering::Relaxed)
}

/// One trim (OD210; SCHED-SMP-SPEC 3.10 as amended on 2026-11-30): at most `TRIM_BATCH` free slots past the mark are unmapped under `KPT`, every
/// other online hart is flushed, and only then are their frames freed (TLB2). Returns how many. Called at a safe point with no lock held (X3,
/// X7: the idle loop); enters the ledger's gate and the slot lock for the whole batch, `KPT` and the frame guard inside them for each step (K5), and never runs
/// from `KStack::drop` (the reap's tail, with interrupts off: a shootdown waits for the other harts).
pub fn trim() -> usize {
    let mut jobs_g = crate::kmem::jobs();
    let jobs = jobs_g.parts();
    let mut s = slots();
    let own = jobs.jobs.stack_own();
    let n = s.set.trim(&mut Trim::new(jobs.jobs));
    trimmed(&mut s, n, own, jobs.jobs.stack_own());
    note(&s);
    n
}

/// Count `n` slots trimmed, and take off the stacks made past the commit as many as the trim gave back to it (the kernel's own charge fell from
/// `own` to `now` frames: less than `n` slots' worth when charged threads' stacks outnumber the slots, `Jobs::stack_own`).
fn trimmed(s: &mut Slots, n: usize, own: u64, now: u64) {
    s.trimmed = s.trimmed.saturating_add(n as u64);
    let back = (own.saturating_sub(now) / PAGES).min(n as u64);
    s.over_commit = s.over_commit.saturating_sub(back);
}

/// (self-test) Free `stack` and trim its slot, whatever the marks say, under one entry of the ledger's gate and the slot lock (no other hart can take the
/// slot between the free and the trim): the path of [`trim`] for one slot. The slot is parked, on no list, so no allocation maps it again until
/// [`unpark`]: the test's sibling keeps reading its address after the trim, and only a fault is the right answer there.
#[cfg(not(feature = "release"))]
pub fn free_and_trim(stack: KStack) {
    let (slot, bottom, kind) = (stack.slot, stack.bottom(), stack.kind);
    core::mem::forget(stack); // (freed here, by hand, as `Drop` does, but inside the locks)
    let mut jobs_g = crate::kmem::jobs();
    let jobs = jobs_g.parts();
    let mut s = slots();
    let poisoned = poison(bottom);
    LIVE.fetch_sub(1, Ordering::Relaxed);
    s.set.free(slot, poisoned);
    ADMISSION.release(kind);
    let own = jobs.jobs.stack_own();
    let done = s.set.trim_slot_parked(&mut Trim::new(jobs.jobs), slot);
    debug_assert!(done, "the slot just freed is free");
    trimmed(&mut s, usize::from(done), own, jobs.jobs.stack_own());
    note(&s);
}

/// (self-test) The slot `free_and_trim` parked goes on the unmapped list.
#[cfg(not(feature = "release"))]
pub fn unpark(slot: u32) {
    slots().set.unpark(slot);
}

impl KStack {
    /// The slot this stack is (for the poison's self-test).
    #[cfg(not(feature = "release"))]
    pub fn slot(&self) -> u32 {
        self.slot
    }
}

/// Size and place the window (boot, once, on the boot hart, before any slot is made; OD293): a slot for every user thread the backstop allows and a few for
/// the kernel's (`kcore::kwindow::slots_for_ram` of the machine's memory), at a random whole GiB of the region the layout gives it (HD3: the first position
/// under `kaslr=off`, with no seed or under `aslr=off`). The trap entry is told its bounds.
#[allow(clippy::panic)] // INVARIANT: boot code: a machine whose window does not fit the region (RAM above the 64 GiB the direct map reaches, which the memory map refuses) cannot run
fn plan(ram: u64) -> Window {
    let slots = kcore::kwindow::slots_for_ram(ram, !crate::RELEASE).saturating_add(spare_slots());
    let off = !crate::RELEASE // (a release kernel carries no `kaslr=off`, KA1)
        && crate::dtb::boot_arg_value("kaslr=").as_deref() == Some("off");
    let positions = kcore::kwindow::positions(slots);
    let pick = if off || !crate::entropy::seeded() {
        0
    } else {
        crate::entropy::placement_below(positions)
    };
    let Some(w) = kcore::kwindow::window_at(slots, pick) else {
        panic!("the kernel-stack window of {slots} slots does not fit its region ({positions} positions)");
    };
    WINDOW_BASE.store(w.base, Ordering::Relaxed);
    WINDOW_SLOTS.store(w.slots, Ordering::Relaxed);
    crate::arch::set_stack_window(w.base, w.end());
    if !crate::RELEASE {
        use core::fmt::Write;
        let _ = writeln!(
            crate::console::Console,
            "kaslr: stack window at {:#x}, {} slots",
            w.base,
            w.slots
        );
    }
    w
}

/// Make the window's top-level page-table entries, one level-1 table for each GiB of it: the user address spaces copy the kernel half's top-level entries
/// when they are made (OD41), so every entry the window will ever need must exist before the kernel half is snapshotted. The level-0 tables are made as
/// slots are first used. All or nothing (the caller holds no lock).
#[allow(clippy::panic)] // INVARIANT: boot code: the kernel half needs its window's entries to run threads, and the frames are there at boot
fn build_window_tables(w: Window) {
    let _kpt = crate::kmem::KPT.lock();
    let mut k_g = crate::kmem::frame_ops();
    let k = k_g.parts();
    // (every 2 MiB slot is "mapped by a block", so no level-0 table is built: the walk stops at the level-1 tables)
    let built = crate::kmem::kernel_table().build_tables_by(
        k.mm,
        w.base,
        w.gibs().saturating_mul(kcore::kwindow::GIB / PAGE_SIZE),
        &|_| true,
    );
    match built {
        Ok(n) if n == w.gibs() => {}
        other => panic!(
            "the kernel-stack window's {} top-level tables: {other:?}",
            w.gibs()
        ),
    }
}

/// Place the window and make its first slot now (boot, before the kernel half is snapshotted), so the window's top-level page-table entries exist; the
/// slot goes on the free list.
#[allow(clippy::panic)] // INVARIANT: boot code: the first slot must exist for the boot thread to get a stack
pub fn init() {
    let ram = crate::kmem::stats().memory_frames.saturating_mul(PAGE_SIZE);
    let w = plan(ram);
    build_window_tables(w);
    let mut jobs_g = crate::kmem::jobs();
    let jobs = jobs_g.parts();
    let mut s = slots();
    let (user, kernel) = (
        u32::try_from(kcore::kwindow::user_slots(ram)).unwrap_or(u32::MAX),
        u32::try_from(kcore::kwindow::kernel_slots(!crate::RELEASE)).unwrap_or(u32::MAX),
    );
    s.set.set_caps(user, kernel);
    s.set
        .add_spare(u32::try_from(spare_slots()).unwrap_or(u32::MAX));
    ADMISSION.set_caps(user, kernel);
    let slot = match s.set.take_mapped(&mut Map) {
        Ok(slot) => slot,
        Err(e) => panic!("memory for the first kernel stack slot: {e:?}"),
    };
    s.set.free(slot, 0);
    note(&s);
    jobs.jobs
        .set_stack_frames(u64::from(s.set.mapped()).saturating_mul(PAGES));
}

/// The kernel threads' stacks in use (SFU2): the boot's kernel threads (`kcore::kwindow::BootKthread`) and, in a test kernel, the self-tests'.
pub fn kernel_in_use() -> u64 {
    u64::from(ADMISSION.out(Kind::Kernel))
}

/// The slots whose stacks are free, with their frames (`debug_stat` 220, T160).
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub fn free_slots() -> usize {
    slots().set.free_len().saturating_add(cached_slots())
}

/// How many times a slot could not be made for want of memory (`debug_stat` 221, T160).
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub fn slots_refused() -> u64 {
    slots().refused
}

/// The slots trimmed since boot (`debug_stat` 245, T303).
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub fn slots_trimmed() -> u64 {
    slots().trimmed
}

/// (self-test) Free `stack` as `Drop` does, but write `value` to its word `word` after the poison and before the slot goes back on the free
/// list: the write of a thread still running on a freed stack, made where no other hart can have taken the slot yet.
#[cfg(not(feature = "release"))]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the caller passes a word index inside the stack (checked below)
pub fn free_written(stack: KStack, word: usize, value: u64) {
    let (slot, bottom, kind) = (stack.slot, stack.bottom(), stack.kind);
    core::mem::forget(stack); // (freed here, by hand)
                              // (this hart's cache is emptied first, so the slot goes on top of the set's list and the next allocation here refills from it: the slot comes first and its
                              // poison is found)
    flush_cache();
    let poisoned = poison(bottom);
    if word < (KSTACK_BYTES / 8) as usize {
        // SAFETY: the slot's stack pages are mapped read-write (a slot is unmapped only from the free list, and this one is not on it), `word`
        // is inside the stack, and the slot is on no list and in no thread's hands (its `KStack` was consumed above): the planted write of a
        // thread on a freed stack.
        unsafe { core::ptr::write_volatile((bottom as *mut u64).add(word), value) };
    }
    LIVE.fetch_sub(1, Ordering::Relaxed);
    let mut s = slots();
    s.set.free(slot, poisoned);
    ADMISSION.release(kind);
    note(&s);
}

/// Frames held by the stack window (the mapped slots' pages and the tables of every slot made): leak checks add this to the free count.
pub fn frames_held() -> usize {
    formula(&slots())
}

/// The frames free (the leaf's, the harts' caches') with the frames the heap holds, and the frames the stack window holds, read under one take of
/// the slot lock (with the frame lock and the heap's lock inside it): a trim moves frames from the second to the first, and a slot made or
/// mapped again moves them the other way, each with the slot lock held throughout, and a slab refilled or emptied inline moves a frame between
/// a cache and the heap under the heap's lock (T271), so neither sum is read half moved (the leak oracle, `kmem::free_frames_accounted`).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a sum of frame counts, each at most the number of frames
pub fn free_and_held() -> (usize, usize) {
    let s = slots();
    // (MLK1: no frame lock: the leaf's count is read under the leaf's own lock, and the slot lock and `HEAP` hold what moves frames between the terms)
    let free = crate::heap::locked(|h| {
        crate::kmem::leaf_free_count() + crate::kmem::cached_frames() + h.frames_held
    });
    (free, formula(&s))
}

/// The stack pages the mapped slots hold, without the page-table frames under the window (those are counted with the kernel's table: the frame
/// ledger's audit, T294). Read under `KPT`, under which it changes.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the slot count is far below the window's, and a handful of pages each
pub fn leaf_frames_held() -> usize {
    MAPPED.load(Ordering::Relaxed) as usize * (PAGES as usize)
}

/// The frames the stack window holds: the mapped slots' pages, plus the page-table frames under it: one level-1 table for each GiB of the window (made
/// with it) and one level-0 table per 64 slots made (2 MiB of window), which stay when a slot is trimmed. The arithmetic is
/// `kcore::kwindow::stack_window`, proved by Kani against a page-by-page count, holes included.
fn formula(s: &Slots) -> usize {
    usize::try_from(kcore::kwindow::stack_window(
        u64::from(s.set.next()),
        u64::from(s.set.mapped()),
        PAGES,
        KSTACK_SLOT_BYTES,
        window().gibs(),
    ))
    .unwrap_or(usize::MAX)
}

/// T227's walk oracle for the stack window: `(walked, formula)`, the frames the kernel's table holds under the window (its tables and its
/// leaves, `PageTable::frames_in_range`) and what [`frames_held`] derives from the slot set, read under the slot lock and the kernel table's
/// lock, so no slot is half made or half trimmed (a trim holds the slot lock from its first unmap to its last free). Equal unless a path maps
/// or leaves a frame there that the formula does not count.
#[cfg(any(not(feature = "release"), feature = "release-suite"))] // (the leak checks of `user_tests` and the boot self-tests)
pub fn frames_walked() -> (usize, usize) {
    let s = slots();
    let _kpt = crate::kmem::KPT.lock();
    let mut k_g = crate::kmem::frame_ops();
    let k = k_g.parts();
    let w = window();
    let walked = crate::kmem::kernel_table()
        .frames_in_range(k.mm, w.base, w.end())
        .total();
    (usize::try_from(walked).unwrap_or(usize::MAX), formula(&s))
}
