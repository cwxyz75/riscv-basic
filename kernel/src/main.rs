//! The OS-track kernel. S0 made the harness; S1 (this) turns on Sv39 with the
//! kernel in the upper half, adds the frame allocator, the kernel heap and the
//! page-fault path with lazily committed memory objects, and proves them with
//! self-tests that report as structured lines (`kcore::testlog`) and end QEMU
//! through the test finisher with a pass/fail exit status.

#![no_std]
#![cfg_attr(feature = "interactive", allow(dead_code))]
// AR1 (OD143): the AArch64 build is a compile check of the architecture boundary against a stub that calls almost nothing, so most of the
// kernel is unused there; dead code is reported for the RISC-V build only (OD405: warnings are errors in CI).
#![cfg_attr(target_arch = "aarch64", allow(dead_code))]
#![no_main]
#![deny(clippy::undocumented_unsafe_blocks)] // KT3: every unsafe block says why it holds
#![deny(clippy::large_stack_frames)] // KT13: no frame over 1 KiB (kernel/clippy.toml) on a 16 KiB kernel stack

extern crate alloc;

// The architecture's modules keep their short names at the crate root (`crate::trap::...`).
use arch::{aia, finisher, fp, iommu, irq, timer, trap};

mod arch;
mod census;
mod chaos;
mod console;
mod copy;
mod deferred;
mod dtb;
mod entropy;
mod heap;
#[cfg(all(feature = "interactive", not(feature = "release-suite")))]
mod interactive;
mod kmem;
mod kstack;
mod latency;
mod ledger;
mod lockcheck;
mod pause;
mod percpu;
mod quiesce;
mod report;
#[cfg(not(feature = "release"))]
mod sched_tests;
#[cfg(not(feature = "release"))]
mod selftest;
mod smp;
#[cfg(not(feature = "release"))]
mod smp_tests;
mod stalldiag;
mod thread;
mod user;
#[cfg(any(not(feature = "release"), feature = "release-suite"))]
mod user_tests;
mod vmofam;

use core::fmt::Write;
use core::panic::PanicInfo;
use kcore::latch::Latch;
use kcore::testlog;

/// The release build: no boot self-tests, no `##` lines for passing checks, no banners. It boots
/// straight to the shell (T48). A failing kernel-side check, a panic and the final verdict on a
/// failure still print, so a broken release build is not silent.
/// The boot thread's priority (the test modules build theirs from it).
const MAIN_PRIO: u8 = 40;

const RELEASE: bool = cfg!(all(feature = "release", not(feature = "release-suite")));

/// A zero-initialised static: it lives in .bss, so this checks `_start` cleared it.
static BSS_PROBE: [u64; 64] = [0; 64];

struct Tally {
    pass: u32,
    fail: u32,
}

impl Tally {
    /// Count results the user suite has already printed as `##TEST` lines.
    fn add(&mut self, pass: u32, fail: u32) {
        self.pass += pass;
        self.fail += fail;
    }

    fn record(&mut self, name: &str, result: Result<(), &str>) {
        if !(RELEASE && result.is_ok()) {
            let _ = testlog::test(&mut console::Console, name, result);
        }
        if result.is_ok() {
            self.pass += 1;
        } else {
            self.fail += 1;
        }
    }
}

