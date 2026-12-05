//! Secondary harts (S5a, spec section 3): discovery through the SBI hart-state-management
//! extension, the entry code they start in, and the IPI. In S5a the secondaries only idle: each
//! takes its own timer interrupts and inter-hart interrupts and counts them; the scheduler and every
//! piece of shared kernel state stay on the boot hart (the big kernel lock arrives in S5b).

use crate::arch::sbi::*;
use crate::console::Console;
use crate::percpu::{self, IPI_RESCHED, MAX_HARTS};
use crate::{irq, kmem, timer};
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Per-hart boot stacks: 32 KiB each, like every kernel thread, with a canary at the bottom
/// (`stack_canaries_intact` checks it).
pub const CANARY: u64 = 0xdead_beef_cafe_f00d;
const STACK_BYTES: usize = 32 * 1024;
#[repr(C, align(16))]
struct BootStacks([[u8; STACK_BYTES]; MAX_HARTS]);
static mut BOOT_STACKS: BootStacks = BootStacks([[0; STACK_BYTES]; MAX_HARTS]);
/// The top of each hart's boot stack (virtual addresses), read by the entry assembly.
#[no_mangle]
static mut SECONDARY_STACK_TOPS: [usize; MAX_HARTS] = [0; MAX_HARTS];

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
    percpu::this().online.store(true, Ordering::Release);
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

/// Find the other harts and start them. Needs `kmem::init` (the kernel table) and the heap.
/// Returns how many harts run (the boot hart included).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub fn start_secondaries(boot_hart_id: usize) -> usize {
    // (L18, T205 (4): the boot hart's ASID width, which the allocator will hand out from and every secondary must match; the kernel table is
    // installed and interrupts are off)
    ASID_BITS.store(crate::arch::asid_bits(), Ordering::Relaxed);
    // SAFETY: only this function writes the table, once, before any secondary starts; the stacks
    // are private statics.
    unsafe {
        let stacks = core::ptr::addr_of_mut!(BOOT_STACKS) as usize;
        for i in 0..MAX_HARTS {
            (*core::ptr::addr_of_mut!(SECONDARY_STACK_TOPS))[i] = stacks + (i + 1) * STACK_BYTES;
            *((stacks + i * STACK_BYTES) as *mut u64) = CANARY;
        }
    }
    let entry_phys = secondary_entry as *const () as usize - crate::arch::kernel_delta() as usize;
    // the harts the tree lists (any ids, any order; the boot hart is index 0): a hart's index is its place in this list
    let ids: alloc::vec::Vec<u32> = crate::dtb::dtb_blob()
        .and_then(|b| kcore::fdt::parse(b).ok())
        .and_then(|nodes| kcore::harts::hart_ids(&nodes, boot_hart_id as u32))
        .unwrap_or_else(|| {
            let _ = writeln!(
                Console,
                "the tree does not list the boot hart {boot_hart_id}: one hart"
            );
            alloc::vec![boot_hart_id as u32]
        });
    let mut next = 1;
    for &id in ids.iter().skip(1) {
        let id = id as usize;
        let r = sbi(EID_HSM, FID_HART_GET_STATUS, id, 0, 0);
        if r.error != 0 {
            continue; // no such hart
        }
        if next >= MAX_HARTS {
            let _ = writeln!(
                Console,
                "more than {MAX_HARTS} harts: the rest are left stopped"
            );
            break;
        }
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
        let start = sbi(EID_HSM, FID_HART_START, id, entry_phys, next);
        if start.error == 0 {
            next += 1;
        } else {
            let _ = writeln!(Console, "hart {id}: hart_start failed ({})", start.error);
        }
    }
    STARTED.store(next, Ordering::SeqCst);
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

/// Are the canaries at the bottom of every started hart's boot stack intact?
pub fn stack_canaries_intact() -> bool {
    let stacks = core::ptr::addr_of!(BOOT_STACKS) as usize;
    // SAFETY: reads the first word of each started hart's stack, a private static.
    (0..started()).all(|i| unsafe { *((stacks + i * STACK_BYTES) as *const u64) } == CANARY)
}

