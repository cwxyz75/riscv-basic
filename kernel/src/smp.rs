//! Secondary harts (S5a, spec section 3): discovery through the SBI hart-state-management
//! extension, the entry code they start in, and the IPI. In S5a the secondaries only idle: each
//! takes its own timer interrupts and inter-hart interrupts and counts them; the scheduler and every
//! piece of shared kernel state stay on the boot hart (the big kernel lock arrives in S5b).

use crate::arch::sbi::*;
use crate::console::Console;
use crate::percpu::{self, IPI_RESCHED};
use crate::{irq, kmem, timer};
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use kcore::harts::HartSet;

/// Per-hart boot stacks: 32 KiB each, like every kernel thread, with a canary at the bottom (`stack_canaries_intact` checks it). The boot hart's is the linker's
/// (`kmem::boot_stack`); each secondary's is made on the heap (OD279: a table sized from the device tree's count, not a static array of 64) before its hart is
/// started, and its address is in the direct map, which the early table maps too, so the entry assembly can use it before the hart installs the kernel table.
pub const CANARY: u64 = 0xdead_beef_cafe_f00d;
const STACK_BYTES: usize = 32 * 1024;
/// The top of each hart's boot stack (direct-map addresses; entry 0 unused), read by the entry assembly through this pointer: an array of `percpu::count()` entries, made by
/// `size_for`, never freed. Null until then.
#[no_mangle]
static SECONDARY_STACK_TOPS: core::sync::atomic::AtomicPtr<AtomicUsize> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Harts found and started (including the boot hart).
static STARTED: AtomicUsize = AtomicUsize::new(1);

/// The ASID width the boot hart implements (L18), probed once before the secondaries start; 0 before.
static ASID_BITS: AtomicU32 = AtomicU32::new(0);

/// How many bits of ASID the harts implement (every hart the same, or the boot stopped: T205 (4)); the address-space allocator hands out ASIDs
/// from this field. 1 for a hart with none (ASIDLEN 0: correct, and slow, since every return then reinstalls).
pub fn asid_bits() -> u32 {
    ASID_BITS.load(Ordering::Relaxed)
}

/// A secondary's own probe of its ASID width (L18, T205 (4)): a hart with fewer bits than the boot hart would take an ASID it cannot hold
/// for another's (two spaces sharing its truncated tag), and one with more is not what the allocator counted on: the boot stops, naming it.
/// On the secondary's start, after its kernel table is installed, with interrupts off (`arch::asid_bits`' contract).
fn check_asid_width() {
    let here = crate::arch::asid_bits();
    let boot = asid_bits();
    assert!(
        here == boot,
        "harts disagree on the ASID width: {here} bits on hart {}, {boot} on the boot hart",
        percpu::this().index.load(Ordering::Relaxed)
    );
}

/// What a secondary hart does once it has a stack and the early table (Rust from here).
#[no_mangle]
extern "C" fn secondary_main(hart_id: usize, index: usize) -> ! {
    percpu::bind(index, hart_id);
    let tp = crate::arch::thread_pointer();
    percpu::this().tp_seen.store(tp, Ordering::Relaxed);
    crate::trap::init(); // the trap vector
                         // FPU and vector unit off, like the boot hart (thread::init), so any use traps.
                         // SAFETY: a secondary hart's own start, before any user thread has run on it.
    unsafe { crate::arch::lazy_units_off() };
    // Leave the early table for the kernel's own.
    let token = kmem::KERNEL_ASPACE.load(Ordering::SeqCst);
    // SAFETY: the kernel table maps everything this code runs from and touches (the image, the
    // direct map, the devices in use); installing it drops the early table's translations.
    unsafe { crate::arch::aspace_install(token) };
    check_asid_width(); // (L18, T205 (4): the same ASID width as the boot hart; the kernel table is in, interrupts are off)
    timer::start();
    irq::enable_timer_interrupt();
    crate::fp::check_hart(); // (PL2: the same vector register length as the boot hart)
    crate::fp::enable_cache_block_ops_or_stop(); // (PL3)
    crate::aia::init_hart(); // (the inter-hart interrupt is a message in this hart's IMSIC file)
    percpu::this().online.store(true, Ordering::SeqCst);
    crate::quiesce::park_if_held(); // (MLK1: the audit may have read the online flags before this one was set)
    crate::user::publish_harts_online(); // (HT1: a hart that comes up after the data page was made counts in it too; no lock, no allocation)
    percpu::this()
        .hart_state
        .store(percpu::HART_ONLINE, Ordering::Release);
    // Parked until the boot hart has set up the scheduler (interrupts on, touching nothing
    // shared), then this hart joins it for good.
    irq::enable();
    timer::program(Some(timer::now_ns() + 1_000_000)); // (the poll for the scheduler: see the timer branch of the trap handler)
    loop {
        if crate::thread::scheduler_exists() {
            crate::thread::join_scheduler();
        }
        crate::arch::cpu_idle();
    }
}

