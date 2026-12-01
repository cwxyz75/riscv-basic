//! The kernel heap (OD29, grown by slice T step 2, OD82): a free-list allocator over a fixed region of `.bss` (the
//! **boot heap**, 8 MiB: usable from the first instruction, before the frame database exists) plus a **grown
//! heap** in a window of virtual address space whose pages come from the frame database as the heap fills.
//!
//! Allocation tries the boot heap, then the grown one. The window never grows by itself: the allocator runs with
//! interrupts off, from the timer interrupt and with or without the big kernel lock, and a growth maps pages under
//! `KPT` and takes frames under `FRAME`, both before `HEAP` in the lock order (L16). Growth happens at **safe points** (`service`, called at the tail
//! of every trap that takes the big lock, by a wake's notify, and by the idle loop, which holds no big lock since L20; `grow` takes `KPT` and the
//! frame lock itself, T224: INVARIANTS K6): when the free bytes fall below `LOW_WATER` the heap is extended
//! by `GROW_STEP`. A single syscall allocates far less than `LOW_WATER`, so an allocation cannot find both heaps
//! empty unless something allocates without bound (which the caps of OD50 and the job quotas forbid). The grown
//! heap does not shrink (the frames stay; T-SPEC revision).
//!
//! **Small objects (MM4)** (up to 2048 bytes, aligned to at most 2048) come from a slab allocator (`kcore::slab`) behind per-hart
//! magazines: a hart's own allocation and free take no shared lock, a magazine refills from and drains to the slabs in batches under the
//! `HEAP` lock. **A slab's frame is taken inline** (T271, OD154 (3), OD224): with `HEAP` held, from this hart's frame cache, which refills
//! from the leaf frame allocator under `PALLOC` (after `HEAP`); an empty slab's frame goes back the same way. A small request that cannot be
//! served (no headroom, no frame, or early boot before frames exist) falls back to the free-list heaps above, so the allocator never fails
//! where it used to succeed; `dealloc` tells the two apart by address (the slabs live in the direct map). Large requests stay on the
//! free-list heaps until T271 PR B takes frame runs for them and `linked_list_allocator` goes.
//!
//! **Who pays (T255, OD216; KERNEL-V1-SPEC 4.7, the amendment of 2026-11-30 (3)).** The heap's frames are charged against the machine's commit
//! as the kernel's own charge (`kcore::job::Own::Heap`), as NT charges its non-paged pool: a growth charges its pages under `JOBS` before it
//! takes them (`grow` holds `JOBS`, then `KPT`, then `FRAME`, K6), and is credited as its frames go back. A slab's frame cannot be charged
//! where it is taken (the allocator runs from interrupts and under `HEAP`, and cannot take `JOBS`), so it is paid for ahead: **charged
//! headroom** (OD225). A safe point (`service`, which takes `JOBS`) charges `Own::Heap` ahead of use up to [`HEADROOM_TARGET`] frames, an inline
//! refill consumes one unit of headroom (an atomic, decremented only when a frame is actually taken), and an empty slab's frame returns its unit;
//! the safe point credits what is above [`HEADROOM_HIGH`]. With no headroom left a refill fails and the request falls back to the free-list
//! heaps, where class R is refused below the byte reserve (NO_MEMORY) and class N keeps it (T177; T271 PR B gives class N frames of its own).
//! A growth or a top-up the commit refuses takes nothing, and is not retried for `GROW_RETRY_NS`, so a full machine does not take `JOBS` on
//! every trap's tail. The ledger's audit holds the charge to the heap's frames and headroom exactly (J6 L7: `Own::Heap == heap frames +
//! headroom`); L4 holds because headroom is commit with a free frame behind it.
//!
//! The grown heap's frames come from the frame database, the slabs' from this hart's frame cache and the leaf (T271); leak checks add
//! `Held::frames_held` to the free count.
//! Interrupts are disabled around every operation: an interrupt that allocated while a thread held the lock would
//! spin for ever.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::unreachable
)] // KT3 (KERNEL-V1-SPEC 7.4): no panic a program can cause; remaining sites carry `#[allow] // INVARIANT:` (scripts/kernel_allows.py)

use crate::irq;
use abi::layout::{DIRECT_MAP_PHYS_LIMIT, HEAP_WINDOW_BASE, HEAP_WINDOW_SIZE};
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use kcore::frame::PAGE_SIZE;
use kcore::pagetable::{Perms, PhysMem};
use kcore::slab::{self, FrameSource, Slab, SlabMem};
use linked_list_allocator::Heap;

pub const HEAP_SIZE: usize = 8 * 1024 * 1024;
/// Grow when fewer than this many bytes are free in all.
pub const LOW_WATER: usize = 4 * 1024 * 1024;
/// How much one growth adds (and the first growth, at boot, which makes the window's page-table slot exist).
pub const GROW_STEP: usize = 2 * 1024 * 1024;

