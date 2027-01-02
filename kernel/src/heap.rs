//! The kernel heap (OD29, OD138, OD154; KERNEL-V1-SPEC 4.2): a size-class slab allocator over frames for small objects, whole frame runs for
//! the rest, both addressed through the direct map, and a small **early-boot arena** for what boot allocates before frames exist. There is no
//! window of its own and no free-list heap: `linked_list_allocator` left the kernel with T271 PR B.
//!
//! **Small objects (MM4)** (up to 2048 bytes, aligned to at most 2048) come from a slab allocator (`kcore::slab`) behind per-hart
//! magazines: a hart's own allocation and free take no shared lock, a magazine refills from and drains to the slabs in batches under the
//! `HEAP` lock. **A slab's frame is taken inline** (T271, OD154 (3), OD224): with `HEAP` held, from this hart's frame cache, which refills
//! from the leaf frame allocator under `PALLOC` (after `HEAP`); an empty slab's frame goes back the same way ("Empty slabs return to the
//! frame allocator").
//!
//! **Larger requests** are runs: a block of `2^order` frames (`slab::run_order` of the request, so aligned to its own size and the size
//! `job::charged_bytes` charges) taken from the leaf under `HEAP` and `PALLOC`, every frame of it held by the heap (reference count 1) and its
//! first frame's record keeping the order, which the free checks (`palloc::RunLeaf`). `dealloc` tells a run from a slab object by the request's
//! layout (`slab::class_for`, the same test `alloc` made); the run's record says the rest. A run is zeroed as it is handed out, as a slab's
//! frame is (OD226).
//!
//! **The early-boot arena** ([`ARENA_BYTES`], in `.bss`, `kcore::arena`) serves every allocation until [`init_frames`], called once the frame
//! allocator and the job ledger exist: the device tree's parse, the memory map, the frame database's range lists. It is a bump allocator: a
//! free into it is counted and never reused, and its size is its measured high-water mark with a margin (`debug_stat` 257; the boot self-test
//! `the_early_boot_arena_kept_its_margin`).
//!
//! **Who pays (T255, OD216, OD223, OD225; KERNEL-V1-SPEC 4.7, the amendment of 2026-11-30 (3)).** The heap's frames are charged against the
//! machine's commit as the kernel's own charge (`kcore::job::Own::Heap`), as NT charges its non-paged pool. Every frame is paid for before it is
//! taken (`kcore::heapacct`): with a unit of **charged headroom**, `Own::Heap` charged ahead of use, or, for an allocation that must not fail
//! (class N) with neither headroom nor room in the commit, from the **class-N reserve**, frames the leaf keeps below its floor outside the
//! commit (OD223), counted as drawn until a free or a safe point pays them back. A safe point (`service`) charges what was drawn as far as the
//! commit allows and keeps the headroom between [`HEADROOM_LOW`] and [`HEADROOM_HIGH`], topping it up to [`HEADROOM_TARGET`]; so does every
//! entry of the ledger's gate while the headroom is below its low mark ([`at_jobs`], OD227), so a long call that holds memory locks section after section
//! finds it topped up. An allocation that finds too little headroom charges what it lacks itself, wherever it is made.
//!
//! **The account takes no lock (LGS2, OD313, OD341).** The account is the machine's (`kcore::machine::Machine::heap`, an
//! `AtomicHeapAccount`) and so is the commit (`kcore::commit`, a per-hart batched counter): a slab's inline payment is one compare-and-swap
//! under `HEAP` (which stays for the slabs and runs), and every transfer between the account and the commit (a top-up, a surplus, a repay, the
//! grant's hand-over) is one move of the machine's, which the pressure input and the frame ledger's audit wait out. So no account path (the
//! safe point's settling, `at_jobs`, a section's end) takes `HEAP` or a ledger lock: only `PALLOC`, for the leaf's floor; a take of `HEAP`
//! inside one is counted (`debug_stat` 354). One hart settles at a time.
//! A class-R allocation (one a call can be refused) that cannot be paid for is refused (NO_MEMORY at the gate); nothing is taken. The frame
//! ledger's audit holds the charge to the heap's frames exactly (J6 L7: `Own::Heap == heap frames + headroom - drawn`); L4 holds because
//! headroom is commit with a free frame behind it, and the leaf's floor is the reserve less what was drawn, so a take the commit promised is
//! never refused for a frame class N took.
//!
//! **Promised headroom (OD228).** A VMO's page index is paid for when the VMO is made (its leaves as kernel bytes, J1), and a touch that
//! builds a leaf later charges nothing and must not fail. So the same call charges the commit for the heap's frames of those leaves
//! (`kcore::pagemap::PROMISE_LEAF_BYTES` a leaf, `Jobs::charge_heap_grant`), and the end of its memory section (`at_section_end`) moves the
//! grant into `Own::Heap` as headroom only a **promised build** may take: an allocation made inside
//! `kcore::pagemap::promised_build` on the hart that is inside the ledger's gate. The promised part is reset at every section's end to what the machine's
//! VMOs are promised and have not built (the families' totals, `vmofam::promised_bytes`), so what touches built or VMOs gave back becomes
//! ordinary headroom, which the marks and the surplus are about. A promised build's small objects come from a **slab pool of their own**
//! (`kcore::heapacct::PROMISE_POOL`, OD229), not the magazines: the spare objects of a frame a promise paid for serve promised builds
//! only, and an object of the pool goes back to it whoever frees it, so no ordinary allocation takes what a promise counted on; the promised
//! part is kept `PROMISE_SLACK` frames above the promises for the pool's rounding to whole frames, and a frame the pool gives back is promised
//! headroom again. So a promised build is paid from its promise, always; one that found none would draw the class-N reserve (counted,
//! `debug_stat` 262, and a bug).
//!
//! The heap's frames are counted by the heap (`Held::frames_held`: slabs and runs); leak checks add them to the free count.
//! Interrupts are disabled around every operation: an interrupt that allocated while a thread held the lock would spin for ever.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::unreachable
)] // KT3 (KERNEL-V1-SPEC 7.4): no panic a program can cause; remaining sites carry `#[allow] // INVARIANT:` (scripts/kernel_allows.py)

use crate::irq;
use abi::layout::DIRECT_MAP_PHYS_LIMIT;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use kcore::arena::Arena;
use kcore::frame::PAGE_SIZE;
use kcore::heapacct::{AtomicHeapAccount, Paid};
use kcore::palloc::Class;
use kcore::runcache::{RunShared, ORDERS as CACHED_ORDERS};
use kcore::slab::{self, FrameSource, Slab, SlabMem};

/// The early-boot arena's size: what boot allocates before frames exist, measured (`debug_stat` 257: 538,216 bytes on the kernel-only boot at
/// four harts, most of it vectors the device tree's parse and the frame database's range lists grew and let go, which a bump allocator does
/// not reuse, and, since ODV2, the interrupt controller's words: the identities' and the vector routes' (`kcore::msiid::IdWords`, `kcore::iovec::RouteWords`: one
/// word per identity and a handful per route, allocated once at boot and never grown, read with no lock), 370,024 bytes before), with a margin of nearly
/// three times that for a larger tree or more harts.
pub const ARENA_BYTES: usize = 1536 * 1024;

/// Frames of charged headroom a safe point tops the heap up to, below which it asks for a safe point (and the next entry of the ledger's gate settles it,
/// OD227), and above which the safe point credits the surplus back (OD225). The target is the free room the heap kept charged before T271 PR B
/// (its `LOW_WATER`, 4 MiB): an allocation made inside the ledger's gate or a lock after it (a registry's table grown inside a create, a family's index)
/// cannot charge what it lacks itself, so the headroom is all it can draw on until the next safe point or entry of the ledger's gate.
pub const HEADROOM_TARGET: usize = kcore::heapacct::HEADROOM_TARGET as usize;
pub const HEADROOM_LOW: usize = 512;
pub const HEADROOM_HIGH: usize = 2048;
/// Objects a magazine moves to or from the slabs at a time: 16, fewer for the classes whose slab holds fewer (a 2048-byte object is half a
/// frame).
fn magazine_batch(class: usize) -> usize {
    slab::objects_per_slab(class).min(16)
}