/// The inter-hart interrupt handler (called from the trap handler on any hart, after the IMSIC message was claimed): take the reasons, count.
pub fn ipi_interrupt() -> u32 {
    let me = percpu::this();
    // take the reasons first, then count: whoever sees the count move sees the bits already gone
    let reasons = me.pending.swap(0, Ordering::SeqCst);
    if reasons & percpu::IPI_PAUSE != 0 {
        // (MLK1: the frame ledger's audit stops every other hart where it takes an interrupt, which is outside every section and frame operation)
        crate::quiesce::park();
    }
    if reasons & percpu::IPI_WORK != 0 {
        do_work(me);
    }
    if reasons & percpu::IPI_RESCHED != 0 {
        me.resched_ipis.fetch_add(1, Ordering::SeqCst);
    }
    me.ipis.fetch_add(1, Ordering::SeqCst);
    reasons
}

/// Send `reason` to hart `index` (a message to its IMSIC file).
pub fn send_ipi(index: usize, reason: u32) {
    crate::chaos::point(crate::chaos::Point::BeforeIpi);
    let target = percpu::hart(index);
    target.pending.fetch_or(reason, Ordering::SeqCst);
    crate::aia::send_ipi(target.hart_id.load(Ordering::Relaxed));
}

/// The device tree's harts (OD279): the firmware ids it lists under `/cpus`, the boot hart first, or just the boot hart when the tree does not list it (said on the
/// console). A tree that lists more than `kcore::harts::MAX_HARTS` is refused here, with a message, and the boot stops: no hart is left out.
fn listed_harts(boot_hart_id: usize) -> alloc::vec::Vec<u32> {
    // (the tree's harts are read a node at a time and never held, T340)
    let parsed =
        crate::dtb::dtb_blob().map(|b| kcore::harts::boot_ids_from_blob(b, boot_hart_id as u32));
    // (a tree too big for the parser's limits is a tree with too many of something: refused like one with too many harts, not read as one hart)
    if let Some(Err(kcore::fdt::FdtError::TooBig)) = parsed {
        panic!(
            "the device tree is larger than the limits allow (at most {} harts)",
            kcore::harts::MAX_HARTS
        );
    }
    let ids = parsed.and_then(Result::ok);
    match ids {
        Some(Err(too_many)) => panic!("{too_many}"),
        Some(Ok(Some(ids))) => ids,
        _ => {
            let _ = writeln!(
                Console,
                "the tree does not list the boot hart {boot_hart_id}: one hart"
            );
            alloc::vec![boot_hart_id as u32]
        }
    }
}

