//! Interrupt masking (`sstatus.SIE`), the timer interrupt enable bit, and `off`, the kernel's
//! critical section with no lock.

use core::arch::asm;

const SIE_BIT: usize = 1 << 1;
const STIE_BIT: usize = 1 << 5;

/// Disable interrupts, returning whether they were enabled. (Where they were, a span of the latency trace begins: it ends where `enable` turns them on
/// again, so every section of the kernel is measured, a lock's and a kernel thread's chunk too: SCHED-SMP-SPEC 3.12.)
pub fn save_and_disable() -> bool {
    let old: usize;
    // SAFETY: atomically clears sstatus.SIE and returns the old sstatus; changes
    // only the interrupt-enable bit.
    unsafe { asm!("csrrci {}, sstatus, 2", out(reg) old) };
    let was = old & SIE_BIT != 0;
    let _ = crate::latency::off_begin(was);
    was
}

/// Re-enable interrupts if `was_enabled`.
#[track_caller]
pub fn restore(was_enabled: bool) {
    if was_enabled {
        enable();
    }
}

#[track_caller]
pub fn enable() {
    // (the count first, a load: `sstatus` is read only when something is owed, a CSR read being dear under emulation)
    #[cfg(debug_assertions)]
    if crate::percpu::owed_wakes_here() != 0 && !enabled() {
        crate::percpu::check_no_owed_wakes("interrupts turned on");
    }
    crate::latency::interrupts_on();
    // SAFETY: sets sstatus.SIE; callers only do so where a timer interrupt may be taken.
    unsafe { asm!("csrsi sstatus, 2") };
}

pub fn enabled() -> bool {
    let v: usize;
    // SAFETY: reads a CSR.
    unsafe { asm!("csrr {}, sstatus", out(reg) v) };
    v & SIE_BIT != 0
}

/// Allow the supervisor timer interrupt (it is delivered once SIE is also set).
pub fn enable_timer_interrupt() {
    // SAFETY: sets sie.STIE only.
    unsafe { asm!("csrs sie, {}", in(reg) STIE_BIT) };
}

/// Run `f` with interrupts disabled and **no lock**, restoring the previous state after (L20): for the scheduler's and the thread table's own calls, which take the
/// locks they need (`RQ`, `TT`, `PI`) and touch none of the object domain. The end of the outermost one (interrupts were on) is a defined point for a switch a
/// wake asked for (SCHED-SMP-SPEC X7), as the end of any critical section is.
#[track_caller]
pub fn off<R>(f: impl FnOnce() -> R) -> R {
    let site = core::panic::Location::caller();
    let was = save_and_disable();
    let started = u64::from(was); // (the span `save_and_disable` began; it ends here, at this call's site)
    let r = f();
    if was {
        crate::thread::preempt_point();
    }
    crate::latency::off_end(started, site);
    restore(was);
    r
}

/// Is a timer interrupt pending on this hart (`sip.STIP`)? For a test that needs one before it lets interrupts in.
pub fn timer_pending() -> bool {
    let sip: usize;
    // SAFETY: reads a CSR; no side effect.
    unsafe { core::arch::asm!("csrr {}, sip", out(reg) sip, options(nomem, nostack)) };
    sip & (1 << 5) != 0
}

/// T206: a window in a syscall's long loop. Interrupts are taken here (one nested trap at most: the handler only records `need_resched` and returns with
/// interrupts off, `trap.rs` `window_trap`), then the switch a wake or a tick asked for happens at this depth, as at any preempt point. Called with
/// **no lock held** (none of the hart's held set) between the slices of a sweep, a drain or a teardown.
/// Windows made since boot (T206: `debug_stat(215)`).
pub static WINDOWS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[track_caller]
pub fn window() {
    if let_interrupts_in() {
        // (the switch the trap asked for, with no lock: OSP7)
        crate::thread::preempt_point();
        #[cfg(debug_assertions)]
        crate::thread::assert_no_switch_owed("the return from irq::window");
    }
}