/// Hart `index`'s boot stack, `[low, high)`, where it starts and its idle thread runs (T266: the panic trace's bounds). The boot hart's
/// is the linker's; a secondary's is its slot of `BOOT_STACKS` (whose first word is the canary).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: index < MAX_HARTS, so the slot is inside BOOT_STACKS
pub fn boot_stack(index: usize) -> Option<(u64, u64)> {
    if index == 0 {
        return Some(kmem::boot_stack());
    }
    if index >= MAX_HARTS {
        return None;
    }
    let stacks = core::ptr::addr_of!(BOOT_STACKS) as u64;
    let low = stacks + (index * STACK_BYTES) as u64;
    Some((low, low + STACK_BYTES as u64))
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

/// The online harts as a mask (a bit per hart index, as `kcore::ranon`'s masks are).
pub fn online_mask() -> u64 {
    (0..started().min(64)).fold(0u64, |m, i| {
        if percpu::hart(i).online.load(Ordering::Acquire) {
            m | (1u64 << i)
        } else {
            m
        }
    })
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
                    crate::bkl::unlock();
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
    crate::arch::tlb_shootdown(online_mask() & !(1u64 << me), None, None);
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
) -> u64 {
    if batch.is_empty() {
        return 0; // (nothing changed since the last flush: no hart can cache what was not taken away)
    }
    let ran_on = cell.ran_on();
    // (the harts first, then the ASIDs, each after a full fence that follows the change: a hart or an ASID noted later walks the changed table)
    let targets = ran_on.targets_after_change();
    let asids = cell.asids().snapshot_after_change();
    let reached = flush_steps(targets, &asids, batch, remote, Some(ran_on));
    ran_on.record_fence(reached);
    reached
}

/// `flush_space` for a space that is no longer in a cell (a teardown: `targets` and `asids` were read when its threads were gone). The steps are not
/// counted anywhere.
pub fn flush_gone_space(
    targets: u64,
    asids: &kcore::asid::AsidSnapshot,
    batch: &kcore::unmapbatch::UnmapBatch,
) -> u64 {
    flush_steps(targets, asids, batch, true, None)
}

/// The steps of `batch` for `asids`: on the other online harts of `targets` (when `remote`) through the firmware, and on this hart.
fn flush_steps(
    targets: u64,
    asids: &kcore::asid::AsidSnapshot,
    batch: &kcore::unmapbatch::UnmapBatch,
    remote: bool,
    stats: Option<&kcore::ranon::RanOn>,
) -> u64 {
    use kcore::unmapbatch::Step;
    let remote = remote && !cfg!(feature = "fault-skip-shootdown"); // (the negative control leaves the other harts out)
    let me = percpu::this().index.load(Ordering::Relaxed);
    // one read of the online set for the whole plan: a hart that comes online part-way starts with a full flush (T260) and is not in a later step's group
    let set = kcore::ranon::targets(targets, online_mask(), me);
    let mut reached = 0u64;
    batch.plan(asids, |step| {
        if let Some(s) = stats {
            s.record_step(&step);
        }
        if remote && set != 0 {
            reached |= match step {
                Step::WholeTlb => crate::arch::tlb_shootdown(set, None, None),
                Step::Asid(a) => crate::arch::tlb_shootdown(set, Some(a), None),
                Step::Range { asid, range } => {
                    crate::arch::tlb_shootdown(set, Some(asid), Some((range.start, range.bytes())))
                }
            };
        }
        match step {
            Step::WholeTlb => crate::arch::tlb_flush_all(),
            Step::Asid(a) => crate::arch::tlb_flush_asid(a),
            Step::Range { asid, range } => {
                kmem::flush_pages(range.start, range.end().saturating_sub(1), asid)
            }
        }
    });
    reached
}

/// Have every hart in `ran` (the set that ran a space, a bit per index) that is online flushed everything for a generation newer than `gen` since it last
/// installed a tag of it (`asid_seen`)? If so, none caches a translation under an ASID of generation `gen` or older (`kcore::asid::AsidSet::prune`).
pub fn flushed_beyond(ran: u64, gen: u64) -> bool {
    let live = ran & online_mask();
    (0..started().min(64))
        .all(|i| live & (1u64 << i) == 0 || percpu::hart(i).asid_seen.load(Ordering::Relaxed) > gen)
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
    crate::arch::icache_shootdown(online_mask() & !(1u64 << me));
}

/// `process_sync_icache` (T208): `fence.i` here and SBI `remote_fence_i` on every other online hart that has run the space of `cell` (its `ran_on`, SCHED-SMP-SPEC 3.10,
/// TLB2), after the caller's stores of the code (`targets_after_change` begins with a full fence: a hart noted later fetches what was stored). One firmware call
/// whatever the range. A hart that comes online runs `fence.i` before it runs anything (`HART_STARTING`), so one that is not in the set loses nothing. Counted with
/// `icache_sync`'s (`debug_stat` 111).
pub fn icache_sync_space(cell: &klock::aslock::AsCell) {
    ICACHE_SYNCS.fetch_add(1, Ordering::Relaxed);
    let targets = cell.ran_on().targets_after_change();
    crate::arch::icache_flush_local();
    let me = percpu::this().index.load(Ordering::Relaxed);
    let set = kcore::ranon::targets(targets, online_mask(), me);
    if set != 0 {
        crate::arch::icache_shootdown(set);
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
        started().min(percpu::MAX_HARTS),
        mark,
        |i| {
            let h = percpu::hart(i);
            if kick && i != me && h.in_sched.load(Ordering::Acquire) {
                h.cur_pid.load(Ordering::SeqCst)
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