struct Heaps {
    /// The early-boot arena's bookkeeping (its region is [`ARENA_MEM`]).
    arena: Arena,
    /// The slab core: the lists and counters; the slabs' headers are in the frames themselves.
    slab: Slab,
    /// The pool of promised builds' small objects (OD229, `heapacct::PROMISE_POOL`): reached only under the lock, never through a
    /// magazine.
    promise: Slab,
    /// Frames the heap's runs hold.
    run_frames: usize,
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

/// The early-boot arena's region: page-aligned, in `.bss`, used only through [`Heaps::arena`] under the heap's lock.
#[repr(C, align(4096))]
struct ArenaMem([u8; ARENA_BYTES]);
static mut ARENA_MEM: ArenaMem = ArenaMem([0; ARENA_BYTES]);

fn arena_base() -> usize {
    addr_of_mut!(ARENA_MEM) as usize
}

/// Is `addr` in the early-boot arena?
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the region is a static of ARENA_BYTES, so its end is an address of the image
fn in_arena(addr: usize) -> bool {
    let base = arena_base();
    addr >= base && addr < base + ARENA_BYTES
}

/// Set by [`init_frames`] once the frame allocator and the job ledger exist: from then every allocation is a slab object or a run, paid for;
/// before it, the early-boot arena.
static READY: AtomicBool = AtomicBool::new(false);

/// Who paid for the heap's frames (LGS2, OD341): its headroom and what it drew from the class-N reserve, the machine's account
/// (`kcore::machine::Machine::heap`), atomics read and changed with no lock. Only once [`READY`] is set (the machine is made in `kmem::init`).
fn acct() -> &'static AtomicHeapAccount {
    crate::kmem::machine().heap()
}

/// The ordinary headroom in frames (the account's own word: no mirror, LGS2).
fn ordinary() -> usize {
    usize::try_from(acct().ordinary()).unwrap_or(usize::MAX)
}

/// Takes of `HEAP` made inside an account path (`at_jobs`, `at_section_end`, `at_section_end_unledgered`, the rebalance), since boot, over
/// every hart (LGS2, `debug_stat` 354): none, since those paths change the account's atomics and the commit with no lock.
static HEAP_ACCT_TAKES: AtomicU64 = AtomicU64::new(0);

/// Frees of early-boot arena blocks (counted, never reused) since boot (MLK4: an atomic, so a free of a block boot made takes no `HEAP`).
static ARENA_FREES: AtomicUsize = AtomicUsize::new(0);

/// An account path runs `f` on this hart (counted by [`with_heaps`] if it takes `HEAP`). Interrupts are off for `f`.
fn acct_path<R>(f: impl FnOnce() -> R) -> R {
    irq::off(|| {
        let me = crate::percpu::this();
        me.acct_path.fetch_add(1, Ordering::Relaxed);
        let r = f();
        me.acct_path.fetch_sub(1, Ordering::Relaxed);
        r
    })
}

/// The takes of `HEAP` inside an account path since boot (`debug_stat` 354): 0 in a correct kernel.
pub fn acct_takes() -> u64 {
    HEAP_ACCT_TAKES.load(Ordering::Relaxed)
}
/// Frames taken for promised builds since boot (OD228, `debug_stat` 261: the pool's slab frames and runs taken while a promised build was under
/// way on the hart), and of those the ones not paid from the promise (262: paid as an ordinary take, which a full machine would refuse, or
/// drawn from the class-N reserve). Beside the bytes the builds were promised (260, `kcore::pagemap::promised_bytes_built`), a test sees the
/// frames within the promise and none paid otherwise.
static PROMISE_TAKES: AtomicU64 = AtomicU64::new(0);
static PROMISE_UNPAID: AtomicU64 = AtomicU64::new(0);
/// The account's promised part moved since the last section end set it (a promised take or its undo, a grant `rebalance` took): the next
/// section end sets it again even if no family's promise changed (`vmofam::Session::end` skips the heap otherwise).
static PROMISE_MOVED: AtomicBool = AtomicBool::new(false);

/// Has the promised part moved since a section end last set it (`PROMISE_MOVED`)?
pub fn promise_moved() -> bool {
    PROMISE_MOVED.load(Ordering::Relaxed)
}

/// Take frames with `take`: a promised build's take paid from the class-N reserve (its promise could not cover it) is made as class N, since
/// the reserve was drawn for it, so the leaf's floor does not refuse it (OD228: a promised build is never refused). Interrupts are off.
fn promise_take<R>(paid: Paid, take: impl FnOnce() -> R) -> R {
    if paid != Paid::Reserve || !promised_here() {
        return take();
    }
    let me = crate::percpu::this();
    me.promise_draw.store(true, Ordering::Relaxed);
    let r = take();
    me.promise_draw.store(false, Ordering::Relaxed);
    r
}

/// The class a run is taken as: class N when it was paid from the reserve (`promise_take`).
fn class_for(paid: Paid, class: Class) -> Class {
    if paid == Paid::Reserve {
        Class::N
    } else {
        class
    }
}

/// Is a promised build under way on this hart (OD228)? The counters' own reading (`debug_stat` 260), apart from `promised_here`, which decides
/// how a take is paid (the same test). Interrupts are off.
fn building_here() -> bool {
    promised_here()
}

/// `n` frames were taken while a promised build was under way on this hart (`build`), paid as `paid`: counted (`debug_stat` 261, 262).
fn note_take(n: u64, build: bool, paid: Paid) {
    if build {
        PROMISE_TAKES.fetch_add(n, Ordering::Relaxed);
        // (of a take paid `Promised(k)`, the `n - k` units came from ordinary headroom: the promise fell short by as much)
        let short = match paid {
            Paid::Promised(k) => n.saturating_sub(k),
            _ => n,
        };
        if short > 0 {
            PROMISE_UNPAID.fetch_add(short, Ordering::Relaxed);
        }
    }
}

/// Slab frames taken inline (`debug_stat` 251), and small requests the slabs could not serve: refused (252).
static INLINE_REFILLS: AtomicU64 = AtomicU64::new(0);
static FALLBACKS: AtomicU64 = AtomicU64::new(0);

/// What the account's change did to the class-N reserve is published: the leaf's floor, when what was drawn changed since `moves_before`
/// (`AtomicHeapAccount::drawn_moves`, a count of changes, not the value: a draw under `HEAP` and a repay in the rebalance, which takes no lock,
/// can bring the value back to where it was between the two readings, and each change must still be followed by a setting). One take of
/// `PALLOC`, after `HEAP` where that is held; it reads the drawn frames itself under `PALLOC`, so of two settles on two harts the last sets the
/// floor from the account as it is, and every change is followed by its own changer's setting.
fn settle(moves_before: u64) {
    let drawn = acct().drawn();
    // (class N cannot be refused, so a draw past the reserve would take frames the commit promised: L4 at the next audit; a debug kernel stops
    // at the draw itself)
    debug_assert!(
        drawn <= crate::kmem::class_n_reserve() || crate::kmem::class_n_reserve() == 0,
        "class N drew {drawn} frames, past its reserve of {}",
        crate::kmem::class_n_reserve()
    );
    if acct().drawn_moves() != moves_before {
        crate::kmem::set_heap_drawn();
    }
}

/// The slabs' frames, taken and given back inline under the `HEAP` lock (T271): each paid for (a unit of headroom, or the class-N reserve for
/// class N) and then taken from this hart's frame cache (which refills from the leaf under `PALLOC`, after `HEAP`).
struct Inline {
    class: Class,
    /// A promised build (OD228): paid from the headroom kept for promises.
    promised: bool,
    /// A promised build is under way on this hart (`note_take`).
    build: bool,
    /// The frames are the promise pool's: one it gives back is promised headroom again (`AtomicHeapAccount::give_back_promised`).
    pool: bool,
}

impl FrameSource for Inline {
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a frame number is below 2^52, so its address in the direct map (a kernel virtual address) does not overflow
    fn alloc_frame(&mut self) -> Option<u64> {
        let paid = if self.promised {
            PROMISE_MOVED.store(true, Ordering::Relaxed);
            acct().pay_promised(1)
        } else {
            // (one compare-and-swap on the account's word, LGS2)
            acct().pay(1, self.class)?
        };
        match promise_take(paid, crate::kmem::frame_alloc) {
            Some(pfn) => {
                note_take(1, self.build, paid);
                INLINE_REFILLS.fetch_add(1, Ordering::Relaxed);
                Some(crate::kmem::direct_base() + (pfn << 12))
            }
            None => {
                // (no frame: what paid for it goes back as it was)
                acct().unpay(1, paid);
                None
            }
        }
    }
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a slab frame is a direct-map address, so subtracting the base cannot underflow
    fn free_frame(&mut self, addr: u64) {
        crate::kmem::frame_free_sole((addr - crate::kmem::direct_base()) >> 12);
        // (the reserve is paid back first; the rest of the frame's charge stays, as headroom: a safe point credits what is above the high mark;
        // the promise pool's is promised headroom, which the next section end sets again)
        if self.pool {
            PROMISE_MOVED.store(true, Ordering::Relaxed);
            acct().give_back_promised(1);
        } else {
            acct().give_back(1);
        }
    }
}

/// Is `addr` in the direct map, where the slabs and runs live?
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the direct map's base plus its size is a kernel virtual address, far below usize::MAX
fn in_direct_map(addr: usize) -> bool {
    let base = crate::kmem::direct_base() as usize;
    addr >= base && addr < base + DIRECT_MAP_PHYS_LIMIT as usize
}