/// Size every per-hart table for the machine (OD279, KSC5): the count is the harts the device tree lists. Once, on the boot hart, after the heap has frames
/// (`heap::init_frames`) and before any other hart starts. Returns the firmware ids the tree lists (boot hart first), which `start_secondaries` starts.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub fn size_for(boot_hart_id: usize) -> alloc::vec::Vec<u32> {
    let ids = listed_harts(boot_hart_id);
    let count = ids.len();
    percpu::size_for(count);
    crate::thread::size_for(count);
    crate::kmem::size_for(count);
    crate::vmofam::size_for(count);
    crate::stalldiag::size_for(count);
    crate::pause::size_for(count);
    crate::quiesce::size_for(count);
    crate::latency::size_for(count);
    crate::chaos::size_for(count);
    crate::user::size_for(count);
    crate::arch::size_for(count);
    #[cfg(not(feature = "release"))]
    crate::smp_tests::size_for(count);
    let tops: alloc::vec::Vec<AtomicUsize> = (0..count).map(|_| AtomicUsize::new(0)).collect();
    let tops: &'static mut [AtomicUsize] = alloc::boxed::Box::leak(tops.into_boxed_slice());
    SECONDARY_STACK_TOPS.store(tops.as_mut_ptr(), Ordering::Release);
    ids
}

/// Make hart `index`'s boot stack (zeroed, with its canary at the bottom) and publish its top for the entry assembly.
fn make_boot_stack(index: usize) {
    let layout = core::alloc::Layout::from_size_align(STACK_BYTES, 16);
    let Ok(layout) = layout else { return };
    // SAFETY: the layout has a non-zero size; the stack is zeroed memory nothing else points at, and lives for ever.
    let base = unsafe { alloc::alloc::alloc_zeroed(layout) };
    assert!(!base.is_null(), "the boot stack of hart {index}");
    // SAFETY: the first word of the block just made.
    unsafe { (base as *mut u64).write(CANARY) };
    let tops = SECONDARY_STACK_TOPS.load(Ordering::Acquire);
    assert!(
        !tops.is_null() && index < percpu::count(),
        "hart {index} has no boot stack slot"
    );
    // SAFETY: `index` is below the `percpu::count()` entries `size_for` made; the entry is written before this hart is started (the firmware's `hart_start` orders it).
    unsafe { &*tops.add(index) }.store(base as usize + STACK_BYTES, Ordering::SeqCst);
}

/// The top of hart `index`'s boot stack (0: it has none, the boot hart's is the linker's).
fn boot_stack_top(index: usize) -> usize {
    let tops = SECONDARY_STACK_TOPS.load(Ordering::Acquire);
    if tops.is_null() || index == 0 || index >= percpu::count() {
        return 0;
    }
    // SAFETY: as `make_boot_stack`.
    unsafe { &*tops.add(index) }.load(Ordering::Relaxed)
}