/// Run `f` with the thread **kept on its hart**: `f` may take pending interrupts ([`Kept::let_in`]) and no switch is made under it. Leaving makes the switch
/// an interrupt asked for, so nothing that blocks, ends or returns afterwards runs with the hart's designation naming another thread (INVARIANTS X7: a tick
/// taken in a window moves the designation at once; exit, block, sleep and yield act on the designated thread). For work on what no other hart can do
/// (`user::drain_epoch_bag`: this hart's epoch bag). `f` runs with interrupts off. No lock held.
#[track_caller]
pub fn kept<R>(f: impl FnOnce(&mut Kept) -> R) -> R {
    let was = save_and_disable();
    let mut k = Kept { took: false };
    let r = f(&mut k);
    if k.took {
        crate::thread::preempt_point();
    }
    #[cfg(debug_assertions)]
    crate::thread::assert_no_switch_owed("the return from irq::kept");
    restore(was);
    r
}

/// What [`kept`] hands its closure: only it can take interrupts without switching, and [`kept`] switches afterwards.
pub struct Kept {
    took: bool,
}

impl Kept {
    /// Take the pending interrupts; a switch they asked for is made when [`kept`] is left.
    #[track_caller]
    pub fn let_in(&mut self) {
        self.took |= let_interrupts_in();
    }
}

/// Pending interrupts are taken and the thread stays on its hart, a switch they asked for left standing: **the caller makes it** before anything else, so
/// private to [`window`] and [`kept`], which do. False, and nothing done, when the caller's interrupts are on.
#[track_caller]
fn let_interrupts_in() -> bool {
    use core::sync::atomic::Ordering;
    // (the checks read this hart's records, which a hart's own thread may read with interrupts off alone: a kernel thread (the collector, a
    // process's exit teardown) calls with them on, and a tick between `this()` and the read can resume it on another hart, whose record belongs to
    // whatever that hart holds, red smoke 47539347817. So they are off from before the hart is read until the checks are done)
    // (negative control `fault-window-irq-on`: the order before #836, the checks made with the caller's interrupts as they are; `HeldCell::with`
    // must stop that kernel at its first window taken by a kernel thread, `make os-ktest-window-neg`, SFU6)
    let was = if cfg!(feature = "fault-window-irq-on") {
        enabled()
    } else {
        save_and_disable()
    };
    {
        let me = crate::percpu::this();
        crate::lockcheck::switch_point("irq::window");
        crate::percpu::check_switch_allowed("irq::window");
        // (HR2: interrupts are off here but under the negative control, whose kernel stops at `HeldCell` below)
        #[cfg(debug_assertions)]
        if !enabled() {
            crate::thread::assert_holds_one("irq::window");
        }
        debug_assert!(
            me.held.with(|h| h.is_empty()),
            "irq::window with a lock held"
        );
    }
    if was {
        if !cfg!(feature = "fault-window-irq-on") {
            restore(was);
        }
        return false; // (not a trap context: the caller's own interrupts are on and a tick is taken anyway)
    }
    let me = crate::percpu::this();
    WINDOWS.fetch_add(1, Ordering::Relaxed);
    // (AC6: the windows of this thread's call, `debug_stat` 300 reads the last call's; a thread's own counter, carried across a switch)
    me.call_windows.fetch_add(1, Ordering::Relaxed);
    me.syscall_window.store(true, Ordering::SeqCst);
    enable();
    save_and_disable();
    me.syscall_window.store(false, Ordering::SeqCst);
    crate::latency::switch_in();
    true
}

/// The latency trace's mark (`latency-marks`, `scripts/irqoff.py`): the hint `sltiu x0, a0, M`, with `a` and `b` in `a0` and `a1` for the plugin that
/// counts between the marks.
#[cfg(feature = "latency-marks")]
#[inline(always)]
pub fn latency_mark<const M: u32>(a: u64, b: u64) {
    // SAFETY: an instruction that writes `x0` and reads two registers: it has no effect on memory, the stack or the flags.
    unsafe {
        asm!("sltiu zero, a0, {m}", m = const M, in("a0") a, in("a1") b, options(nostack, nomem));
    }
}