#[no_mangle]
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub extern "C" fn kmain(hart_id: usize, dtb: usize) -> ! {
    // First of all: this hart's record in `tp` (the trap entry and the console's lock need it, so a panic in what follows can still print).
    percpu::bind(0, hart_id);
    // Then, before anything prints: where the tree is (the early table maps all physical space below 64 GiB, and the pointer is
    // bounds-checked), the console it names, the boot word that forces the firmware's console (the fallback path, exercised on a machine
    // that has a UART: `make os-boot-test-sbi-console`) and the test device. All allocation-free: there is no heap yet.
    dtb::locate(dtb);
    console::init_from_tree();
    if dtb::dtb_blob().is_some_and(|b| kcore::fdt::bootarg_present(b, "console=sbi")) {
        console::use_sbi();
    }
    finisher::init(dtb::dtb_blob().and_then(kcore::fdt::test_finisher_base));
    percpu::this()
        .online
        .store(true, core::sync::atomic::Ordering::Release);
    percpu::this()
        .hart_state
        .store(percpu::HART_ONLINE, core::sync::atomic::Ordering::Release);
    let mut out = console::Console;
    if !RELEASE {
        let _ = testlog::boot(&mut out, "kernel", "s3");
        let _ = writeln!(
            out,
            "hello from the OS track, hart {hart_id}, paging via the early table"
        );
    }

    let mut tally = Tally { pass: 0, fail: 0 };
    tally.record(
        "bss_is_zeroed",
        if BSS_PROBE.iter().all(|&w| w == 0) {
            Ok(())
        } else {
            Err("a .bss word was not zero")
        },
    );
    tally.record("latch_works_on_the_target", {
        let latch = Latch::new();
        latch.set();
        if latch.take() && !latch.take() {
            Ok(())
        } else {
            Err("latch semantics broke on riscv64")
        }
    });

    dtb::init_chosen(); // (the command line and the seeds' places, found once: the tree is parsed by boot code only, KT13)
    trap::init();
    dtb::init_timebase(); // (the clock's rate: before anything reads the time)
    entropy::init(hart_id); // (HD1: the pool is seeded before any address is chosen)
    kmem::init();
    if !RELEASE {
        let _ = writeln!(
            out,
            "kaslr: image slid {:#x} bytes, direct map at {:#x}",
            arch::slide(),
            kmem::direct_base()
        );
    }
    heap::init_frames(); // (the early-boot arena is done: from here the heap's frames come from the leaf, paid for, T271)
                         // OD279: the hart count comes from the device tree (a tree with more than 4096 is refused here), and every per-hart table is made for it
    let hart_ids = smp::size_for(hart_id);
    census::init(); // (LA1: with `census=on`, a table of lock takes for every hart, before the first other hart starts)
    if !RELEASE {
        let (used, cap, frees, refused) = heap::arena_stats();
        let _ = writeln!(
            out,
            "heap: the early-boot arena used {used} of {cap} bytes ({frees} frees counted, {refused} requests refused)"
        );
    }
    dtb::require_extensions(); // PL1: every hart has the profile's extensions, or the kernel stops here
    if let Some(line) = dtb::ff_report() {
        let _ = writeln!(out, "{line}"); // (T189: what `ff=` asked for, so the harness can insist on it)
    }
    fp::init_boot_hart(); // PL2: the vector register length (every other hart must agree)
    fp::enable_cache_block_ops_or_stop(); // PL3: cbo.zero and friends for user mode
    kstack::init(); // the stack window's top-level page-table entries must exist before the kernel half is snapshotted
    aia::init();
    // PL6: the AIA is required (the inter-hart interrupt is an IMSIC message, and there is no polling mode)
    assert!(
        aia::present(),
        "no usable AIA (APLIC in MSI mode with an IMSIC): this kernel needs `-machine virt,aia=aplic-imsic`"
    );
    // IOMMU5 (IOMMU-SPEC 2.4): the IOMMU is required, and from here every device is denied; only then the device windows exist
    iommu::init();
    kmem::build_windows();
    if !RELEASE {
        let _ = writeln!(out, "interrupt controller: AIA");
        let _ = writeln!(
            out,
            "kernel page table active; {} frames free",
            kmem::frame_ops().mm().db.free_count()
        );
    }
    // S5a: start the other harts (they only idle and count interrupts until S5c).
    chaos::init(); // (KT7: no effect unless built with the `chaos` feature and booted with `chaos=<seed>`)
    let harts = smp::start_secondaries(&hart_ids);
    if harts > 1 && !RELEASE {
        let _ = writeln!(out, "harts online: {}", smp::online());
    }

    #[cfg(not(feature = "release"))]
    for (name, test) in selftest::TESTS.iter() {
        match test() {
            Ok(()) => tally.record(name, Ok(())),
            Err(detail) => tally.record(name, Err(&detail)),
        }
    }
    // S2: threads, the timer and the scheduler. The boot thread becomes a real-time
    // thread and interrupts come on.
    thread::init(MAIN_PRIO);
    user::install_hooks(); // (the address-space locks run on this machine's interrupt state and order checker)
    user::init_state(); // (built here, on the boot stack, not by the first thread to touch it: KT13)
    if let Err(e) = user::retain_dtb() {
        // (T342: `resource_dtb` then answers NOT_SUPPORTED; the machine has no memory to run on, so the boot says so and goes on to fail visibly)
        let _ = writeln!(out, "could not keep the device tree: {e:?}");
    }
    // The other harts join the scheduler (each adopts its boot context as its idle thread).
    {
        let deadline = timer::now()
            + timer::cycles_from_ns(2_000_000_000 + 100_000_000 * smp::started() as u64);
        while thread::joined() < smp::started() && timer::now() < deadline {
            core::hint::spin_loop();
        }
    }
    timer::start();
    irq::enable_timer_interrupt();
    irq::enable();
    let class = thread::class_name();
    if !RELEASE {
        let _ = writeln!(out, "scheduler class: {class}");
    }
    tally.record(
        &alloc::format!("scheduler_class_is_{}", class.replace('-', "_")),
        Ok(()),
    );
    // (T284: the injector's self-test, only when the harness stops the emulator on purpose and says so on the kernel line)
    #[cfg(not(feature = "release"))]
    if dtb::boot_arg_value("hoststall=").is_some() {
        match sched_tests::a_host_stall_is_seen_by_the_guest() {
            Ok(()) => tally.record("a_host_stall_is_seen_by_the_guest", Ok(())),
            Err(detail) => tally.record("a_host_stall_is_seen_by_the_guest", Err(&detail)),
        }
    }
    // (T261 A5: the end-of-range counter boot, `shard=e`, runs none of the kernel's own scheduler and SMP tests: they make kernel threads
    // without the user threads' margin, which the boot's thread ids do not have room for; it runs its own test after the suite)
    #[cfg(not(feature = "release"))]
    let end_of_range = dtb::boot_arg_present("shard=e");
    #[cfg(not(feature = "release"))]
    for (name, test) in sched_tests::TESTS
        .iter()
        .chain(sched_tests::PRIORITY_TESTS)
        .filter(|_| !end_of_range)
    {
        match test() {
            Ok(()) => tally.record(name, Ok(())),
            Err(detail) => tally.record(name, Err(&detail)),
        }
    }
    // S3b: user mode. The user suite reports its own `##TEST` lines (counted by the
    // kernel); the kernel-side checks are reported here.
    kmem::snapshot_kernel_half();
    #[cfg(feature = "stack-overflow-demo")]
    {
        fn recurse(depth: usize) -> usize {
            let pad = [depth as u8; 512];
            core::hint::black_box(&pad);
            recurse(depth + 1) + usize::from(pad[0])
        }
        // (SFU2: not a boot thread: a demo feature)
        let t = thread::spawn(
            "overflow",
            10,
            |n| {
                recurse(n);
            },
            0,
        );
        thread::join(t);
    }
    #[cfg(feature = "fatal-trap-demo")]
    arch::illegal_instruction();
    #[cfg(not(feature = "release"))]
    for (name, test) in smp_tests::TESTS.iter().filter(|_| !end_of_range) {
        match test() {
            Ok(()) => tally.record(name, Ok(())),
            Err(detail) => tally.record(name, Err(&detail)),
        }
    }
    // (KSC6, OD297: the collector, the kernel thread that runs the reachability passes; made before the first user thread, so it is in the threads' baseline)
    user::collector::start();
    // (ODV1: the three deferred-work workers, kernel threads that live as long as the kernel: part of the same baseline)
    deferred::start();
    thread::check_boot_kthreads(false); // (SFU2: the kernel threads alive are the boot hart's idle thread and the collector: the window's count, `kwindow::BOOT_THREADS_BEFORE_FIRST_USER`)
    ledger::init();
    let before = user::reported();
    #[cfg(all(feature = "interactive", not(feature = "release-suite")))]
    let report = interactive::run();
    #[cfg(not(all(feature = "interactive", not(feature = "release-suite"))))]
    let report = user_tests::run_all();
    let _ = before;
    tally.add(report.user_reported.0, report.user_reported.1);
    for (name, outcome) in &report.tests {
        match outcome {
            Ok(()) => tally.record(name, Ok(())),
            Err(detail) => tally.record(name, Err(detail)),
        }
    }
    #[cfg(not(feature = "release"))]
    if end_of_range {
        match sched_tests::counters_stop_at_the_end() {
            Ok(()) => tally.record("counters_stop_at_the_end", Ok(())),
            Err(detail) => tally.record("counters_stop_at_the_end", Err(&detail)),
        }
    }
    #[cfg(feature = "latency-trace")]
    {
        latency::report(); // (before the check below resets the maximum)
        match latency::the_latency_trace_can_see_a_long_section() {
            Ok(()) => tally.record("the_latency_trace_can_see_a_long_section", Ok(())),
            Err(d) => tally.record("the_latency_trace_can_see_a_long_section", Err(&d)),
        }
        // (one hart cannot wait for itself: no verdict is recorded there, rather than a pass that checked nothing)
        #[cfg(all(not(feature = "release"), debug_assertions))]
        if smp::started() >= 2 {
            match smp_tests::the_longest_lock_wait_is_recorded_per_class() {
                Ok(()) => tally.record("the_longest_lock_wait_is_recorded_per_class", Ok(())),
                Err(d) => tally.record("the_longest_lock_wait_is_recorded_per_class", Err(&d)),
            }
        }
    }
    #[cfg(feature = "fail-demo")]
    tally.record(
        "deliberate_failure",
        Err("fail-demo build: failing on purpose"),
    );

    if RELEASE && tally.fail == 0 {
        let _ = writeln!(out, "system halted");
    } else {
        let _ = testlog::done(&mut out, tally.pass, tally.fail);
    }
    finisher::exit(tally.fail == 0)
}