/// Find the other harts and start them: `ids` is what `size_for` returned. Needs `kmem::init` (the kernel table) and the heap.
/// Returns how many harts run (the boot hart included).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub fn start_secondaries(ids: &[u32]) -> usize {
    // (L18, T205 (4): the boot hart's ASID width, which the allocator will hand out from and every secondary must match; the kernel table is
    // installed and interrupts are off)
    ASID_BITS.store(crate::arch::asid_bits(), Ordering::Relaxed);
    let entry_phys = secondary_entry as *const () as usize - crate::arch::kernel_delta() as usize;
    // the harts the tree lists (any ids, any order; the boot hart is index 0): a hart's index is its place in this list
    let mut next = 1;
    for &id in ids.iter().skip(1) {
        let id = id as usize;
        let r = sbi(EID_HSM, FID_HART_GET_STATUS, id, 0, 0);
        if r.error != 0 {
            continue; // no such hart
        }
        // (`next` is below the count the tables were sized for: it counts harts the tree lists, and the tree's listing is what sized them)
        debug_assert!(next < percpu::count());
        if r.value != HSM_STOPPED {
            // already running or starting: not ours to start
            let _ = writeln!(
                Console,
                "hart {id}: not stopped (state {}), left alone",
                r.value
            );
            continue;
        }
        if !crate::aia::lists_hart(id) {
            // an inter-hart interrupt could never reach it (PL6): it stays stopped
            let _ = writeln!(Console, "hart {id}: not in the IMSIC, left stopped");
            continue;
        }
        // dense index `next`; the record's ids are filled in by the hart itself, but the target
        // of an IPI needs its hart id before then, so set it here too
        percpu::hart(next).hart_id.store(id, Ordering::Relaxed);
        percpu::hart(next).index.store(next, Ordering::Relaxed);
        if boot_stack_top(next) == 0 {
            make_boot_stack(next); // (a slot whose start failed keeps its stack for the next id)
        }
        let start = sbi(EID_HSM, FID_HART_START, id, entry_phys, next);
        if start.error == 0 {
            next += 1;
        } else {
            let _ = writeln!(Console, "hart {id}: hart_start failed ({})", start.error);
        }
    }
    STARTED.store(next, Ordering::SeqCst);
    crate::arch::set_rfence_order(next);
    // wait (bounded) for every started hart
    let deadline = timer::now() + timer::cycles_from_ns(2_000_000_000 + 100_000_000 * next as u64); // 2 s and 0.1 s per hart (emulated harts start slowly)
    for i in 1..next {
        while !percpu::hart(i).online.load(Ordering::Acquire) {
            if timer::now() > deadline {
                break;
            }
            core::hint::spin_loop();
        }
    }
    next
}

/// Are the canaries at the bottom of every started hart's boot stack intact? (The boot hart's stack is the linker's and has none.)
pub fn stack_canaries_intact() -> bool {
    (1..started()).all(|i| match boot_stack(i) {
        // SAFETY: reads the first word of a started secondary's stack, a block `make_boot_stack` made (at least `STACK_BYTES` long, its bottom the canary) and never frees.
        Some((low, _)) => (unsafe { *(low as usize as *const u64) }) == CANARY,
        None => false, // (a started hart has a stack: one without is not intact)
    })
}

/// Hart `index`'s boot stack, `[low, high)`, where it starts and its idle thread runs (T266: the panic trace's bounds). The boot hart's
/// is the linker's; a secondary's is the block `make_boot_stack` made for it (whose first word is the canary).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a started hart's top is at least STACK_BYTES (a block of that size ends there)
pub fn boot_stack(index: usize) -> Option<(u64, u64)> {
    if index == 0 {
        return Some(kmem::boot_stack());
    }
    match boot_stack_top(index) {
        0 => None,
        top => Some(((top - STACK_BYTES) as u64, top as u64)),
    }
}

/// How many harts were started (the boot hart included).
pub fn started() -> usize {
    STARTED.load(Ordering::SeqCst)
}

/// How many of them are online.
pub fn online() -> usize {
    (0..started())
        .filter(|&i| percpu::hart(i).online.load(Ordering::Acquire))
        .count()
}

/// Is hart `index` online?
pub fn is_online(index: usize) -> bool {
    index < started() && percpu::hart(index).online.load(Ordering::Acquire)
}

/// The online harts as a set (OD279: sized for the machine, `percpu::count()`; a hart index is its bit, as in `kcore::ranon`'s sets).
pub fn online_set() -> HartSet {
    let mut set = HartSet::new(percpu::count());
    for i in 0..started() {
        if percpu::hart(i).online.load(Ordering::Acquire) {
            set.insert(i);
        }
    }
    set
}

/// Word `i` of the online set (harts `64 * i` to `64 * i + 63`): what `debug_stat` 274 answers.
pub fn online_word(i: usize) -> u64 {
    online_set().word(i)
}

#[allow(dead_code)]
pub const RESCHED: u32 = IPI_RESCHED;

// ---- work run in a hart's IPI handler (the big-lock tests) ----

pub const WORK_BKL_COUNT: u32 = 1;
pub const WORK_BKL_PROBE: u32 = 2;