/// Frames of charged headroom a safe point tops the heap up to, below which it asks for a safe point, and above which the safe point credits
/// the surplus back (OD225).
pub const HEADROOM_TARGET: usize = 64;
const HEADROOM_LOW: usize = 16;
pub const HEADROOM_HIGH: usize = 192;
/// Objects a magazine moves to or from the slabs at a time: 16, fewer for the classes whose slab holds fewer (a 2048-byte object is half a
/// frame).
fn magazine_batch(class: usize) -> usize {
    slab::objects_per_slab(class).min(16)
}

struct Heaps {
    boot: Heap,
    grown: Heap,
    /// The slab core: the lists and counters; the slabs' headers are in the frames themselves.
    slab: Slab,
}

/// The slab's view of memory: words in the direct map.
struct DirectMem;

impl SlabMem for DirectMem {
    fn read(&self, addr: u64) -> u64 {
        // SAFETY: the slab core reads only the headers of slab frames, at addresses in frames this module owns in the direct map (always
        // mapped), 8-aligned.
        unsafe { core::ptr::read_volatile(addr as *const u64) }
    }
    fn write(&mut self, addr: u64, value: u64) {
        // SAFETY: as in `read`; nothing else uses the header words.
        unsafe { core::ptr::write_volatile(addr as *mut u64, value) }
    }
}

/// Frames of charged headroom (OD225): `Own::Heap` charged ahead of use and not yet a slab's frame. Consumed by an inline refill (under `HEAP`),
/// returned by an empty slab's frame (under `HEAP`), topped up and trimmed at a safe point (under `JOBS`, with the charge or credit in the same
/// section), so the frame ledger's audit, which holds `JOBS` and `HEAP`, reads it with the charge and the slabs' frames exactly.
static HEADROOM: AtomicUsize = AtomicUsize::new(0);

/// Slab frames taken inline (`debug_stat` 251), and small requests the slabs could not serve, which fell back to the free-list heaps (252).
static INLINE_REFILLS: AtomicU64 = AtomicU64::new(0);
static FALLBACKS: AtomicU64 = AtomicU64::new(0);

/// Take one unit of headroom, if there is one.
fn take_headroom() -> bool {
    HEADROOM
        .try_update(Ordering::AcqRel, Ordering::Acquire, |h| h.checked_sub(1))
        .is_ok()
}

/// The slabs' frames, taken and given back inline under the `HEAP` lock (T271): one unit of headroom and a frame from this hart's frame cache
/// (which refills from the leaf under `PALLOC`, after `HEAP`).
struct Inline;

impl FrameSource for Inline {
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a frame number is below 2^52, so its address in the direct map (a kernel virtual address) does not overflow
    fn alloc_frame(&mut self) -> Option<u64> {
        if !take_headroom() {
            return None;
        }
        match crate::kmem::frame_alloc() {
            Some(pfn) => {
                INLINE_REFILLS.fetch_add(1, Ordering::Relaxed);
                Some(crate::kmem::direct_base() + (pfn << 12))
            }
            None => {
                // (no frame: the unit goes back, still charged)
                HEADROOM.fetch_add(1, Ordering::AcqRel);
                None
            }
        }
    }
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a slab frame is a direct-map address, so subtracting the base cannot underflow
    fn free_frame(&mut self, addr: u64) {
        crate::kmem::frame_free_sole((addr - crate::kmem::direct_base()) >> 12);
        // (the frame's charge stays, as headroom: a safe point credits what is above the high mark)
        HEADROOM.fetch_add(1, Ordering::AcqRel);
    }
}

/// Is `addr` in the direct map, where the slabs live?
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the direct map's base plus its size is a kernel virtual address, far below usize::MAX
fn in_direct_map(addr: usize) -> bool {
    let base = crate::kmem::direct_base() as usize;
    addr >= base && addr < base + DIRECT_MAP_PHYS_LIMIT as usize
}

/// The heap lock: a `klock` spinlock of class `Heap` (interrupts off while held; the order checker sees every take).
static HEAPS: klock::Spin<Heaps, crate::bkl::Machine> = klock::Spin::new(
    klock::Class::Heap,
    0,
    Heaps {
        boot: Heap::empty(),
        grown: Heap::empty(),
        slab: Slab::new(),
    },
);

fn with_heaps<R>(f: impl FnOnce(&mut Heaps) -> R) -> R {
    f(&mut HEAPS.lock())
}

/// Set when the free bytes in both heaps are below `LOW_WATER`: `service` reads it before taking any lock, so the
/// safe points cost one load when the heap is healthy.
static LOW: AtomicBool = AtomicBool::new(false);

/// Set once the frame database exists (`init_window`): before it headroom cannot be charged, and its being low is no reason to ask for a safe
/// point.
static HEADROOM_READY: AtomicBool = AtomicBool::new(false);