/// The heap lock: a `klock` spinlock of class `Heap` (interrupts off while held; the order checker sees every take).
static HEAPS: klock::Spin<Heaps, crate::lockcheck::Machine> = klock::Spin::new(
    klock::Class::Heap,
    0,
    Heaps {
        arena: Arena::new(ARENA_BYTES),
        slab: Slab::new(),
        promise: Slab::pool(kcore::heapacct::PROMISE_POOL),
        run_frames: 0,
    },
);

fn with_heaps<R>(f: impl FnOnce(&mut Heaps) -> R) -> R {
    // (LGS2: an account path takes no `HEAP`; a take inside one is counted, `debug_stat` 354)
    if crate::percpu::this().acct_path.load(Ordering::Relaxed) != 0 {
        HEAP_ACCT_TAKES.fetch_add(1, Ordering::Relaxed);
    }
    f(&mut HEAPS.lock())
}

/// Frees the heap refused: a double free, a stray address, a misaligned one, a run freed with another size than it was taken with (each is
/// a kernel bug; counted so a test can say so).
static SLAB_VIOLATIONS: AtomicUsize = AtomicUsize::new(0);

/// Is the allocation on this hart one that cannot be refused (class N)? Inside `nofail`, or while a scheduler lock is held (the order checker's stack
/// sees every holder; the scheduler needs no call-site marker). Interrupts are off. (The leaf frame allocator asks too: `kmem::class_now`.)
pub(crate) fn is_class_n() -> bool {
    let me = crate::percpu::this();
    me.nofail_depth.load(Ordering::Relaxed) != 0
        || me.promise_draw.load(Ordering::Relaxed)
        || me
            .held
            .with(|h| h.holds_either(klock::Class::Tt, klock::Class::Rq))
}

/// Is the allocation on this hart a promised build (OD228): the build of an index leaf a VMO's job paid for ahead? A memory session's build
/// marks its hart (`PerHart::promise_build`, T311: builds of unrelated families run at once, each under its own family's lock and without
/// the ledger's gate); a build through the ledger itself (a caller inside the ledger's gate that passes `Jobs`, `kcore::pagemap::promised_build`,
/// as the kernel's own family's self-tests do) is the one the hart inside the gate makes. Interrupts are off.
fn promised_here() -> bool {
    let me = crate::percpu::this();
    me.promise_build.load(Ordering::Relaxed) != 0
        || (kcore::pagemap::building_promised() && crate::kmem::in_ledger())
}

/// The class of an allocation on this hart now. Interrupts are off.
fn class_here() -> Class {
    if is_class_n() {
        Class::N
    } else {
        Class::R
    }
}

/// The heap's charges the commit refused at an allocation (`debug_stat` 234), and the headroom top-ups it cut short (235).
static CHARGES_REFUSED: AtomicU64 = AtomicU64::new(0);
static HEADROOM_REFUSED: AtomicU64 = AtomicU64::new(0);

/// The largest heap request since boot, in bytes (`debug_stat` 255), and the runs asked for by order (256, T271 PR B: physically contiguous
/// runs can fail on a fragmented machine where a virtual window would not, so what the kernel asks for is measured).
static LARGEST: AtomicUsize = AtomicUsize::new(0);
static RUN_ORDERS: [AtomicU64; kcore::buddy::MAX_ORDER + 1] =
    [const { AtomicU64::new(0) }; kcore::buddy::MAX_ORDER + 1];

struct IrqSafeHeap;

/// A small object from this hart's magazine, refilling it from the slabs when it is empty (a slab's frame taken inline); `None` if the slabs
/// cannot serve (nothing to pay with, or no frame): the allocation is refused.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the batch is at most MAGAZINE_SIZE
fn small_alloc(class: usize) -> Option<*mut u8> {
    let was = irq::save_and_disable();
    crate::lockcheck::check_use(klock::Class::Heap); // (the order checker sees every allocation, not only the ones that reach the lock)
    let mag = &crate::percpu::this().magazines;
    // SAFETY: this hart's own magazines, interrupts off (the allocator is reached from interrupt handlers too, and they are masked here).
    let mut got = unsafe { mag.pop(class) };
    if got.is_none() && promised_here() {
        // (a promised build takes an object the magazine has, which costs its promise nothing; else the promise's pool serves it, OD229)
        got = promise_alloc(class);
    } else if got.is_none() {
        let paying = class_here();
        // (a refill needs a frame or two: with the headroom below its low mark, it is topped up now; LGS2, OD341: the commit and the account
        // are atomics, so any hart may charge, whatever it holds, and no lock is taken but `PALLOC` for the leaf's floor, which comes after
        // every lock an allocation may be made under)
        if ordinary() < HEADROOM_LOW && !headroom_backing_off() {
            // (another hart was settling and this one left it to that one: with no headroom at all, the refill is paid for here, as a large
            // run's is, so a class-R refill is never refused while the commit has room only because a settling hart was slow; a settling of
            // this hart's own that came up short is not tried again)
            if !rebalance_headroom() && CHARGED && ordinary() == 0 {
                crate::kmem::machine().heap_top_up(acct().shortfall(HEADROOM_TARGET as u64));
            }
        }
        // refill: a batch from the slabs under the lock (the first object is for the caller)
        let mut first = None;
        // (LA1: the refill of this hart's magazine, whose takes the lock census counts in its refill column: not the headroom top-up above)
        crate::census::refill_begin();
        with_heaps(|h| {
            let moves = acct().drawn_moves();
            let Heaps { slab, .. } = h;
            let mut frames = Inline {
                class: paying,
                promised: false,
                // (never a promised build here, in a correct kernel; `building_here` reads the build apart from `promised_here`, so a take
                // that should have been one would be counted unpaid, `debug_stat` 262)
                build: building_here(),
                pool: false,
            };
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
            settle(moves);
        });
        got = first;
        crate::census::refill_end();
    }
    irq::restore(was);
    got.map(|a| a as *mut u8)
}

/// A small object for a promised build (OD229): from this hart's magazine of the promise's pool (MLK4), refilled a batch at a time from the pool under `HEAP`
/// (a new slab's frame is paid from the promise). Interrupts are off.
fn promise_alloc(class: usize) -> Option<usize> {
    let mag = &crate::percpu::this().promise_mags;
    // SAFETY: this hart's own magazines, interrupts off.
    if let Some(a) = unsafe { mag.pop(class) } {
        return Some(a);
    }
    let mut first = None;
    crate::census::refill_begin(); // (MLK4: the refill of this hart's magazine of the pool, whose takes the lock census counts in its refill column)
    with_heaps(|h| {
        let moves = acct().drawn_moves();
        let Heaps { promise, .. } = h;
        let mut frames = Inline {
            class: class_here(),
            promised: true,
            build: true,
            pool: true,
        };
        for i in 0..promise_batch(class) {
            let Some(a) = promise.alloc(&mut DirectMem, &mut frames, class) else {
                break;
            };
            if i == 0 {
                first = Some(a as usize);
            // SAFETY: as above.
            } else if !unsafe { mag.push(class, a as usize) } {
                // (cannot happen: the magazine was empty) give it back rather than lose it
                let _ = promise.free(&mut DirectMem, &mut frames, a);
                break;
            }
        }
        settle(moves);
    });
    crate::census::refill_end();
    first
}

/// Objects a magazine of the promise's pool moves to or from the pool at a time: half of what it holds.
fn promise_batch(class: usize) -> usize {
    (crate::percpu::magazine_limit(class, crate::percpu::PROMISE_MAGAZINE_SIZE) / 2)
        .max(1)
        .min(slab::objects_per_slab(class))
}

/// Give an object back to the promise's pool (it was one: its slab's header says so), whoever frees it: into this hart's magazine of the pool, a batch drained to
/// the pool under `HEAP` when it is full. Interrupts are off.
fn promise_free(addr: usize, class: usize) {
    let mag = &crate::percpu::this().promise_mags;
    // SAFETY: this hart's own magazines, interrupts off.
    if unsafe { mag.push(class, addr) } {
        return;
    }
    crate::census::refill_begin(); // (MLK4: a drain of this hart's magazine of the pool)
    with_heaps(|h| {
        let moves = acct().drawn_moves();
        let Heaps { promise, .. } = h;
        let mut frames = Inline {
            class: Class::R,
            promised: false,
            build: false,
            pool: true,
        };
        for _ in 0..promise_batch(class) {
            // SAFETY: as above.
            let Some(a) = (unsafe { mag.pop(class) }) else {
                break;
            };
            if promise.free(&mut DirectMem, &mut frames, a as u64).is_err() {
                SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
            }
        }
        if promise
            .free(&mut DirectMem, &mut frames, addr as u64)
            .is_err()
        {
            SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
        }
        settle(moves);
    });
    crate::census::refill_end();
}