/// The shared counter of the lock-exclusion test: incremented with a deliberately non-atomic
/// read-modify-write, so only mutual exclusion keeps it exact.
pub static LOCK_COUNTER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// When the lock-exclusion test's harts may stop (`time` counter cycles; `WORK_BKL_COUNT` and the boot hart's loop both read it;
/// `u64::MAX` outside the test): the test is bounded in time as well as in count. On a host with fewer cores than emulated harts a
/// hand-over of the big lock (a FIFO ticket lock) waits until the host runs the hart whose turn it is: the test's 160,000 hand-overs
/// at eight harts on a four-core runner took more than 180 s, every secondary hart with its interrupts off and nothing printed (the
/// overnight checked boot of 2026-11-28, run 46098760953).
pub static BKL_UNTIL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(u64::MAX);

/// The increments each hart makes in the exclusion test whatever the time bound says (so a cut-short run still has every hart
/// contending for the lock at once, and a hart that took its interrupt after the bound still counts).
pub const BKL_MIN: u64 = 200;

/// Add one to `LOCK_COUNTER` the racy way (a pause between the load and the store).
pub fn racy_increment() {
    let v = LOCK_COUNTER.load(Ordering::Relaxed);
    core::hint::spin_loop();
    LOCK_COUNTER.store(v + 1, Ordering::Relaxed);
}

/// Whether the exclusion test's loop is done after `done` of `max` increments (`BKL_MIN` at least, then until `BKL_UNTIL`).
pub fn bkl_count_done(done: u64, max: u64, until: u64) -> bool {
    done >= max || (done >= BKL_MIN && timer::now() >= until)
}

fn do_work(me: &percpu::PerHart) {
    // (the self-tests' own work, run from the inter-hart interrupt: its takes of the big lock are the tests', not the interrupt's, ODV2: counted on the path of the
    // kernel's own threads, not `device_interrupt`)
    let was = crate::census::enter_off(crate::census::path::OTHER_THREAD);
    do_work_in(me);
    crate::census::set_path_off(was);
}

fn do_work_in(me: &percpu::PerHart) {
    let arg = me.work_arg.load(Ordering::SeqCst);
    match me.work_kind.load(Ordering::SeqCst) {
        WORK_BKL_COUNT => {
            // up to `arg` increments, `BKL_MIN` at least and then until `BKL_UNTIL`; the result is how many were made (the test sums them)
            let until = BKL_UNTIL.load(Ordering::SeqCst);
            let mut done = 0;
            while !bkl_count_done(done, arg, until) {
                crate::bkl::lock();
                racy_increment();
                crate::bkl::unlock();
                done += 1;
            }
            me.work_result.store(done, Ordering::SeqCst);
        }
        WORK_BKL_PROBE => {
            // for `arg` timer cycles, try the lock over and over; report successes and failures
            let end = timer::now() + arg;
            let (mut ok, mut fail) = (0u64, 0u64);
            while timer::now() < end {
                if crate::bkl::try_lock() {
                    ok += 1;
                    // (the release of a section that touched no object: the end of a section looks for the wakes it owes, which costs the probe more than a failed
                    // try, and `ok` against `fail` is the test's measure of how often the lock is free, so the probe's own cost must not weigh on it)
                    crate::bkl::unlock_quiet();
                } else {
                    fail += 1;
                }
            }
            me.work_result.store(ok | (fail << 32), Ordering::SeqCst);
        }
        _ => {}
    }
    me.work_done.store(true, Ordering::Release);
}

/// Start `kind`/`arg` on hart `index` (not the caller) through an IPI.
pub fn start_work(index: usize, kind: u32, arg: u64) {
    let h = percpu::hart(index);
    h.work_done.store(false, Ordering::SeqCst);
    h.work_kind.store(kind, Ordering::SeqCst);
    h.work_arg.store(arg, Ordering::SeqCst);
    send_ipi(index, percpu::IPI_WORK);
}