/// Frees the slab refused: a double free, a stray address, a misaligned one (each is a kernel bug; counted so a test can say so).
static SLAB_VIOLATIONS: AtomicUsize = AtomicUsize::new(0);

fn note_free(h: &Heaps) {
    LOW.store(
        h.boot.free().saturating_add(h.grown.free()) < low_water(),
        Ordering::Relaxed,
    );
}

/// KT9, T177 class N: the free bytes class R (an allocation a call can be refused) may not take: a base plus a share for every thread that exists, since
/// what the allocations that cannot fail (the scheduler's queues, teardown) need grows with the population, and the population cannot grow once class R
/// is refused. An estimate, not a proof: a fragmented free list can still fail a large class-N request (a tidy item of T177).
const RESERVE_BASE: usize = 1024 * 1024;
const RESERVE_PER_THREAD: usize = 256;

/// Set when the machine is up (the harts have their records and the frame database exists): before it nothing is refused.
static RESERVE_ON: AtomicBool = AtomicBool::new(false);

/// Start refusing class R below the reserve (called once, after boot).
pub fn enable_reserve() {
    RESERVE_ON.store(true, Ordering::Release);
}

/// The reserve now.
pub fn reserve() -> usize {
    RESERVE_BASE.saturating_add(
        RESERVE_PER_THREAD.saturating_mul(crate::kstack::LIVE.load(Ordering::Relaxed)),
    )
}

/// The heap grows when fewer than this are free: `LOW_WATER` above the reserve, so growth still leads.
fn low_water() -> usize {
    LOW_WATER.saturating_add(reserve())
}

/// Is the allocation on this hart one that cannot be refused (class N)? Inside `nofail`, or while a scheduler lock is held (the order checker's stack
/// sees every holder; the scheduler needs no call-site marker). Interrupts are off. (The leaf frame allocator asks too: `kmem::class_now`.)
pub(crate) fn is_class_n() -> bool {
    let me = crate::percpu::this();
    me.nofail_depth.load(Ordering::Relaxed) != 0
        || me
            .held
            .with(|h| h.holds(klock::Class::Tt) || h.holds(klock::Class::Rq))
}

/// Bytes of the window mapped so far (the grown heap's size).
static GROWN_BYTES: AtomicUsize = AtomicUsize::new(0);

struct IrqSafeHeap;

/// A small object from this hart's magazine, refilling it from the slabs when it is empty (a slab's frame taken inline); `None` if the slabs
/// cannot serve (no headroom or no frame): the caller falls back to the free-list heaps.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the batch is at most MAGAZINE_SIZE
fn small_alloc(class: usize) -> Option<*mut u8> {
    let was = irq::save_and_disable();
    crate::bkl::check_use(klock::Class::Heap); // (the order checker sees every allocation, not only the ones that reach the lock)
    let mag = &crate::percpu::this().magazines;
    // SAFETY: this hart's own magazines, interrupts off (the allocator is reached from interrupt handlers too, and they are masked here).
    let mut got = unsafe { mag.pop(class) };
    if got.is_none() {
        // refill: a batch from the slabs under the lock (the first object is for the caller)
        let mut first = None;
        with_heaps(|h| {
            let slab = &mut h.slab;
            let mut frames = Inline;
            for i in 0..magazine_batch(class) {
                let Some(a) = slab.alloc(&mut DirectMem, &mut frames, class) else {
                    break;
                };
                if i == 0 {
                    first = Some(a as usize);
                } else {
                    // SAFETY: as above.
                    if !unsafe { mag.push(class, a as usize) } {
                        // (cannot happen: the magazine was empty) give it back rather than lose it
                        let _ = slab.free(&mut DirectMem, &mut frames, a);
                        break;
                    }
                }
            }
            note_free(h);
        });
        got = first;
    }
    irq::restore(was);
    got.map(|a| a as *mut u8)
}