/// The words on the panicking code's stack that point into the kernel's code, innermost first: the return addresses of the calls that led here, among a few
/// stale ones (T233: a panic whose location is the standard library's says nothing of its caller; resolve these with `scripts/resolve_trace.py`). The stack is
/// found from `sp` (T266, `kcore::stackwalk`): a thread's kernel stack (a user thread's or a kernel thread's) by the slot arithmetic of the stack window, else
/// this hart's boot stack (its idle loop) or its emergency stack. Reads nothing outside `[sp, top)` of that one stack; on any other `sp` the list is empty.
/// The addresses are **link** addresses (the image's KASLR slide taken off, as the fatal-trap report and the `leak:` lines print them, HD3), so the tools
/// resolve them against the ELF directly; the shipped release build prints none (it prints no address at all).
struct Trace;

impl core::fmt::Display for Trace {
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: addresses below 2^64 - 8; the loop stays inside [sp, top) and counts to at most 32
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if cfg!(all(feature = "release", not(feature = "release-suite"))) {
            return Ok(());
        }
        let here = percpu::this();
        let index = here.index.load(core::sync::atomic::Ordering::Relaxed);
        let emergency_top = here
            .emergency_top
            .load(core::sync::atomic::Ordering::Relaxed);
        let emergency = (
            emergency_top.saturating_sub(percpu::EMERGENCY_BYTES as u64),
            emergency_top,
        );
        let boot = smp::boot_stack(index).unwrap_or((0, 0));
        let Some((sp, top)) = kcore::stackwalk::live_stack(
            arch::stack_pointer() as u64,
            kstack::window(),
            &[boot, emergency],
        ) else {
            return Ok(());
        };
        let text = kmem::sections().text;
        write!(f, " [stack")?;
        let (mut at, mut shown) = (sp, 0);
        while at + 8 <= top && shown < 32 {
            // SAFETY: `at` is 8-aligned and in `[sp, top)`, the live part of the stack this code runs on (`kcore::stackwalk::live_stack`: the mapped upper half of
            // a kernel-stack slot, or this hart's boot or emergency stack, statics of the image), so it is mapped and 8-byte readable.
            let w = unsafe { core::ptr::read_volatile(at as *const u64) };
            if w >= text.0 && w < text.1 {
                write!(f, " {:#x}", w.wrapping_sub(arch::slide()))?;
                shown += 1;
            }
            at += 8;
        }
        write!(f, "]")
    }
}

/// The thread that panicked, when it is a user thread: ` [thread 7 "rx" of process 5 "netd"]`, the names the programs gave (OF6; display only, NM1). Best effort:
/// a name is left out when the lock that guards it is taken (this hart may hold it), and nothing here waits.
struct Who;

impl core::fmt::Display for Who {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let tid = percpu::this()
            .running
            .load(core::sync::atomic::Ordering::Relaxed);
        let Some((name, pid)) = thread::try_user_label() else {
            return Ok(());
        };
        write!(f, " [thread {tid} {name:?} of process {pid}")?;
        if let Some(pname) = user::try_process_name(pid) {
            write!(f, " {pname:?}")?;
        }
        write!(f, "]")
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    console::break_lock();
    let _ = testlog::panic(
        &mut console::PanicConsole::new(),
        &format_args!("{info}{Trace}{Who}"),
    );
    finisher::exit(false)
}