/// Wait (bounded, in timer cycles) for the work on hart `index`; returns its result.
pub fn wait_work(index: usize, timeout_cycles: u64) -> Option<u64> {
    let h = percpu::hart(index);
    let end = timer::now() + timeout_cycles;
    while !h.work_done.load(Ordering::Acquire) {
        if timer::now() > end {
            return None;
        }
        core::hint::spin_loop();
    }
    Some(h.work_result.load(Ordering::SeqCst))
}

/// Make every other hart forget its cached translations (S5d, spec section 5): the caller has just changed or removed a mapping **of the kernel's own half**
/// (a trimmed kernel stack, a freed kernel table: global mappings, which every hart has), and frames or page tables may be freed and reused as soon as the
/// big kernel lock is released. SBI RFENCE is performed in M-mode and is synchronous, so it works on a hart that is spinning on the lock with interrupts
/// off. Call it inside the locked region that made the change. A user space's changes go through [`flush_space`], by ASID and range.
pub fn shootdown() {
    if cfg!(feature = "fault-skip-shootdown") {
        return; // negative control: the test that guards this must fail
    }
    // a whole flush of every ASID on every other online hart
    let me = percpu::this().index.load(Ordering::Relaxed);
    crate::arch::tlb_shootdown(&|i| i != me && is_online(i), None, None);
}

/// Flush the translations of one user space that changed (T312, OD158 (1), TLB2, SCHED-SMP-SPEC 3.10): `batch` is what the space's table changed (taken from
/// it, `AddressSpace::take_batch`, **after** the change), and the flush is by the ASIDs the space may be cached under and by the pages that changed, on the
/// harts that ran the space (`ran_on`, read after the change) that are online, and on this hart. `remote` false (the negative controls) leaves the other
/// harts out. Returns the harts reached. Call it inside the locked region that made the change, before the frames the change freed are given back. The steps
/// made are counted on the space (`debug_stat` 272 to 278).
pub fn flush_space(
    cell: &klock::aslock::AsCell,
    batch: &kcore::unmapbatch::UnmapBatch,
    remote: bool,
) -> usize {
    if batch.is_empty() {
        return 0; // (nothing changed since the last flush: no hart can cache what was not taken away)
    }
    let ran_on = cell.ran_on();
    // (the harts first, then the ASIDs, each after a full fence that follows the change: a hart or an ASID noted later walks the changed table; the set is read a bit at
    // a time and nothing is allocated: this runs under locks the heap must not be entered under, OD279)
    let ran = ran_on.after_change();
    let asids = cell.asids().snapshot_after_change();
    flush_steps(&ran, &asids, batch, remote, Some(ran_on))
}

/// `flush_space` for a space that is no longer in a cell (a teardown: `targets` and `asids` were read when its threads were gone). The steps are not
/// counted anywhere.
pub fn flush_gone_space(
    targets: &dyn Fn(usize) -> bool,
    asids: &kcore::asid::AsidSnapshot,
    batch: &kcore::unmapbatch::UnmapBatch,
) -> usize {
    flush_steps(targets, asids, batch, true, None)
}