/// Give every object in this hart's magazines back to the slabs (a hart going offline, PM1).
pub fn return_magazines() {
    let was = irq::save_and_disable();
    crate::bkl::check_use(klock::Class::Heap);
    let mag = &crate::percpu::this().magazines;
    with_heaps(|h| {
        let slab = &mut h.slab;
        let mut frames = Inline;
        for class in 0..slab::CLASSES {
            // SAFETY: this hart's own magazines, interrupts off.
            while let Some(a) = unsafe { mag.pop(class) } {
                if slab.free(&mut DirectMem, &mut frames, a as u64).is_err() {
                    SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        note_free(h);
    });
    irq::restore(was);
}

/// Return a small object: into this hart's magazine, draining half of it to the slabs when it is full.
fn small_free(addr: usize) {
    let was = irq::save_and_disable();
    crate::bkl::check_use(klock::Class::Heap);
    let mag = &crate::percpu::this().magazines;
    let class = slab::class_of_addr(&DirectMem, addr as u64);
    let Some(class) = class else {
        // (not a slab object: a stray free; the heap cannot do better than leak it, and says so)
        SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
        irq::restore(was);
        return;
    };
    // SAFETY: this hart's own magazines, interrupts off.
    if !unsafe { mag.push(class, addr) } {
        with_heaps(|h| {
            let slab = &mut h.slab;
            let mut frames = Inline;
            // drain a batch, and the object being freed with it
            for _ in 0..magazine_batch(class) {
                // SAFETY: as above.
                let Some(a) = (unsafe { mag.pop(class) }) else {
                    break;
                };
                if slab.free(&mut DirectMem, &mut frames, a as u64).is_err() {
                    SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
                }
            }
            if slab.free(&mut DirectMem, &mut frames, addr as u64).is_err() {
                SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
            }
            note_free(h);
        });
    }
    irq::restore(was);
}

// SAFETY: forwards to `linked_list_allocator::Heap`, a correct allocator, under a spinlock with interrupts disabled
// (so the timer interrupt cannot re-enter it); `dealloc` returns a block to the heap it came from, told apart by address. Small
// objects come from the slab allocator behind this hart's magazines (interrupts off), and go back there.
unsafe impl GlobalAlloc for IrqSafeHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        #[cfg(feature = "fault-alloc")]
        if faultalloc::should_fail() {
            return core::ptr::null_mut();
        }
        if let Some(class) = slab::class_for(layout.size(), layout.align()) {
            if let Some(p) = small_alloc(class) {
                return p;
            }
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
        }
        let gated = RESERVE_ON.load(Ordering::Acquire) && {
            let was = irq::save_and_disable();
            let n = is_class_n();
            irq::restore(was);
            !n
        };
        with_heaps(|h| {
            if gated
                && h.boot
                    .free()
                    .saturating_add(h.grown.free())
                    .saturating_sub(layout.size())
                    < reserve()
            {
                return core::ptr::null_mut(); // (class R below the reserve: refused, the caller reports NoMemory)
            }
            let p = match h.boot.allocate_first_fit(layout) {
                Ok(p) => p.as_ptr(),
                Err(()) => h
                    .grown
                    .allocate_first_fit(layout)
                    .map_or(core::ptr::null_mut(), |p| p.as_ptr()),
            };
            note_free(h);
            p
        })
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the window base plus its size is a kernel virtual address range, far below usize::MAX
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if in_direct_map(ptr as usize) {
            small_free(ptr as usize);
            return;
        }
        with_heaps(|h| {
            let a = ptr as usize;
            let base = HEAP_WINDOW_BASE as usize;
            // SAFETY: the caller upholds `GlobalAlloc::dealloc`'s contract; the block came from the heap whose
            // address range holds it.
            unsafe {
                if a >= base && a < base + HEAP_WINDOW_SIZE as usize {
                    h.grown
                        .deallocate(core::ptr::NonNull::new_unchecked(ptr), layout);
                } else {
                    h.boot
                        .deallocate(core::ptr::NonNull::new_unchecked(ptr), layout);
                }
            }
            note_free(h);
        });
    }
}

/// KT9, the guest half: fail the Nth allocation that one armed thread makes (once), so a program can sweep N over a scenario. An infallible allocation
/// on the path ends in the allocation-error handler, a panic the harness reports with the scenario that was running.
#[cfg(feature = "fault-alloc")]
pub mod faultalloc {
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
    static ARMED: AtomicU64 = AtomicU64::new(0); // the armed thread's id plus one
    static FAIL_AT: AtomicU64 = AtomicU64::new(0);
    static COUNT: AtomicU64 = AtomicU64::new(0);
    static FIRED: AtomicBool = AtomicBool::new(false);
    /// Counting and failing are suspended (a scenario sets up and tears down with memory, and arms only the call under test: `debug_stat` 207).
    static PAUSED: AtomicBool = AtomicBool::new(false);
    /// Every class-R allocation from the Nth on fails, not just the Nth (what exhaustion with the reserve in force looks like, KT9).
    static PERSIST: AtomicBool = AtomicBool::new(false);

    /// `arm`, persistent.
    pub fn arm_persist(n: u64) {
        arm(n);
        PERSIST.store(true, Relaxed);
    }

    /// Arm for the calling thread: its `n`th allocation from now fails.
    pub fn arm(n: u64) {
        COUNT.store(0, Relaxed);
        FIRED.store(false, Relaxed);
        FAIL_AT.store(n, Relaxed);
        ARMED.store(crate::thread::current().saturating_add(1), Relaxed);
    }

    /// Suspend (`true`) or resume (`false`) the armed thread's counting and failing.
    pub fn pause(on: bool) {
        PAUSED.store(on, Relaxed);
    }

    /// Disarm; whether the failure was injected.
    pub fn disarm() -> bool {
        ARMED.store(0, Relaxed);
        PAUSED.store(false, Relaxed);
        PERSIST.store(false, Relaxed);
        FIRED.load(Relaxed)
    }

    /// Allocations the armed thread has made since `arm`.
    pub fn count() -> u64 {
        COUNT.load(Relaxed)
    }

    pub(super) fn should_fail() -> bool {
        let armed = ARMED.load(Relaxed);
        if armed == 0 || PAUSED.load(Relaxed) || crate::thread::current().saturating_add(1) != armed
        {
            return false;
        }
        // (class N is not refused by the reserve, so it is not failed here either: inside `nofail`, or with a scheduler lock held; not counted either, so
        // that N does not move with what the scheduler does)
        {
            let was = crate::irq::save_and_disable();
            let n = super::is_class_n();
            crate::irq::restore(was);
            if n {
                return false;
            }
        }
        let c = COUNT.fetch_add(1, Relaxed).saturating_add(1);
        if PERSIST.load(Relaxed) && c >= FAIL_AT.load(Relaxed) {
            FIRED.store(true, Relaxed);
            return true;
        }
        if c == FAIL_AT.load(Relaxed) {
            FIRED.store(true, Relaxed);
            // (where the failure was injected: `scripts/resolve_trace.py` turns the words into the call chain, so a panic that follows can be placed)
            {
                use core::fmt::Write as _;
                let _ = writeln!(
                    crate::console::PanicConsole::new(),
                    "alloc fail: n={c}{}",
                    crate::Trace
                );
            }
            return true;
        }
        false
    }
}

/// Run `f`, whose allocations cannot be refused because nobody could be told (KT9, T177 class N: the scheduler core, which allocates on every spawn,
/// sleep and wake, and teardown): they may use the allocator's reserve, which class R cannot (`reserve`), and the `fault-alloc` sweep does not fail them.
/// Each use is counted by the docs check
/// (`scripts/check_docs.py`), so the class cannot grow silently.
pub fn nofail<R>(f: impl FnOnce() -> R) -> R {
    // (the hart is the one the section starts on, and the count is put back on the same record: every use of `nofail` but the boot's is with interrupts
    // already off, under the object lock or a scheduler lock, so the thread does not move; where it could, the count only stays a little off on the hart
    // it started on, which is the lenient side)
    let me = crate::percpu::this();
    me.nofail_depth.fetch_add(1, Ordering::Relaxed);
    let r = f();
    me.nofail_depth.fetch_sub(1, Ordering::Relaxed);
    r
}

#[global_allocator]
static ALLOCATOR: IrqSafeHeap = IrqSafeHeap;

static mut HEAP_MEMORY: [u8; HEAP_SIZE] = [0; HEAP_SIZE];

/// Hand the boot heap region to the allocator. Call once, before anything allocates.
pub fn init() {
    with_heaps(|h| {
        // SAFETY: `HEAP_MEMORY` is a private static that nothing else touches; after this call it is used only
        // through the allocator. `init` is called once at boot, before the first allocation, as `Heap::init`
        // requires.
        unsafe {
            h.boot
                .init(addr_of_mut!(HEAP_MEMORY).cast::<u8>(), HEAP_SIZE)
        };
    });
}

/// Free bytes in both heaps (for leak checks in the self-tests).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: free() of both heaps is at most their sizes
pub fn free_bytes() -> usize {
    with_heaps(|h| h.boot.free() + h.grown.free())
}

/// Bytes of the grown heap (zero until the first growth).
pub fn grown_bytes() -> usize {
    GROWN_BYTES.load(Ordering::Relaxed)
}

/// Frames the heap holds (for leak checks): the grown heap's pages plus the page-table frames under them (one level-1 table for the window and
/// one level-0 table per 2 MiB), and the slabs' frames (counting them keeps `free_frames_accounted` constant while the heap caches). Read under
/// the heap's lock ([`locked`]).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: page counts of a window of HEAP_WINDOW_SIZE bytes and the slabs' frames
fn frames_held_in(h: &Heaps) -> usize {
    window_formula(GROWN_BYTES.load(Ordering::Relaxed)) + h.slab.frames()
}

/// What the heap holds, read under its lock: see [`locked`].
pub struct Held {
    /// The slabs' frames.
    pub slab_frames: usize,
    /// Frames of charged headroom ([`HEADROOM`]).
    pub headroom: usize,
    /// The frames the heap holds (`frames_held_in`).
    pub frames_held: usize,
}

/// Run `f` with the `HEAP` lock held (interrupts off), given what the heap holds then. No slab is refilled or emptied while `f` runs, so a frame
/// cache's or the leaf's count read inside it agrees with the slabs' (the frame ledger's audit and the leak oracle, T271). `f` must not allocate
/// (the heap's lock is not reentrant); it may read the leaf's free count (one take of `PALLOC`) and the caches' mirrors (and a self-test takes and frees a frame in it, to check the order).
pub fn locked<R>(f: impl FnOnce(Held) -> R) -> R {
    with_heaps(|h| {
        f(Held {
            slab_frames: h.slab.frames(),
            headroom: HEADROOM.load(Ordering::Acquire),
            frames_held: frames_held_in(h),
        })
    })
}

/// The pages of the grown heap, without the page-table frames under its window (those are counted with the kernel's table: the frame ledger's
/// audit, T294), read under `KPT`, which `grow` holds while it maps and sets the size.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a division by the page size, a non-zero constant
pub fn grown_frames() -> usize {
    GROWN_BYTES.load(Ordering::Relaxed) / PAGE_SIZE as usize
}

/// The frames a grown heap of `bytes` holds in its window: its pages, plus the page-table frames under them (one level-1 table for the
/// window and one level-0 table per 2 MiB). The arithmetic is `kcore::kwindow::heap_window`, proved by Kani against a page-by-page count.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a division by the page size, a non-zero constant
fn window_formula(bytes: usize) -> usize {
    usize::try_from(kcore::kwindow::heap_window(
        (bytes / PAGE_SIZE as usize) as u64,
    ))
    .unwrap_or(usize::MAX)
}

/// T227's walk oracle for the heap window: `(walked, formula)`, the frames the kernel's table holds under the window (tables and leaves)
/// and what `frames_held_in` derives from the grown size, read under the kernel table's lock (which `grow` holds while it maps and sets the
/// size). Equal unless a path maps or leaves a frame there that the formula does not count.
#[cfg(any(not(feature = "release"), feature = "release-suite"))] // (the leak checks of `user_tests` and the boot self-tests)
pub fn window_frames_walked() -> (usize, usize) {
    let _kpt = crate::kmem::KPT.lock();
    let mut k_g = crate::kmem::frames();
    let k = k_g.parts();
    let walked = crate::kmem::kernel_table()
        .frames_in_range(
            k.mm,
            HEAP_WINDOW_BASE,
            HEAP_WINDOW_BASE.wrapping_add(HEAP_WINDOW_SIZE),
        )
        .total();
    (
        usize::try_from(walked).unwrap_or(usize::MAX),
        window_formula(GROWN_BYTES.load(Ordering::Relaxed)),
    )
}

/// Add `bytes` (rounded up to pages) to the grown heap: charge them to the kernel's own account against the commit, take frames from the frame
/// database, map them at the end of the window, extend the heap. Takes `JOBS`, the kernel page table's lock (`kmem::KPT`) and the frame lock, in
/// that order (T224, T255), and holds `JOBS` until the size is set, so the frame ledger's audit (which takes the same locks) sees the charge and the
/// pages together. Returns how many bytes were added (0 when the window is full, the commit refuses the growth or no frames are left; nothing is
/// left half done, and what was charged and not mapped is credited).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `have` is at most HEAP_WINDOW_SIZE (checked into `room`), mapped <= pages <= room; the sums are inside the heap window
pub fn grow(bytes: usize) -> usize {
    let mut jobs_g = crate::kmem::jobs();
    let jobs = jobs_g.parts();
    // (the kernel page table's edits are one at a time, and so is the growth of the window: `have` is read and written under the lock; T224)
    let kpt = crate::kmem::KPT.lock();
    let want = bytes.div_ceil(PAGE_SIZE as usize);
    let have = GROWN_BYTES.load(Ordering::Relaxed);
    let room = (HEAP_WINDOW_SIZE as usize - have) / PAGE_SIZE as usize;
    let pages = want.min(room);
    if pages == 0 {
        return 0;
    }
    if CHARGED
        && jobs
            .jobs
            .charge_own(kcore::job::Own::Heap, pages as u64)
            .is_err()
    {
        // (the commit has no room: the growth is refused, and not tried again for a while)
        GROW_REFUSED_AT.store(crate::thread::now_ns().max(1), Ordering::Relaxed);
        GROWTHS_REFUSED.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let mut k_g = crate::kmem::frames();
    let k = k_g.parts();
    let mut pt = crate::kmem::kernel_table();
    let mut mapped = 0;
    while mapped < pages {
        let Some(f) = k.mm.db.alloc() else { break };
        // (zeroed, as `kmem::frame_alloc` zeroes a slab's frame, OD226: the leaf's lists hold the frames a teardown has just freed, user code
        // among them, and a heap object that writes only part of the page would leave the rest of it translated under QEMU, every store to the
        // page then slow: T315)
        k.mm.mem.zero_frame(f);
        let va = HEAP_WINDOW_BASE + (have + mapped * PAGE_SIZE as usize) as u64;
        if pt.map(k.mm, va, f, Perms::RW).is_err() {
            let _ = k.mm.db.dec(f);
            break;
        }
        mapped += 1;
    }
    if CHARGED && mapped < pages {
        jobs.jobs
            .credit_own(kcore::job::Own::Heap, (pages - mapped) as u64);
    }
    if mapped == 0 {
        return 0;
    }
    // (a mapping that was invalid is now valid: no remote flush is needed; this hart is the only one that can touch
    // the new pages until the allocator hands them out)
    // (a hart that cached the entry while it was invalid and is handed the memory later takes a fault the kernel's trap handler answers with a local flush: T241)
    crate::arch::tlb_flush_all();
    let added = mapped * PAGE_SIZE as usize;
    // (interrupts are off and `JOBS`, `KPT` and the frame lock are held: the heap lock comes after them, K5; `irq::without` would take the object lock after them)
    with_heaps(|h| {
        // SAFETY: the pages `[window + have, window + have + added)` were just mapped read-write, are
        // contiguous with the grown heap (or start it), and nothing else uses them.
        unsafe {
            if have == 0 {
                h.grown.init(HEAP_WINDOW_BASE as *mut u8, added);
            } else {
                h.grown.extend(added);
            }
        }
        note_free(h);
    });
    GROWN_BYTES.store(have + added, Ordering::Relaxed);
    // (released in the reverse order: the size is set before `JOBS` goes, so the audit never sees the charge without the pages)
    drop(k_g);
    drop(kpt);
    drop(jobs_g);
    added
}

/// The heap's frames are charged to the commit (T255). The negative control `fault-heap-uncharged` grows and tops up its headroom without the
/// charge: the exhaustion test, or the ledger's audit (L7, L4), must then fail.
const CHARGED: bool = cfg!(not(feature = "fault-heap-uncharged"));

/// When a growth was last refused by the commit (nanoseconds since boot; 0: never, or a credit since made it worth trying again).
static GROW_REFUSED_AT: AtomicU64 = AtomicU64::new(0);
/// Growths the commit refused (the exhaustion test's evidence that the heap met the limit: `debug_stat` 234).
static GROWTHS_REFUSED: AtomicU64 = AtomicU64::new(0);
/// Headroom top-ups the commit cut short (`debug_stat` 235).
static HEADROOM_REFUSED: AtomicU64 = AtomicU64::new(0);
/// How long after a refused growth the safe points leave the heap alone (a millisecond: the commit frees up only as calls give memory back).
const GROW_RETRY_NS: u64 = 1_000_000;

/// Growths and headroom top-ups the commit refused, `(growths, top-ups)`.
pub fn refusals() -> (u64, u64) {
    (
        GROWTHS_REFUSED.load(Ordering::Relaxed),
        HEADROOM_REFUSED.load(Ordering::Relaxed),
    )
}

/// Slab frames taken inline and small requests that fell back to the free-list heaps, `(refills, fallbacks)` (`debug_stat` 251, 252).
pub fn inline_stats() -> (u64, u64) {
    (
        INLINE_REFILLS.load(Ordering::Relaxed),
        FALLBACKS.load(Ordering::Relaxed),
    )
}

/// Frames of charged headroom now.
pub fn headroom() -> usize {
    HEADROOM.load(Ordering::Acquire)
}

/// When a top-up of the headroom was last cut short by the commit (as [`GROW_REFUSED_AT`]; cleared by a credit).
static HEADROOM_REFUSED_AT: AtomicU64 = AtomicU64::new(0);

/// Was a top-up of the headroom cut short by the commit less than `GROW_RETRY_NS` ago?
fn headroom_backing_off() -> bool {
    let at = HEADROOM_REFUSED_AT.load(Ordering::Relaxed);
    at != 0 && crate::thread::now_ns().saturating_sub(at) < GROW_RETRY_NS
}

/// Was a growth refused less than `GROW_RETRY_NS` ago?
fn grow_backing_off() -> bool {
    let at = GROW_REFUSED_AT.load(Ordering::Relaxed);
    at != 0 && crate::thread::now_ns().saturating_sub(at) < GROW_RETRY_NS
}

/// Does the heap want a safe point (is it below its low-water mark)? A lock-free check, so an idle hart can look without
/// taking the big kernel lock for nothing.
pub fn needs_service() -> bool {
    (LOW.load(Ordering::Relaxed) && !grow_backing_off())
        || headroom_wants_service()
        || crate::kmem::cache_wants_flush()
}

/// Is the headroom outside its marks (below the low one and not backing off, or above the high one)?
fn headroom_wants_service() -> bool {
    if !HEADROOM_READY.load(Ordering::Relaxed) {
        return false;
    }
    let h = HEADROOM.load(Ordering::Relaxed);
    (h < HEADROOM_LOW && !headroom_backing_off()) || h > HEADROOM_HIGH
}

/// The safe point: make sure the heap has room (see the module comment): its free-list bytes above the low-water mark, and its charged headroom
/// between its marks. Takes its own locks (`grow`: `JOBS`, `KPT`, then the frame lock; the top-up: `JOBS`), so the caller needs none; never from
/// inside `irq::window()` (T206).
pub fn service() {
    // (T255, FC1: frames are tight, so this hart's cache goes back to the leaf here, where no memory lock is held)
    if crate::kmem::cache_wants_flush() {
        crate::kmem::flush_frame_cache();
    }
    // (until the heap is back above the low-water mark, or nothing more can be added, or the commit refused a growth a moment ago)
    while LOW.load(Ordering::Relaxed) && !grow_backing_off() && free_bytes() < low_water() {
        if grow(GROW_STEP) == 0 {
            break;
        }
    }
    if headroom_wants_service() {
        rebalance_headroom();
    }
}

/// Bring the headroom to [`HEADROOM_TARGET`] (OD225): charge `Own::Heap` for what is missing, as far as the commit allows, or credit what is
/// above the target. Under `JOBS`, with the charge or credit and the change of [`HEADROOM`] in the same section, so the frame ledger's audit
/// (which holds `JOBS`) sees both or neither; an inline refill (under `HEAP`) may consume headroom meanwhile, which only the atomic sees.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `paid <= want`
fn rebalance_headroom() {
    let mut jobs_g = crate::kmem::jobs();
    let jobs = jobs_g.jobs();
    let h = HEADROOM.load(Ordering::Acquire);
    if h < HEADROOM_TARGET {
        let want = HEADROOM_TARGET - h;
        let paid = if CHARGED {
            jobs.charge_own_upto(kcore::job::Own::Heap, want as u64) as usize
        } else {
            want
        };
        HEADROOM.fetch_add(paid, Ordering::AcqRel);
        if paid < want {
            HEADROOM_REFUSED.fetch_add(1, Ordering::Relaxed);
            HEADROOM_REFUSED_AT.store(crate::thread::now_ns().max(1), Ordering::Relaxed);
        }
    } else if h > HEADROOM_TARGET {
        // (what is above the target now: an inline refill may have taken some since the load, so the units are taken atomically, at most what is
        // there)
        let mut given = 0usize;
        let _ = HEADROOM.try_update(Ordering::AcqRel, Ordering::Acquire, |now| {
            given = now.saturating_sub(HEADROOM_TARGET);
            Some(now - given)
        });
        if CHARGED && given > 0 {
            jobs.credit_own(kcore::job::Own::Heap, given as u64);
        }
        // (a credit is a reason to try a refused growth or top-up again)
        GROW_REFUSED_AT.store(0, Ordering::Relaxed);
        HEADROOM_REFUSED_AT.store(0, Ordering::Relaxed);
    }
    drop(jobs_g);
}

/// Top the headroom up to its target now, whatever its low mark says (the boot self-test `slabs_refill_inline_without_a_pool`, which needs the
/// units for its burst to be there rather than left by the tests before it). Takes `JOBS`; the caller holds no memory lock.
pub fn top_up_headroom() {
    irq::without(rebalance_headroom);
}

/// Make the window's first mapping at boot (so its top-level page-table entry exists before the kernel half is
/// snapshotted, OD41) and give the grown heap its first bytes.
pub fn init_window() {
    irq::without(|| {
        let added = grow(GROW_STEP);
        assert!(added > 0, "memory for the first heap growth");
        HEADROOM_READY.store(true, Ordering::Relaxed);
        rebalance_headroom(); // (the slabs' first frames are paid for)
    });
}

/// The leak oracle in one take of the heap lock: the free-list heaps' free bytes, less the grown heap's size (growth at a safe point adds free
/// bytes that are not a leak), less the small objects in use. Wrapping, so the value is only for comparing with another taken at a quiet time
/// (an equal pair means nothing was kept).
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: class < CLASSES; the sums are bounded by the memory the heaps hold, and the arithmetic that could wrap is wrapping on purpose
pub fn leak_oracle() -> usize {
    {
        with_heaps(|h| {
            let mut small = 0usize;
            for class in 0..slab::CLASSES {
                let cached: usize = (0..crate::percpu::MAX_HARTS)
                    .map(|i| crate::percpu::hart(i).magazines.len(class))
                    .sum();
                small += h.slab.objects_of(class).saturating_sub(cached) * slab::CLASS_SIZES[class];
            }
            h.boot
                .free()
                .wrapping_add(h.grown.free())
                .wrapping_sub(GROWN_BYTES.load(Ordering::Relaxed))
                .wrapping_sub(small)
        })
    }
}

/// How many frees the slab refused so far (a double free, a stray or misaligned address): zero unless the kernel has a bug.
pub fn slab_violations() -> usize {
    SLAB_VIOLATIONS.load(Ordering::Relaxed)
}
