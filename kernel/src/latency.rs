//! The latency trace (slice B, SCHED-SMP-SPEC 3.12 and 6.1, task 2): with the `latency-trace` feature the kernel
//! records, per hart, the **longest interrupts-off span and where it ended**, and, per syscall number, the calls and their time. Without the feature
//! every function here is empty and inlined away, so the hot paths cost nothing.
//!
//! Per syscall the trace also keeps the **total time** from the call's entry to its return (`SYS_TOTAL`, KSC1, T252's M1), measured inside `syscall()`
//! (the trap's entry section and its exit tail are outside it). A call that blocks counts the time it slept. The accounting itself is
//! `kcore::latrace`, tested on the host.
//!
//! Interrupts-off spans are measured wherever interrupts go from on to off: at a trap's entry and at `irq::save_and_disable` (a lock's, `irq::off`'s, a
//! kernel thread's chunk), until they are turned on again, a switch, or the idle hart's halt. A window in a long call (`irq::window`) ends one and begins
//! the next, so a span is the longest stretch with no preemption point. The site is the `Location` where the span ended (`irq::off`: where it was
//! entered; a lock's section names the lock hook's release in `lockcheck.rs`, as a guard's drop has no caller to name).
//! The longest wait for a lock of each class, per hart, is kept too (B2, `klock::stats::Longest`; every contended take reports it through
//! `lockcheck`'s take count, the console's included): `debug_stat` 385, and `##BENCH lock_wait_max_<Class>` lines in the report.
//!
//! The numbers are `time` counter cycles (the counter's rate is the device tree's, `timer::timebase`).

#![allow(dead_code)]

use core::panic::Location;
use klock::Class;