/// The steps of `batch` for `asids`: on the other online harts of `targets` (when `remote`) through the firmware, and on this hart.
fn flush_steps(
    ran: &dyn Fn(usize) -> bool,
    asids: &kcore::asid::AsidSnapshot,
    batch: &kcore::unmapbatch::UnmapBatch,
    remote: bool,
    stats: Option<&kcore::ranon::RanOn>,
) -> usize {
    use kcore::unmapbatch::Step;
    let remote = remote && !cfg!(feature = "fault-skip-shootdown"); // (the negative control leaves the other harts out)
    let me = percpu::this().index.load(Ordering::Relaxed);
    // (OD279: the set is a test of one hart, `kcore::ranon::is_target`, and nothing is allocated. A hart that comes online part-way starts with a full flush (T260), so
    // being in a later step's group costs it an extra fence and nothing else; one that went offline flushed everything before it cleared its flag, so it is skipped)
    let in_set = |i: usize| kcore::ranon::is_target(ran(i), is_online(i), i, me);
    // (SFU3: the harts of the set are counted once, here, and that count is what the call returns when a step was issued; it was a second walk of every hart after the
    // steps. A hart that changes state meanwhile was asked or not by the firmware call with the set as it stood then, as before)
    let targets = if remote {
        kcore::ranon::count_targets(started(), in_set)
    } else {
        0
    };
    let any = targets != 0;
    let mut issued = false;
    batch.plan(asids, |step| {
        if let Some(s) = stats {
            s.record_step(&step);
        }
        if any {
            match step {
                Step::WholeTlb => crate::arch::tlb_shootdown(&in_set, None, None),
                Step::Asid(a) => crate::arch::tlb_shootdown(&in_set, Some(a), None),
                Step::Range { asid, range } => crate::arch::tlb_shootdown(
                    &in_set,
                    Some(asid),
                    Some((range.start, range.bytes())),
                ),
            }
            // (every hart of the set was asked: the firmware call does not return until it has fenced them all, or the call fails and the kernel stops)
            issued = true;
        }
        match step {
            Step::WholeTlb => crate::arch::tlb_flush_all(),
            Step::Asid(a) => crate::arch::tlb_flush_asid(a),
            Step::Range { asid, range } => {
                kmem::flush_pages(range.start, range.end().saturating_sub(1), asid)
            }
        }
    });
    // what was reached: the harts of the set when a remote step was made (none otherwise)
    if let Some(s) = stats {
        s.record_fence_where(started(), |i| issued && in_set(i));
    }
    kcore::ranon::reached(issued, targets)
}

/// Have every hart in `ran` (the set that ran a space, a bit per index) that is online flushed everything for a generation newer than `gen` since it last
/// installed a tag of it (`asid_seen`)? If so, none caches a translation under an ASID of generation `gen` or older (`kcore::asid::AsidSet::prune`).
pub fn flushed_beyond(ran: &kcore::ranon::RanOn, gen: u64) -> bool {
    ran.peek_iter()
        .all(|i| !is_online(i) || percpu::hart(i).asid_seen.load(Ordering::Relaxed) > gen)
}

/// Executable pages made visible by a fault, and the times the instruction caches were synchronised for them (PL7): counters for the
/// tests (`debug_stat` 110 and 111).
static ICACHE_PAGES: AtomicU64 = AtomicU64::new(0);
static ICACHE_SYNCS: AtomicU64 = AtomicU64::new(0);

/// `pages` executable pages were just mapped into a live address space (a fault): make every hart's instruction fetches agree with memory
/// before the thread runs them (PL7): `fence.i` here and SBI `remote_fence_i` on every other online hart, once for all the pages. A frame
/// the kernel wrote (a program image copied into a VMO, zero-filled lazily) may still sit in a data cache the instruction side has not
/// seen. Invisible on QEMU; correct on hardware by review. Call it inside the locked region of the fault, before the thread returns.
pub fn icache_sync(pages: u64) {
    ICACHE_PAGES.fetch_add(pages, Ordering::Relaxed);
    ICACHE_SYNCS.fetch_add(1, Ordering::Relaxed);
    crate::arch::icache_flush_local();
    let me = percpu::this().index.load(Ordering::Relaxed);
    crate::arch::icache_shootdown(&|i| i != me && is_online(i));
}

/// `process_sync_icache` (T208): `fence.i` here and SBI `remote_fence_i` on every other online hart that has run the space of `cell` (its `ran_on`, SCHED-SMP-SPEC 3.10,
/// TLB2), after the caller's stores of the code (`targets_after_change` begins with a full fence: a hart noted later fetches what was stored). One firmware call
/// whatever the range. A hart that comes online runs `fence.i` before it runs anything (`HART_STARTING`), so one that is not in the set loses nothing. Counted with
/// `icache_sync`'s (`debug_stat` 111).
pub fn icache_sync_space(cell: &klock::aslock::AsCell) {
    ICACHE_SYNCS.fetch_add(1, Ordering::Relaxed);
    let ran = cell.ran_on().after_change();
    crate::arch::icache_flush_local();
    let me = percpu::this().index.load(Ordering::Relaxed);
    let in_set = |i: usize| kcore::ranon::is_target(ran(i), is_online(i), i, me);
    if (0..started()).any(in_set) {
        crate::arch::icache_shootdown(&in_set);
    }
}