/// Give every object in this hart's magazines back to the slabs (a hart going offline, PM1).
pub fn return_magazines() {
    let was = irq::save_and_disable();
    crate::lockcheck::check_use(klock::Class::Heap);
    let mag = &crate::percpu::this().magazines;
    let promise_mag = &crate::percpu::this().promise_mags;
    crate::census::refill_begin(); // (LA1: a drain of this hart's magazines)
    with_heaps(|h| {
        let moves = acct().drawn_moves();
        let Heaps { slab, promise, .. } = h;
        let mut frames = Inline {
            class: Class::R,
            promised: false,
            build: false,
            pool: false,
        };
        for class in 0..slab::CLASSES {
            // SAFETY: this hart's own magazines, interrupts off.
            while let Some(a) = unsafe { mag.pop(class) } {
                if slab.free(&mut DirectMem, &mut frames, a as u64).is_err() {
                    SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        // (the promise pool's own magazines too: the objects go back to the pool, whose frames are promised headroom again when they are empty)
        let mut pool_frames = Inline {
            class: Class::R,
            promised: false,
            build: false,
            pool: true,
        };
        for class in 0..slab::CLASSES {
            // SAFETY: this hart's own magazines, interrupts off.
            while let Some(a) = unsafe { promise_mag.pop(class) } {
                if promise
                    .free(&mut DirectMem, &mut pool_frames, a as u64)
                    .is_err()
                {
                    SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        settle(moves);
    });
    crate::census::refill_end();
    irq::restore(was);
}

/// Return a small object: into this hart's magazine, draining half of it to the slabs when it is full.
fn small_free(addr: usize) {
    let was = irq::save_and_disable();
    crate::lockcheck::check_use(klock::Class::Heap);
    let mag = &crate::percpu::this().magazines;
    let slab_of = in_direct_map(addr)
        .then(|| slab::pool_of_addr(&DirectMem, addr as u64))
        .flatten();
    let Some((pool, class)) = slab_of else {
        // (not a slab object: a stray free; the heap cannot do better than leak it, and says so)
        SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
        irq::restore(was);
        return;
    };
    if pool == kcore::heapacct::PROMISE_POOL {
        // (the promise's object goes back to its pool, never to a magazine an ordinary allocation could take it from)
        promise_free(addr, class);
        irq::restore(was);
        return;
    }
    // SAFETY: this hart's own magazines, interrupts off.
    if !unsafe { mag.push(class, addr) } {
        crate::census::refill_begin(); // (LA1: a drain of this hart's magazine)
        with_heaps(|h| {
            let moves = acct().drawn_moves();
            let Heaps { slab, .. } = h;
            let mut frames = Inline {
                class: Class::R,
                promised: false,
                build: false,
                pool: false,
            };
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
            settle(moves);
        });
        crate::census::refill_end();
    }
    irq::restore(was);
}

/// Take a run of `2^order` frames for the heap under its lock: paid for first (headroom, or the class-N reserve for class N), then taken from
/// the leaf (`kmem::run_take`, under `PALLOC`); what paid for it goes back if no block is free. `None`: refused.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: order <= MAX_ORDER, so 2^order frames fit a usize; run_frames counts frames the heap holds
fn take_run(h: &mut Heaps, order: usize, class: Class, promised: bool) -> Option<u64> {
    let n = 1u64 << order;
    let moves = acct().drawn_moves();
    let paid = if promised {
        PROMISE_MOVED.store(true, Ordering::Relaxed);
        Some(acct().pay_promised(n))
    } else {
        acct().pay(n, class)
    };
    let got = paid.and_then(|paid| {
        let p = promise_take(paid, || {
            crate::kmem::run_take(order, class_for(paid, class))
        });
        if p.is_none() {
            acct().unpay(n, paid);
        } else {
            note_take(n, building_here(), paid);
        }
        p
    });
    if got.is_some() {
        h.run_frames += 1usize << order;
    }
    settle(moves);
    got
}

/// The shared side of a hart's cache of runs (`kcore::runcache`, MLK4): the heap's lock and the leaf's, a batch a take, bracketed as the census's refill column
/// (exception 1: a per-hart cache's refill or drain). `class` is the class of the allocation that asked: class N takes one run a refill, as it takes one frame.
struct RunSide {
    class: Class,
}

/// Run `f` under `HEAP` as a batch of the census's refill column (exception 1): the one place the heap's runs take the lock (a cache's refill, drain and release, and
/// the run too large to cache).
fn bracketed<R>(f: impl FnOnce(&mut Heaps) -> R) -> R {
    crate::census::refill_begin();
    let r = with_heaps(f);
    crate::census::refill_end();
    r
}

impl RunShared for RunSide {
    fn refill(&mut self, order: usize, out: &mut [u64]) -> usize {
        bracketed(|h| refill_runs(h, order, self.class, out))
    }
    fn drain(&mut self, order: usize, runs: &[u64]) {
        bracketed(|h| give_runs(h, order, runs, true));
    }
    fn release(&mut self, order: usize, run: u64) {
        bracketed(|h| give_runs(h, order, &[run], false)); // (a run too large to cache, or freed while frames are tight, is a batch of one)
    }
}

/// Charge what the heap's headroom lacks for a run of `n` frames, up to the target after the run, as far as the commit allows (under `HEAP`, in the same section
/// as the take, so no other take of headroom comes between the two; LGS2, OD341: the charge is the machine's, with no lock, so any hart may make it, whatever it
/// holds, and it is one move, which the frame ledger's audit waits out).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: n is at most 2^MAX_ORDER frames, the marks and the target are small
#[inline(never)]
fn top_up_for_run(n: u64) {
    let low = HEADROOM_LOW as u64;
    let have = acct().ordinary();
    if have < n || (have < n + low && !headroom_backing_off()) {
        let want = acct().shortfall(n + HEADROOM_TARGET as u64);
        if want > 0 {
            let moves = acct().drawn_moves();
            let paid = if CHARGED {
                crate::kmem::machine().heap_top_up(want)
            } else {
                acct().top_up(want);
                want
            };
            settle(moves);
            if paid < want {
                HEADROOM_REFUSED_AT.store(crate::thread::now_ns().max(1), Ordering::Relaxed);
            }
            if acct().ordinary() < n {
                CHARGES_REFUSED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// A batch of runs of `order` for a hart's cache, under `HEAP`: the first as the request is paid (headroom, or the class-N reserve), the others only from
/// headroom that stays above the low mark after them, all taken from the leaf in one take of `PALLOC`; what paid for a run that was not there goes back. Every run
/// comes marked as cached (the caller loses the mark of the one it hands out). Returns how many.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: order < CACHED_ORDERS, so 2^order frames fit; run_frames counts frames the heap holds
fn refill_runs(h: &mut Heaps, order: usize, class: Class, out: &mut [u64]) -> usize {
    let n = 1u64 << order;
    top_up_for_run(n);
    let want = if class == Class::N { 1 } else { out.len() };
    let moves = acct().drawn_moves();
    let (k, first_paid) = kcore::runcache::pay_batch(acct(), n, class, want, HEADROOM_LOW as u64);
    let got = match first_paid {
        Some(first) if k > 0 => crate::kmem::run_take_many(
            order,
            class_for(first, class),
            out.get_mut(..k).unwrap_or(&mut []),
        ),
        _ => 0,
    };
    kcore::runcache::unpay_untaken(acct(), n, first_paid, k, got);
    h.run_frames += got << order;
    mark_cached(order, out.get(..got).unwrap_or(&[]));
    settle(moves);
    got
}

/// Mark runs taken for a cache as cached (each was just taken from the leaf, a live run of `order`).
#[inline(never)]
fn mark_cached(order: usize, runs: &[u64]) {
    for &p in runs {
        let marked = crate::kmem::record_of(p).is_some_and(|r| r.cache_run(order));
        debug_assert!(marked, "a run taken for a cache has no record or is marked");
    }
}

/// Give runs of `order` back to the leaf under `HEAP` and credit them (the frames are no longer the heap's: headroom, with the reserve paid back first). `cached`:
/// the runs come from a cache and carry its mark, which goes before the leaf takes them (a run freed straight through must not carry it: the leaf refuses a cached
/// run, so a double free of one is counted and changes nothing).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: order <= MAX_ORDER, so 2^order frames fit; the count is at most the slice's length
fn give_runs(h: &mut Heaps, order: usize, runs: &[u64], cached: bool) {
    let moves = acct().drawn_moves();
    if cached {
        for &p in runs {
            let ok = crate::kmem::record_of(p).is_some_and(|r| r.uncache_run(order));
            debug_assert!(ok, "a drained run is not marked cached");
        }
    }
    let gave = crate::kmem::run_give_many(order, runs);
    if gave < runs.len() {
        SLAB_VIOLATIONS.fetch_add(runs.len() - gave, Ordering::Relaxed);
    }
    h.run_frames -= gave << order;
    acct().give_back((gave as u64) << order);
    settle(moves);
}

/// A run of `order` taken straight from the leaf, as one batch of one under `HEAP` (exception 1: a run too large to cache, SCHED-SMP-SPEC (k), or a promised
/// build's, which is paid from its promise and whose pool is not the caches').
fn direct_run(order: usize, class: Class, promised: bool) -> Option<u64> {
    bracketed(|h| {
        top_up_for_run(1u64 << order);
        take_run(h, order, class, promised)
    })
}

/// A run of `order` (below [`CACHED_ORDERS`]) from this hart's cache, refilled in batches; straight from the leaf while frames are tight (the cache emptied
/// first). Interrupts are off.
fn cached_run(order: usize, class: Class) -> Option<u64> {
    let mut side = RunSide { class };
    let tight = crate::kmem::frames_tight();
    // SAFETY: this hart's own cache, interrupts off (the caller's), and nothing under `with` re-enters it.
    let pfn = unsafe {
        crate::percpu::this().run_cache.with(|c| {
            if tight {
                c.alloc_direct(order, &mut side)
            } else {
                c.alloc(order, &mut side)
            }
        })
    }?;
    // (a run the cache holds, or the first of a refill, carries the cached mark: it goes as the run is handed out)
    let ours = crate::kmem::record_of(pfn).is_some_and(|r| r.uncache_run(order));
    debug_assert!(ours, "a run handed out of a cache is not marked cached");
    Some(pfn)
}

/// A request above the slabs' largest class: a run of frames, paid for and zeroed (OD226). Null if it cannot be paid for or no block that
/// large is free. **Up to 64 KiB (orders 0 to 4) the run comes from this hart's cache** (MLK4, OD315 (5)): a cached run is already paid for and held by the heap,
/// so a hit takes no lock and changes no account; `HEAP` and `PALLOC` are taken to refill or drain the cache, a batch a take. A promised build's run, and a run above
/// order 4, go straight to the leaf as a batch of one.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: order <= MAX_ORDER (checked), so 2^order frames and their bytes fit a usize; a frame number is below 2^52
fn large_alloc(layout: Layout) -> *mut u8 {
    let Some(order) =
        slab::run_order(layout.size(), layout.align()).filter(|&o| o <= kcore::buddy::MAX_ORDER)
    else {
        return core::ptr::null_mut();
    };
    LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
    if let Some(c) = RUN_ORDERS.get(order) {
        c.fetch_add(1, Ordering::Relaxed);
    }
    let n = 1u64 << order;
    let was = irq::save_and_disable();
    crate::lockcheck::check_use(klock::Class::Heap);
    let class = class_here();
    let promised = promised_here();
    // (KT9, T177: what must not fail is small; a run under a scheduler lock or in `nofail` is a design error a debug kernel stops at)
    debug_assert!(
        class == Class::R || order == 0,
        "a class-N heap request of {} bytes: class N takes at most one frame",
        layout.size()
    );
    #[cfg(debug_assertions)]
    run_rules(order, layout.size());
    let pfn = if order < CACHED_ORDERS && !promised {
        cached_run(order, class)
    } else {
        direct_run(order, class, promised)
    };
    irq::restore(was);
    let Some(pfn) = pfn else {
        return core::ptr::null_mut();
    };
    let ptr = (crate::kmem::direct_base() + (pfn << 12)) as *mut u8;
    // SAFETY: the run's 2^order frames were just taken for the heap (reference count 1 each, the heap's alone), in direct-mapped RAM, and
    // nothing else reads or writes them until this allocation returns (a cached run was handed to no one else: its mark said it was in one cache).
    unsafe { core::ptr::write_bytes(ptr, 0, (n as usize) << 12) };
    ptr
}

/// Give a run back (`large_alloc`'s): into this hart's cache (a batch drained when it is full), after its record says it is a live run of the order the layout
/// gives and marks it cached (else the free is refused and counted: a double free, a stray address, a run of another size). Straight to the leaf while frames
/// are tight and for a run too large to cache.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a direct-map address less the base is a physical address; order <= MAX_ORDER
fn large_free(ptr: *mut u8, layout: Layout) {
    let order = slab::run_order(layout.size(), layout.align());
    let addr = ptr as usize;
    let (Some(order), true) = (order, in_direct_map(addr) && addr.is_multiple_of(4096)) else {
        SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let pfn = (addr as u64 - crate::kmem::direct_base()) >> 12;
    let was = irq::save_and_disable();
    crate::lockcheck::check_use(klock::Class::Heap);
    let mut side = RunSide { class: Class::R };
    if order >= CACHED_ORDERS {
        side.release(order, pfn);
    } else if crate::kmem::frames_tight() || acct().drawn() != 0 {
        // (the class-N reserve is drawn: a run paid from it goes back at once, as before the cache, so the reserve is repaid and not held by a hart's cache)
        // SAFETY: this hart's own cache, interrupts off.
        unsafe {
            crate::percpu::this()
                .run_cache
                .with(|c| c.free_direct(order, pfn, &mut side))
        };
    } else if crate::kmem::record_of(pfn).is_some_and(|r| r.cache_run(order)) {
        // SAFETY: as above.
        unsafe {
            crate::percpu::this().run_cache.with(|c| {
                c.free(order, pfn, &mut side);
            })
        };
    } else {
        SLAB_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
    }
    irq::restore(was);
}

/// Give every run in this hart's cache back to the leaf (frames are tight, a hart going idle for long while they are, or offline).
pub fn flush_run_cache() {
    let was = irq::save_and_disable();
    crate::lockcheck::check_use(klock::Class::Heap);
    let mut side = RunSide { class: Class::R };
    // SAFETY: this hart's own cache, interrupts off.
    unsafe { crate::percpu::this().run_cache.with(|c| c.flush(&mut side)) };
    irq::restore(was);
}

/// Frames the harts' run caches hold (the heap's, counted in its runs).
pub fn cached_run_frames() -> usize {
    (0..crate::percpu::count())
        .map(|i| crate::percpu::hart(i).run_cache.mirror())
        .sum()
}

/// Does this hart hold runs while frames are tight (its next safe point gives them back)?
pub fn runs_want_flush() -> bool {
    crate::kmem::frames_tight() && crate::percpu::this().run_cache.mirror() != 0
}

/// A block of the early-boot arena (before [`init_frames`]).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the offset is inside the region (Arena::take), so base + offset is an address of it
fn arena_alloc(layout: Layout) -> *mut u8 {
    let base = arena_base();
    with_heaps(|h| h.arena.take(base, layout.size(), layout.align()))
        .map_or(core::ptr::null_mut(), |off| (base + off) as *mut u8)
}

// SAFETY: every block handed out is memory nothing else uses: an arena block past every earlier one (never reused), a slab object of the
// slab allocator (a correct allocator over frames the heap holds, behind this hart's magazines with interrupts off), or a run of frames
// taken from the leaf for the heap alone; each is at least as large and as aligned as the layout asks (the arena aligns, a class is at
// least the request and aligned to its size, a run is aligned to its size). `dealloc` returns a block to where it came from: the arena by
// address, a slab object or a run by the layout, the same test `alloc` made, and a run's record is checked.
unsafe impl GlobalAlloc for IrqSafeHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        #[cfg(feature = "fault-alloc")]
        if faultalloc::should_fail() {
            return core::ptr::null_mut();
        }
        if !READY.load(Ordering::Acquire) {
            return arena_alloc(layout);
        }
        match slab::class_for(layout.size(), layout.align()) {
            Some(class) => small_alloc(class).unwrap_or_else(|| {
                FALLBACKS.fetch_add(1, Ordering::Relaxed);
                core::ptr::null_mut() // (class R with nothing to pay with, or no frame: the caller reports NoMemory)
            }),
            None => large_alloc(layout),
        }
    }

    /// A block that stays in its slab class or its run's order keeps its place (a run is rounded up to a power of two of frames, so a vector
    /// that grows within it needs no second run, which inside the ledger's gate only the headroom could pay for); anything else moves, as the default
    /// does. The arena's blocks always move.
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if READY.load(Ordering::Acquire) && !in_arena(ptr as usize) {
            let align = layout.align();
            let same = match (
                slab::class_for(layout.size(), align),
                slab::class_for(new_size, align),
            ) {
                (Some(a), Some(b)) => a == b,
                (None, None) => {
                    slab::run_order(layout.size(), align).is_some()
                        && slab::run_order(layout.size(), align) == slab::run_order(new_size, align)
                }
                _ => false,
            };
            if same {
                return ptr;
            }
        }
        let Ok(new) = Layout::from_size_align(new_size, layout.align()) else {
            return core::ptr::null_mut();
        };
        // SAFETY: `new` is a valid layout of the caller's non-zero size (GlobalAlloc::realloc's contract).
        let p = unsafe { self.alloc(new) };
        if !p.is_null() {
            // SAFETY: both blocks are live and distinct (the new one was just allocated), each at least `min` bytes; the old one is freed with
            // the layout it was allocated with, and not used after.
            unsafe {
                core::ptr::copy_nonoverlapping(ptr, p, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if in_arena(ptr as usize) {
            // (counted, never reused; atomics, so a free of a block boot made takes no `HEAP`)
            ARENA_FREES.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if slab::class_for(layout.size(), layout.align()).is_some() {
            small_free(ptr as usize);
        } else {
            large_free(ptr, layout);
        }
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

    static AT_PARK: AtomicU64 = AtomicU64::new(0); // the thread to arm at its next park, plus one

    /// Every hot call takes the full path (WN3, `debug_stat` 444): the hot path's fallbacks are the only way a wait that sleeps reaches it, and a test
    /// cannot make them at will.
    static FULL_PATH: AtomicBool = AtomicBool::new(false);
    /// The thread whose calls find no section for their context at entry, plus one (WN5, `debug_stat` 447): as a hart with no spare and a heap that
    /// refuses one, which a test cannot bring about at will.
    static NO_SECTION: AtomicU64 = AtomicU64::new(0);

    pub fn set_no_section(on: bool) {
        NO_SECTION.store(
            if on {
                crate::thread::current().saturating_add(1)
            } else {
                0
            },
            Relaxed,
        );
    }

    pub fn no_section() -> bool {
        NO_SECTION.load(Relaxed) == crate::thread::current().saturating_add(1)
    }

    /// `debug_stat` 456 (HR2), `nth` above 0: a pending reap of a dead peer is left by every call until the calling thread's `nth` meeting of it while it
    /// holds a full section, which makes it and disarms. 0 disarms. Whether a reap has been made since the arming. So that a test can have the reaps
    /// met where a thread must not take a second section.
    pub fn set_reap(nth: u64) -> bool {
        REAP_NTH.store(nth, Relaxed);
        let by = if nth == 0 {
            0
        } else {
            crate::thread::current().saturating_add(1)
        };
        REAP_BY.swap(by, Relaxed) == 0
    }

    /// Is this pending reap to be left (`set_reap`)?
    pub fn reap_left() -> bool {
        let by = REAP_BY.load(Relaxed);
        if by == 0 {
            return false;
        }
        if by != crate::thread::current().saturating_add(1) || !crate::thread::holds_full_section()
        {
            return true;
        }
        if REAP_NTH.fetch_sub(1, Relaxed) > 1 {
            return true;
        }
        REAP_BY.store(0, Relaxed);
        false
    }
    static REAP_BY: AtomicU64 = AtomicU64::new(0);
    static REAP_NTH: AtomicU64 = AtomicU64::new(0);

    /// `debug_stat` 453 (HR1): 0 disarms [`take_spawn_stale`]; a handle arms it for the calling thread.
    pub fn test_knob(value: u64) {
        SPAWN_STALE_BY.store(crate::thread::current().saturating_add(1), Relaxed);
        SPAWN_STALE.store(value, Relaxed);
    }

    /// The handle a stale round closes, or 0, and the thread that armed it (HR1).
    static SPAWN_STALE: AtomicU64 = AtomicU64::new(0);
    static SPAWN_STALE_BY: AtomicU64 = AtomicU64::new(0);

    /// The calling thread's next `thread_spawn` with no large stack closes the handle it armed through its own section, as the undo of a refused spawn
    /// closes the handle it made, and makes another round (`debug_stat` 453): the two-hart race it stands for (a waiter on the new handle before the
    /// undo) cannot be steered.
    pub fn take_spawn_stale() -> u64 {
        if SPAWN_STALE_BY.load(Relaxed) != crate::thread::current().saturating_add(1) {
            return 0;
        }
        SPAWN_STALE.swap(0, Relaxed)
    }

    /// Sections made since boot because a hart had no spare (`debug_stat` 445, WN3).
    pub static SECTIONS_MADE: AtomicU64 = AtomicU64::new(0);

    pub fn set_full_path(on: bool) {
        FULL_PATH.store(on, Relaxed);
    }

    pub fn full_path() -> bool {
        FULL_PATH.load(Relaxed)
    }

    static AT_CALL_WAKE: AtomicU64 = AtomicU64::new(0); // the thread to arm when its `channel_call` next wakes, plus one

    /// Arm persistently, when the calling thread's `channel_call` next wakes from its wait for the reply (WN6: its entry and its send may be
    /// refused, what the test is about is what follows the reply).
    pub fn arm_at_call_wake() {
        AT_CALL_WAKE.store(crate::thread::current().saturating_add(1), Relaxed);
    }

    /// The calling thread's `channel_call` has woken.
    pub fn at_call_wake() {
        let me = crate::thread::current().saturating_add(1);
        if AT_CALL_WAKE
            .compare_exchange(me, 0, Relaxed, Relaxed)
            .is_ok()
        {
            arm_persist(1);
        }
    }

    static AT_WAIT_HALF: AtomicU64 = AtomicU64::new(0); // the thread to arm at its next `channel_reply_wait` wait half, plus one

    /// Arm persistently, at the calling thread's next `channel_reply_wait` wait half (WN3: its write half may be refused, its wait may not).
    pub fn arm_at_wait_half() {
        AT_WAIT_HALF.store(crate::thread::current().saturating_add(1), Relaxed);
    }

    /// The calling thread's `channel_reply_wait` has sent its message and waits now.
    pub fn at_wait_half() {
        let me = crate::thread::current().saturating_add(1);
        if AT_WAIT_HALF
            .compare_exchange(me, 0, Relaxed, Relaxed)
            .is_ok()
        {
            arm_persist(1);
        }
    }

    /// Arm persistently, at the calling thread's next park of a call (WN2: a call sleeps before it is parked, and a sleeper makes its rooms again when it
    /// wakes, waiting for the memory).
    pub fn arm_at_park() {
        AT_PARK.store(crate::thread::current().saturating_add(1), Relaxed);
    }

    /// The calling thread is about to park a call.
    pub fn at_park() {
        let me = crate::thread::current().saturating_add(1);
        if AT_PARK.compare_exchange(me, 0, Relaxed, Relaxed).is_ok() {
            arm_persist(1);
        }
    }

    static AT_PARKED: AtomicU64 = AtomicU64::new(0); // the thread that finds no section after its next parked wait, plus one

    /// The calling thread finds no section (`set_no_section`) from the next time one of its calls gives the hart's back to sleep (`CallCx::park`).
    pub fn arm_at_parked_wait() {
        AT_PARKED.store(crate::thread::current().saturating_add(1), Relaxed);
    }

    /// The calling thread's call has given its section back and is about to wait.
    pub fn at_parked_wait() {
        let me = crate::thread::current().saturating_add(1);
        if AT_PARKED.compare_exchange(me, 0, Relaxed, Relaxed).is_ok() {
            set_no_section(true);
        }
    }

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
        AT_PARK.store(0, Relaxed);
        AT_WAIT_HALF.store(0, Relaxed);
        AT_CALL_WAKE.store(0, Relaxed);
        AT_PARKED.store(0, Relaxed);
        PAUSED.store(false, Relaxed);
        PERSIST.store(false, Relaxed);
        FULL_PATH.store(false, Relaxed);
        NO_SECTION.store(0, Relaxed);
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
        // (class N is not refused at the floor, so it is not failed here either: inside `nofail`, or with a scheduler lock held; not counted either, so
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
/// sleep and wake, and teardown): with no headroom and no room in the commit they take the class-N reserve's frames (OD223), which class R cannot
/// (the leaf's floor), and the `fault-alloc` sweep does not fail them.
/// Each use is counted by the docs check
/// (`scripts/check_docs.py`), so the class cannot grow silently.
#[track_caller]
pub fn nofail<R>(f: impl FnOnce() -> R) -> R {
    // (interrupts off for the whole of `f`, so that the count is this hart's and no switch can come inside it: `irq::off` makes the switch a wake asked for at
    // *its* end, a preempt point, and a thread that is switched away with the count raised leaves the next thread on this hart in class N with it (smoke 4:
    // the collector's wakes made `thread::wake_many`, whose `irq::off` switched inside the scope, and a user program's 16 KiB `vmo_read` was class N). The
    // switch point asserts the count is zero, `reschedule`. Already off, as at every use but a few: this is a no-op.)
    irq::off(|| {
        let me = crate::percpu::this();
        me.nofail_depth.fetch_add(1, Ordering::Relaxed);
        let r = f();
        me.nofail_depth.fetch_sub(1, Ordering::Relaxed);
        r
    })
}

/// Run `f`, which may ask the heap for a block above the stated order (`kcore::chunkvec::BLOCK_ORDER`, OD227 point 7): a buffer that lives for
/// one call (a program's image or a segment's copy, a self-test's), never a table that grows with the system, which is a `ChunkVec` and asks
/// for no block above it. Outside such a scope a debug kernel panics at a run above the stated order (`run_rules`). Interrupts are off for
/// `f`, so the count is this hart's for the whole of it: wrap the allocation, not the work. Each use is counted by the docs check
/// (`scripts/check_docs.py`), so the exceptions cannot grow silently.
pub fn transient<R>(f: impl FnOnce() -> R) -> R {
    irq::off(|| {
        let me = crate::percpu::this();
        me.transient_depth.fetch_add(1, Ordering::Relaxed);
        let r = f();
        me.transient_depth.fetch_sub(1, Ordering::Relaxed);
        r
    })
}

/// A debug kernel's checks of a run of `order` (for a request of `size` bytes), with interrupts off (OD227):
///
/// * point 7: no run above the stated order outside `transient`: the long-lived tables are in blocks of at most it (`ChunkVec`), so a larger
///   run is a table that grows as one block, which a fragmented machine may not have room for although the commit has;
/// * point 3: no class-R run larger than the headroom's low mark where this hart may not enter the ledger's gate: such a run is paid from the headroom
///   alone, and the headroom is only kept above the low mark (`at_jobs`), so a larger one could be refused while the commit has room. Every
///   run of the stated order or less fits (16 frames against 512).
#[cfg(debug_assertions)]
#[inline(never)]
#[allow(clippy::panic)] // INVARIANT: a debug kernel's check of a kernel bug (the run's caller), never a user's doing
fn run_rules(order: usize, size: usize) {
    use kcore::chunkvec::{run_rule, RunBreak};
    let transient = crate::percpu::this()
        .transient_depth
        .load(Ordering::Relaxed)
        != 0;
    // (LGS2: every hart may charge the commit, so no class-R run is paid from the headroom alone: the rule's third case cannot arise)
    match run_rule(order, transient, class_here() == Class::R, true, HEADROOM_LOW) {
        Ok(()) => {}
        Err(RunBreak::AboveOrder) => panic!(
            "a heap run of order {order} ({size} bytes) outside heap::transient: a table that grows as one block past the stated order (OD227 point 7) {}",
            crate::Trace
        ),
        Err(RunBreak::BeyondHeadroom) => panic!(
            "a heap run of {size} bytes where JOBS cannot be taken: larger than the headroom's low mark, it could be refused with room in the commit (OD227) {}",
            crate::Trace
        ),
    }
}

#[global_allocator]
static ALLOCATOR: IrqSafeHeap = IrqSafeHeap;

/// What the heap holds, read under its lock: see [`locked`].
pub struct Held {
    /// The runs' frames.
    pub run_frames: usize,
    /// Frames of charged headroom.
    pub headroom: usize,
    /// Frames drawn from the class-N reserve, uncharged.
    pub drawn: usize,
    /// The frames the heap holds: the slabs' and the runs'.
    pub frames_held: usize,
}

/// Run `f` with the `HEAP` lock held (interrupts off), given what the heap holds then. No slab is refilled or emptied and no run taken or
/// given back while `f` runs, so a frame cache's or the leaf's count read inside it agrees with the heap's (the frame ledger's audit and the
/// leak oracle, T271). `f` must not allocate (the heap's lock is not reentrant); it may read the leaf's free count (one take of `PALLOC`) and the
/// caches' mirrors (and a self-test takes and frees a frame in it, to check the order).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: frame counts, each at most the machine's frames
pub fn locked<R>(f: impl FnOnce(Held) -> R) -> R {
    with_heaps(|h| {
        f(Held {
            run_frames: h.run_frames,
            headroom: usize::try_from(acct().headroom()).unwrap_or(usize::MAX),
            drawn: usize::try_from(acct().drawn()).unwrap_or(usize::MAX),
            frames_held: h.slab.frames() + h.promise.frames() + h.run_frames,
        })
    })
}

/// The heap's charge was taken (T255). The negative control `fault-heap-uncharged` tops its headroom up and charges its runs without the
/// charge: the exhaustion test, or the ledger's audit (L7, L4), must then fail.
const CHARGED: bool = cfg!(not(feature = "fault-heap-uncharged"));

/// How long after a top-up the commit cut short the heap leaves it alone (a millisecond: the commit frees up only as calls give memory back).
const RETRY_NS: u64 = 1_000_000;

/// The heap's charges the commit refused at an allocation and the headroom top-ups it cut short, `(charges, top-ups)` (`debug_stat` 234,
/// 235).
pub fn refusals() -> (u64, u64) {
    (
        CHARGES_REFUSED.load(Ordering::Relaxed),
        HEADROOM_REFUSED.load(Ordering::Relaxed),
    )
}

/// Slab frames taken inline and small requests the slabs could not serve (refused), `(refills, refused)` (`debug_stat` 251, 252).
pub fn inline_stats() -> (u64, u64) {
    (
        INLINE_REFILLS.load(Ordering::Relaxed),
        FALLBACKS.load(Ordering::Relaxed),
    )
}

/// Frames of ordinary charged headroom now (the account's word, read with no lock; 0 before the heap is ready).
pub fn headroom() -> usize {
    if READY.load(Ordering::Acquire) {
        ordinary()
    } else {
        0
    }
}

/// Frames of headroom kept for promised index leaves now (OD228; the account's word, read with no lock).
pub fn promised() -> usize {
    if READY.load(Ordering::Acquire) {
        usize::try_from(acct().promised()).unwrap_or(usize::MAX)
    } else {
        0
    }
}

/// Frames taken for promised builds since boot, and those of them not paid from the promise (OD229, `debug_stat` 261, 262).
pub fn promise_takes() -> (u64, u64) {
    (
        PROMISE_TAKES.load(Ordering::Relaxed),
        PROMISE_UNPAID.load(Ordering::Relaxed),
    )
}

/// Frames drawn from the class-N reserve now, and the most ever drawn at once (`debug_stat` 253, 254).
pub fn drawn() -> (u64, u64) {
    if !READY.load(Ordering::Acquire) {
        return (0, 0);
    }
    (acct().drawn(), acct().drawn_most())
}

/// The frames the heap holds (slabs and runs), read under its lock (`debug_stat` 239).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: frame counts, each at most the machine's frames
pub fn frames_held() -> usize {
    with_heaps(|h| h.slab.frames() + h.promise.frames() + h.run_frames)
}

/// The largest heap request since boot in bytes, and the runs asked for of `order` (`debug_stat` 255, 256).
pub fn run_stats(order: u64) -> (u64, u64) {
    (
        LARGEST.load(Ordering::Relaxed) as u64,
        usize::try_from(order)
            .ok()
            .and_then(|o| RUN_ORDERS.get(o))
            .map_or(0, |c| c.load(Ordering::Relaxed)),
    )
}

/// The early-boot arena: `(bytes used, its size, frees counted, requests refused)` (`debug_stat` 257 is the first).
pub fn arena_stats() -> (usize, usize, usize, usize) {
    with_heaps(|h| {
        (
            h.arena.used(),
            h.arena.cap(),
            ARENA_FREES.load(Ordering::Relaxed),
            h.arena.refused(),
        )
    })
}

/// When a charge of the heap's was last cut short by the commit (nanoseconds since boot; 0: never, or a credit since made it worth trying
/// again).
static HEADROOM_REFUSED_AT: AtomicU64 = AtomicU64::new(0);

/// Was a charge cut short by the commit less than `RETRY_NS` ago?
fn headroom_backing_off() -> bool {
    let at = HEADROOM_REFUSED_AT.load(Ordering::Relaxed);
    at != 0 && crate::thread::now_ns().saturating_sub(at) < RETRY_NS
}

/// Does the heap want a safe point? A lock-free check, so an idle hart can look without taking a lock for nothing.
pub fn needs_service() -> bool {
    headroom_wants_service()
        || crate::kmem::cache_wants_flush()
        || runs_want_flush()
        || crate::kstack::cache_wants_flush()
}

/// Is the headroom outside its marks (below the low one, or frames drawn from the reserve, and not backing off; or above the high one)?
fn headroom_wants_service() -> bool {
    if !READY.load(Ordering::Relaxed) {
        return false;
    }
    let h = ordinary();
    let owed = h < HEADROOM_LOW || acct().drawn() != 0;
    (owed && !headroom_backing_off()) || h > HEADROOM_HIGH
}

/// The safe point: the heap's charged headroom between its marks, and what it drew from the class-N reserve charged (see the module comment).
/// Enters the ledger's gate and takes `HEAP` itself, so the caller needs neither; never from inside `irq::window()` (T206).
pub fn service() {
    // (T255, FC1: frames are tight, so this hart's cache goes back to the leaf here, where no memory lock is held)
    if crate::kmem::cache_wants_flush() {
        crate::kmem::flush_frame_cache();
    }
    // (MLK4: and the runs it holds, which are the heap's frames and which the leaf needs back as much as the frames in its cache)
    if runs_want_flush() {
        flush_run_cache();
    }
    if crate::kstack::cache_wants_flush() {
        crate::kstack::flush_cache();
    }
    if headroom_wants_service() {
        rebalance_headroom();
    }
}

/// Settle the heap's charge (OD223, OD225): what was drawn from the class-N reserve is charged to `Own::Heap` as far as the commit allows (it
/// is then no longer the reserve's), and the headroom is brought to [`HEADROOM_TARGET`]: what is missing charged, as far as the commit allows,
/// or what is above the target credited. With no lock (LGS2, OD341): each transfer between the commit and the account is one move of the
/// machine's (`kcore::machine::Machine::heap_top_up` and its kin), which the frame ledger's audit waits out; one hart settles at a time (a
/// hart that finds another settling leaves it to that one).
fn rebalance_headroom() -> bool {
    rebalance(false)
}

/// One hart settles at a time (`rebalance`): set while one does.
static REBALANCING: AtomicBool = AtomicBool::new(false);

/// OD227: the ledger's gate was just entered on this hart (`kmem::jobs`, or a memory session's tail): a headroom below its low mark or a draw on the
/// class-N reserve is settled here, as a safe point would settle it, so a long call that holds memory locks section after section finds its
/// headroom topped up at each. No lock is taken (LGS2): the account and the commit are the machine's atomics.
pub fn at_jobs() {
    if !READY.load(Ordering::Relaxed) {
        return;
    }
    acct_path(|| {
        let h = ordinary();
        let owed = h < HEADROOM_LOW || acct().drawn() != 0;
        // (a surplus, a large run just freed, is credited here too, so a commit later in the same call is not refused for it)
        // (OD308, review: the input counts the headroom at its target, so a commit that is short of room must be able to take the surplus above
        // the target back as commit, or CRITICAL is unreachable while the heap rests between its target and its high mark; the credit moves no
        // level. The room is the counter's estimate, below the exact room by the harts' stock: a credit made a little early)
        let short = CHARGED && h > HEADROOM_TARGET && {
            let c = crate::kmem::machine().commit();
            c.limit().saturating_sub(c.charged()) < h.saturating_sub(HEADROOM_TARGET) as u64
        };
        if (owed && !headroom_backing_off()) || h > HEADROOM_HIGH || short {
            rebalance(false);
        }
    });
}

/// The end of a memory section that is inside the ledger's gate (`vmofam`; OD228): the commit the section charged for promised index leaves (the machine's
/// grant, `Jobs::charge_heap_grant`) becomes the heap's promised headroom, the promised part is set to what the machine's VMOs are now promised
/// (`vmofam::promised_bytes`, the families' totals: what touches built or calls gave back is ordinary headroom again), and the headroom is
/// settled as `at_jobs` would settle it. No lock is taken (LGS2).
pub fn at_section_end() {
    if !READY.load(Ordering::Relaxed) {
        return;
    }
    acct_path(|| {
        let moves = acct().drawn_moves();
        if crate::kmem::machine().take_heap_grant() != 0 {
            PROMISE_MOVED.store(true, Ordering::Relaxed);
        }
        set_promised();
        settle(moves);
    });
    at_jobs();
}

/// The end of a memory section that did not enter the ledger's gate but whose promises moved (a fault built a promised leaf, T311): the promised part set
/// as `at_section_end` sets it, with no lock (a section outside the ledger's gate charged no grant).
pub fn at_section_end_unledgered() {
    if !READY.load(Ordering::Relaxed) {
        return;
    }
    acct_path(set_promised);
}

/// The frames of headroom the promised part keeps above the promises (OD229): `PROMISE_SLACK` for the pool's rounding to whole frames, and for every hart the
/// frames its magazines of the pool can strand (MLK4): the spare objects a hart caches cannot serve a promised build on another, so the pool may need frames
/// the promises did not count. A magazine holds at most `PROMISE_MAGAZINE_SIZE` objects of a class (half as many of the biggest two), 10,176 bytes a hart
/// at most (2.5 frames), a frame of rounding for each of the eight classes beside it, and one more for the second object of the biggest class (a slab of it holds one): 10 frames a hart.
pub fn promise_slack() -> u64 {
    kcore::heapacct::PROMISE_SLACK
        .saturating_add((crate::percpu::count() as u64).saturating_mul(PROMISE_SLACK_PER_HART))
}

/// The frames a hart's magazines of the promise pool add to the promised part's slack (see [`promise_slack`]).
pub const PROMISE_SLACK_PER_HART: u64 = slab::CLASSES as u64 + 2;

/// The promised part set from the families' promises (`vmofam::promised_bytes`): sections of unrelated families end at once (T311), so each
/// setting reads the promises again after it and sets the part again if they moved meanwhile; a section publishes its family's promise
/// before it sets the part, so the last setting of all is made from a reading taken after every publication, and the part never ends below
/// what the promises need. A setting that reads a promise not yet lowered by a build under way keeps that build's share once more, until its
/// own section's end: more promised headroom, never less.
fn set_promised() {
    let want = || {
        kcore::pagemap::promise_frames(crate::vmofam::promised_bytes())
            .saturating_add(promise_slack())
    };
    PROMISE_MOVED.store(false, Ordering::Relaxed);
    let mut units = want();
    loop {
        acct().set_promised(units);
        let again = want();
        if again == units {
            break;
        }
        units = again;
    }
}

/// The settling itself (see [`rebalance_headroom`]). `wait`: wait for another hart's to end and settle after it (a self-test that needs the
/// headroom at its target); else leave it to that hart. `false` if it was left to another hart.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `paid <= want`, `have < target` where subtracted
fn rebalance(wait: bool) -> bool {
    while REBALANCING
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        if !wait {
            return false;
        }
        core::hint::spin_loop();
    }
    acct_path(|| {
        let m = crate::kmem::machine();
        let a = m.heap();
        let moves = a.drawn_moves();
        // (a grant for promised index leaves not yet handed over is the heap's now: OD228; the next section end sets the promised part from it)
        if m.take_heap_grant() != 0 {
            PROMISE_MOVED.store(true, Ordering::Relaxed);
        }
        let mut short = false;
        let target = HEADROOM_TARGET as u64;
        // (a surplus is credited first: the commit it gives back pays for the repay of what was drawn, which a full commit would otherwise
        // refuse, T343 review)
        if a.ordinary() > target {
            if CHARGED {
                m.heap_surplus(target);
            } else {
                a.surplus(target);
            }
        }
        let owe = a.drawn();
        if owe > 0 {
            let paid = if CHARGED {
                m.heap_repay(owe)
            } else {
                a.repay(owe);
                owe
            };
            short |= paid < owe;
        }
        let have = a.ordinary();
        if have < target {
            let want = target - have;
            let paid = if CHARGED {
                m.heap_top_up(want)
            } else {
                a.top_up(want);
                want
            };
            if paid < want {
                HEADROOM_REFUSED.fetch_add(1, Ordering::Relaxed);
                short = true;
            }
        }
        if short {
            HEADROOM_REFUSED_AT.store(crate::thread::now_ns().max(1), Ordering::Relaxed);
        } else {
            // (a charge that went through, or a credit: a reason to try again)
            HEADROOM_REFUSED_AT.store(0, Ordering::Relaxed);
        }
        settle(moves);
    });
    REBALANCING.store(false, Ordering::Release);
    true
}

/// Top the headroom up to its target now, whatever its low mark says (the boot self-test `slabs_refill_inline_without_a_pool`, which needs the
/// units for its burst to be there rather than left by the tests before it). Takes no lock but `PALLOC` (LGS2).
pub fn top_up_headroom() {
    rebalance(true);
}

/// The frame allocator and the job ledger exist (`kmem::init`): the heap's first headroom is charged and from here every allocation is a slab
/// object or a run; the early-boot arena serves no more.
pub fn init_frames() {
    crate::irq::off(|| {
        rebalance(true); // (the slabs' first frames are paid for)
        READY.store(true, Ordering::Release);
    });
}

/// The leak oracle in one take of the heap lock: the bytes in use, negated (the small objects in use at their class's size, the runs at their
/// frames'), wrapping, so the value is only for comparing with another taken at a quiet time (an equal pair means nothing was kept; `before -
/// after` is the bytes kept). The arena is not in it: nothing is taken from it after boot.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: class < CLASSES; the sums are bounded by the memory the heap holds, and the arithmetic that could wrap is wrapping on purpose
pub fn leak_oracle() -> usize {
    with_heaps(|h| {
        // (the runs the harts' caches hold are the heap's and not in use, as the objects in the magazines are)
        let mut used = h.run_frames.saturating_sub(cached_run_frames()) * PAGE_SIZE as usize;
        for class in 0..slab::CLASSES {
            let cached: usize = (0..crate::percpu::count())
                .map(|i| crate::percpu::hart(i).magazines.len(class))
                .sum();
            let promise_cached: usize = (0..crate::percpu::count())
                .map(|i| crate::percpu::hart(i).promise_mags.len(class))
                .sum();
            used += (h.slab.objects_of(class).saturating_sub(cached)
                + h.promise.objects_of(class).saturating_sub(promise_cached))
                * slab::CLASS_SIZES[class];
        }
        0usize.wrapping_sub(used)
    })
}

/// How many frees the heap refused so far (a double free, a stray or misaligned address, a run of the wrong size): zero unless the kernel has
/// a bug.
pub fn slab_violations() -> usize {
    SLAB_VIOLATIONS.load(Ordering::Relaxed)
}