#[cfg(feature = "latency-trace")]
mod on {
    use super::*;
    use crate::percpu::Table;
    use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering::Relaxed};
    use klock::stats::Longest;

    pub const SYSCALLS: usize = 128;

    /// A hint the plugin of `scripts/irqoff.py` reads (`sltiu x0, a0, M`: it writes nothing), with `a` and `b` in `a0` and `a1`.
    #[inline(always)]
    fn mark<const M: u32>(_a: u64, _b: u64) {
        #[cfg(feature = "latency-marks")]
        crate::irq::latency_mark::<M>(_a, _b);
    }
    const MARK_BEGIN: u32 = 0x7b1;
    const MARK_END: u32 = 0x7b2;
    const MARK_LOCK: u32 = 0x7b3;
    const MARK_CALL: u32 = 0x7b4;

    static OFF_MAX: Table<AtomicU64> = Table::new(AtomicU64::new(0), || AtomicU64::new(0));
    /// When the hart's current interrupts-off span began (0: none). A span ends when the code that began it
    /// returns *or when the hart switches threads* (a thread that blocks inside a critical section sleeps
    /// with the span still open in its own frame; the hart's span is what counts).
    static OFF_START: Table<AtomicU64> = Table::new(AtomicU64::new(0), || AtomicU64::new(0));
    static OFF_SITE: Table<AtomicPtr<Location<'static>>> =
        Table::new(AtomicPtr::new(core::ptr::null_mut()), || {
            AtomicPtr::new(core::ptr::null_mut())
        });

    /// The longest lock wait per class of each hart (LOCKWAIT, B2): written by its hart, with interrupts off (a take's).
    static LOCK_WAIT: Table<Longest> = Table::new(Longest::new(), Longest::new);

    /// Size the per-hart tables (OD279).
    pub fn size_for(harts: usize) {
        OFF_MAX.init(harts);
        OFF_START.init(harts);
        OFF_SITE.init(harts);
        LOCK_WAIT.init(harts);
    }
    /// The hart waited `waited` cycles for a lock of `class` (a contended take; interrupts are off).
    #[inline(always)]
    pub fn lock_waited(class: Class, waited: u64) {
        mark::<MARK_LOCK>(class as u64, waited);
        LOCK_WAIT.get(hart()).record(class, waited);
    }

    /// The longest wait of any hart for a lock of `class` since the last reset, in cycles.
    pub fn lock_wait_max(class: Class) -> u64 {
        (0..crate::percpu::count())
            .map(|h| LOCK_WAIT.get(h).get(class))
            .max()
            .unwrap_or(0)
    }

    /// Hart `h`'s own figure for `class`.
    pub fn lock_wait_on(h: usize, class: Class) -> u64 {
        LOCK_WAIT.get(h).get(class)
    }

    pub fn reset_lock_waits() {
        for h in 0..crate::percpu::count() {
            LOCK_WAIT.get(h).reset();
        }
    }

    /// The per-syscall tables: calls that returned and the time they took from entry to return (KSC1); `kcore::latrace`.
    static TRACE: kcore::latrace::SyscallTrace<SYSCALLS> = kcore::latrace::SyscallTrace::new();

    fn hart() -> usize {
        crate::percpu::this().index.load(Relaxed)
    }

    /// Interrupts were just turned off by this code: if they were on, a span begins (the token says so).
    #[inline(always)]
    pub fn off_begin(was_enabled: bool) -> u64 {
        if was_enabled {
            OFF_START.get(hart()).store(crate::timer::now(), Relaxed);
            mark::<MARK_BEGIN>(0, 0);
            1
        } else {
            0
        }
    }

    fn record(h: usize, start: u64, site: &'static Location<'static>) {
        if start == 0 {
            return;
        }
        mark::<MARK_END>(site as *const _ as u64, 0);
        let span = crate::timer::now().saturating_sub(start);
        if span > OFF_MAX.get(h).load(Relaxed) {
            OFF_MAX.get(h).store(span, Relaxed);
            OFF_SITE.get(h).store(site as *const _ as *mut _, Relaxed);
        }
    }

    #[inline(always)]
    pub fn off_end(token: u64, site: &'static Location<'static>) {
        if token == 0 {
            return;
        }
        let h = hart();
        record(h, OFF_START.get(h).swap(0, Relaxed), site);
    }

    /// The hart is about to switch threads: the span so far ends here (the next thread starts its own), at
    /// the caller's site.
    #[track_caller]
    pub fn switch_out() {
        let h = hart();
        record(h, OFF_START.get(h).swap(0, Relaxed), Location::caller());
    }

    /// Interrupts are about to be turned on by something other than the end of a critical section (the idle loop,
    /// the return to user mode): the open span ends here.
    #[track_caller]
    pub fn interrupts_on() {
        let h = hart();
        record(h, OFF_START.get(h).swap(0, Relaxed), Location::caller());
    }

    /// A thread has just been resumed (or started) on this hart with interrupts still off: a span begins.
    pub fn switch_in() {
        OFF_START.get(hart()).store(crate::timer::now(), Relaxed);
        mark::<MARK_BEGIN>(0, 0);
    }

    /// A syscall begins: the time to hand back to `syscall_end` (kept by the call itself, on its own stack, so a thread moved to another hart meanwhile
    /// still reports its own time).
    #[inline(always)]
    pub fn syscall_begin(n: usize) -> u64 {
        mark::<MARK_CALL>(n as u64, 0);
        crate::timer::now()
    }

    /// The syscall `n` that began at `began` returns: its total time is recorded.
    #[inline(always)]
    pub fn syscall_end(n: usize, began: u64) {
        TRACE.end(n, began, crate::timer::now());
    }

    /// The longest interrupts-off span of any hart since the last `reset`: cycles and where it began.
    pub fn irq_off_max() -> (u64, Option<&'static Location<'static>>) {
        let mut best = (0, None);
        for h in 0..crate::percpu::count() {
            let v = OFF_MAX.get(h).load(Relaxed);
            if v > best.0 {
                let p = OFF_SITE.get(h).load(Relaxed);
                // SAFETY: the pointer was made from a `&'static Location` in `off_end` (or is null).
                best = (v, unsafe { p.as_ref() });
            }
        }
        best
    }

    /// The longest interrupts-off span of hart `h` since the last `reset`.
    pub fn irq_off_max_on(h: usize) -> (u64, Option<&'static Location<'static>>) {
        let p = OFF_SITE.get(h).load(Relaxed);
        // SAFETY: as in `irq_off_max`.
        (OFF_MAX.get(h).load(Relaxed), unsafe { p.as_ref() })
    }

    pub fn this_hart() -> usize {
        hart()
    }

    /// The window of a test: say the longest interrupts-off span since the last one (with where the span ended), return it, and start again. A trap
    /// runs with interrupts off from entry to return unless a switch or a window splits it, so this is what the chunking of a long call bounds
    /// (SCHED-SMP-SPEC 3.12 B1, X4).
    pub fn take_window() -> u64 {
        use core::fmt::Write;
        let (m, site) = irq_off_max();
        let _ = writeln!(
            crate::console::Console,
            "latency: window: interrupts-off max {} ns ending at {}",
            m * 100,
            site_text(site)
        );
        reset();
        m
    }

    pub fn reset() {
        for h in 0..crate::percpu::count() {
            OFF_MAX.get(h).store(0, Relaxed);
        }
    }

    /// The interrupts-off maximum as a `##BENCH` line for the benchmark harness (SCHED-SMP-SPEC 6.1: `irq_off_max`).
    #[inline(never)]
    fn bench_lines(irq_off: u64) {
        use core::fmt::Write;
        let _ = writeln!(
            crate::console::Console,
            "##BENCH irq_off_max {} ns",
            irq_off * 100
        );
    }

    /// The longest wait per lock class as `##BENCH` lines (B2; every class, so that a 0 is said). A frame of its own (KT13).
    #[inline(never)]
    fn lock_wait_lines() {
        use core::fmt::Write;
        for class in Class::ALL {
            let _ = writeln!(
                crate::console::Console,
                "##BENCH lock_wait_max_{class:?} {} ns",
                lock_wait_max(class) * 100
            );
        }
    }

    /// Where a span began, for a report line ("?": nowhere).
    #[inline(never)]
    fn site_text(site: Option<&'static Location<'static>>) -> alloc::string::String {
        site.map_or(alloc::string::String::from("?"), |s| {
            alloc::format!("{}:{}", s.file(), s.line())
        })
    }

    /// One syscall's line of the report (a frame of its own: KT13).
    #[inline(never)]
    fn syscall_line(n: usize) {
        use core::fmt::Write;
        let f = TRACE.figures(n);
        let _ = writeln!(
            crate::console::Console,
            "latency: syscall {n}: {} calls, {} us in all",
            f.calls,
            f.sys_total / 10
        );
    }

    /// Print the summary (the end of a run): the interrupts-off maximum, and the calls with the most time.
    pub fn report() {
        use core::fmt::Write;
        let (m, site) = irq_off_max();
        let _ = writeln!(
            crate::console::Console,
            "latency: interrupts-off max {} ns at {}",
            m * 100,
            site_text(site)
        );
        let mut most: alloc::vec::Vec<(u64, usize)> = (0..SYSCALLS)
            .map(|n| (TRACE.figures(n).sys_total, n))
            .filter(|(v, _)| *v > 0)
            .collect();
        most.sort_unstable_by(|a, b| b.cmp(a));
        bench_lines(m);
        lock_wait_lines();
        for (_, n) in most.into_iter().take(10) {
            syscall_line(n);
        }
    }
}