/// Executable pages mapped by faults so far.
pub fn icache_pages() -> u64 {
    ICACHE_PAGES.load(Ordering::Relaxed)
}

/// Times `icache_sync` ran.
pub fn icache_syncs() -> u64 {
    ICACHE_SYNCS.load(Ordering::Relaxed)
}

/// Tell every other hart that is part of the scheduler to look at its run state (a kill, for
/// instance, should reach a victim that is running user code on another hart within a tick).
pub fn kick_others() {
    let me = percpu::this().index.load(Ordering::Relaxed);
    for i in 0..started() {
        if i != me && percpu::hart(i).in_sched.load(Ordering::Acquire) {
            send_ipi(i, IPI_RESCHED);
        }
    }
}

/// KSC2 (K6): raise the attention of process `pid`, whose word is `word`: run `mark` (the kill, stop or suspend marks, under the object lock), bump the
/// word, and tell the harts that run a thread of the process (`cur_pid`, published at every return to user mode) to look at their run state. No other hart
/// is sent anything, and no other process's word moves (`kcore::attention::raise` has the protocol). `kick` false is the fault build's kill without its
/// IPI (`fault-skip-kill-ipi`): the word moves and nobody is told.
pub fn raise_attention<R>(
    word: &kcore::attention::Word,
    pid: u64,
    kick: bool,
    mark: impl FnOnce() -> R,
) -> R {
    let me = percpu::this().index.load(Ordering::Relaxed);
    kcore::attention::raise(
        word,
        pid,
        started(),
        mark,
        |i| {
            // (SFU3: a hart publishes 0 whenever it runs no user thread, and the scheduler's switch clears it, so a hart in or out of the scheduler needs no check
            // of its own: one load of the hart's word, and none for this hart. `kcore::attention::published_pid` is the function the loom model reads with)
            if kick && i != me {
                kcore::attention::published_pid(&percpu::hart(i).cur_pid)
            } else {
                0 // (a pid is never 0: no kick)
            }
        },
        |i| {
            percpu::hart(i)
                .attention_kicks
                .fetch_add(1, Ordering::Relaxed);
            send_ipi(i, IPI_RESCHED);
        },
    )
}

/// Does the firmware support a default retentive `hart_suspend`? Learned by trying once: unsupported (or an error) turns it off for good.
static SUSPEND_OFF: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Idle the hart through the firmware's default retentive suspend (SBI HSM `hart_suspend`, KERNEL-V1-SPEC 5.5, PM2): it returns, with
/// all state kept, when an interrupt is pending, like `wfi`. Returns false, having done nothing, if the firmware has no such call (the
/// caller uses `wfi`). Interrupts are off, as for `wfi`.
pub fn suspend_retentive() -> bool {
    if SUSPEND_OFF.load(Ordering::Relaxed) {
        return false;
    }
    let r = sbi(EID_HSM, FID_HART_SUSPEND, 0, 0, 0);
    if r.error != 0 {
        // (not supported, or any other error: off for good, and the caller uses `wfi`)
        let _ = SBI_ERR_NOT_SUPPORTED;
        SUSPEND_OFF.store(true, Ordering::Relaxed);
        return false;
    }
    true
}

/// Whether the firmware's retentive suspend is in use (false until the first idle tries it, and after it failed).
pub fn suspend_supported() -> bool {
    !SUSPEND_OFF.load(Ordering::Relaxed)
}