#[cfg(feature = "latency-trace")]
pub use on::*;

#[cfg(not(feature = "latency-trace"))]
mod off {
    use super::*;
    #[inline(always)]
    pub fn off_begin(_was_enabled: bool) -> u64 {
        0
    }
    #[inline(always)]
    pub fn off_end(_token: u64, _site: &'static Location<'static>) {}
    #[inline(always)]
    pub fn switch_out() {}
    #[inline(always)]
    pub fn switch_in() {}
    #[inline(always)]
    pub fn interrupts_on() {}
    #[inline(always)]
    pub fn syscall_begin(_n: usize) -> u64 {
        0
    }
    #[inline(always)]
    pub fn syscall_end(_n: usize, _began: u64) {}
    pub fn irq_off_max() -> (u64, Option<&'static Location<'static>>) {
        (0, None)
    }
    pub fn take_window() -> u64 {
        0
    }
    #[inline(always)]
    pub fn lock_waited(_class: Class, _waited: u64) {}
    pub fn lock_wait_max(_class: Class) -> u64 {
        0
    }
    pub fn reset() {}
    pub fn report() {}
    pub fn size_for(_harts: usize) {}
}

#[cfg(not(feature = "latency-trace"))]
pub use off::*;

/// A test section of known length is reported within 20% (and at the right place): the trace can see what it claims to.
#[cfg(feature = "latency-trace")]
pub fn the_latency_trace_can_see_a_long_section() -> Result<(), alloc::string::String> {
    let len = crate::timer::cycles_from_ns(5_000_000); // 5 ms of the counter
    reset();
    // (this hart's maximum: another hart waiting for a lock with interrupts off can record a longer span of its
    // own between the reset and the read, which says nothing about this section)
    let h = crate::irq::off(|| {
        let start = crate::timer::now();
        while crate::timer::now() < start + len {
            core::hint::spin_loop();
        }
        this_hart()
    });
    let (cycles, site) = irq_off_max_on(h);
    if !(len..=len + len / 5).contains(&cycles) {
        return Err(alloc::format!(
            "a {len}-cycle interrupts-off section was reported as {cycles} cycles"
        ));
    }
    match site {
        Some(s) if s.file().ends_with("latency.rs") => Ok(()),
        other => Err(alloc::format!("the span was attributed to {other:?}")),
    }
}
