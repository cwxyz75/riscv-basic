//! The stall report (`stalldump` on the kernel line; the boot harness always passes it). A hang leaves the harness only the harts' registers: every hart in
//! the firmware's suspend or in `wfi` (a thread waiting for a wake that never came, or one that polls a timer forever), or every hart in the scheduler's
//! idle path (a loop that finds work and does not run it). This prints what waits for what. A hang with a hart that spins or wakes all the time is
//! reported too, after `BUSY_QUIET_NS`, by a hart that does pass its idle loop (none does: no report; and one that spins holding a lock the report
//! takes cuts it short after the harts' counters).
//!
//! An idle hart checks, on every pass of its idle loop and before it halts, whether the console has printed nothing for `QUIET_NS` while every hart is idle
//! (halted, or passing through its idle loop a moment ago): nothing runs and nothing is being said, which is a hang (a test that is merely slow keeps a hart
//! busy, short of `BUSY_QUIET_NS`; a printing boot keeps the counter moving). It reports once per silence: each hart's counters (no lock), the scheduler's record of every thread, the
//! pager waits, the object waits with the object's signals now, and the processes. A hart that idles with nothing armed arms a heartbeat `BEAT_NS` ahead,
//! so the check runs even when no timer would ever fire. A boot without the argument arms nothing and checks nothing.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

/// A hart with nothing armed wakes this often to look (nanoseconds).
const BEAT_NS: u64 = 20_000_000_000;
/// No output for this long with every hart idle is a hang (nanoseconds).
const QUIET_NS: u64 = 30_000_000_000;
/// No output for this long is a hang even with a hart busy (nanoseconds): one that spins is never idle, and the boot harness gives up after 180 s
/// of silence.
const BUSY_QUIET_NS: u64 = 90_000_000_000;
/// Every hart idle must hold for this long, at looks that agree, before a report (nanoseconds): a slow test whose threads block for a moment is not a hang.
const HOLD_NS: u64 = 5_000_000_000;
/// A hart that passed through its idle loop this recently is idle (nanoseconds).
const RECENT_NS: u64 = 200_000_000;

/// When this hart's heartbeat is due, as the hart that armed it last (a hint for `after_halt`; one word: a wrong hart's value is a missing or extra note).
static BEAT: AtomicU64 = AtomicU64::new(0);
static ON: AtomicU8 = AtomicU8::new(255);
/// The console's output count as the last look saw it, and when it last changed.
static SEEN_TAKES: AtomicU64 = AtomicU64::new(0);
static SEEN_AT: AtomicU64 = AtomicU64::new(0);
/// The hart is halted in its idle loop (between `before_halt` and `after_halt`).
static HALTED: crate::percpu::Table<AtomicBool> =
    crate::percpu::Table::new(AtomicBool::new(false), || AtomicBool::new(false));
/// When each hart last passed through its idle loop (nanoseconds, 0: never).
static PASSED: crate::percpu::Table<AtomicU64> =
    crate::percpu::Table::new(AtomicU64::new(0), || AtomicU64::new(0));

/// Size the tables for `harts` harts (OD279, `smp::size_for`).
pub fn size_for(harts: usize) {
    HALTED.init(harts);
    PASSED.init(harts);
}
/// The console's output count when the last report ended (its own lines included): a new report needs output since, so a hang reports once and a slow
/// test that was silent for a while does not use up the report of a later hang.
/// Since when every look has found every hart idle (0: some look did not).
static ALL_IDLE_SINCE: AtomicU64 = AtomicU64::new(0);
static REPORTED_TAKES: AtomicU64 = AtomicU64::new(u64::MAX);

fn enabled() -> bool {
    let v = ON.load(Ordering::Relaxed);
    if v != 255 {
        return v == 1;
    }
    let on = crate::dtb::boot_arg_present("stalldump");
    ON.store(u8::from(on), Ordering::Relaxed);
    on
}

/// Hart `h` is at the top of a pass of its idle loop.
pub fn idle_pass(h: usize) {
    if !enabled() {
        return;
    }
    let now = crate::timer::now_ns();
    if let Some(a) = PASSED.try_get(h) {
        a.store(now.max(1), Ordering::Relaxed);
    }
    check(h, now);
}

/// The idle loop of hart `h` is about to halt with `ev` as its next timer event (already armed), interrupts off.
pub fn before_halt(h: usize, now: u64, ev: Option<u64>) {
    if !enabled() {
        return;
    }
    // (a timer far ahead is as good as none: with every hart asleep until it, no hart looks, and a hang says nothing)
    if ev.is_none_or(|e| e > now.saturating_add(BEAT_NS)) {
        BEAT.store(now.saturating_add(BEAT_NS), Ordering::Relaxed);
        crate::timer::program(Some(now.saturating_add(BEAT_NS)));
    } else {
        BEAT.store(0, Ordering::Relaxed);
    }
    if let Some(a) = HALTED.try_get(h) {
        a.store(true, Ordering::SeqCst);
    }
}

/// The hart woke from its halt, interrupts still off.
pub fn after_halt(h: usize, now: u64, work: impl FnOnce() -> bool) {
    if let Some(a) = HALTED.try_get(h) {
        a.store(false, Ordering::SeqCst);
    }
    // (a wake by the heartbeat itself that finds work queued: the heartbeat rescued a lost poke, which without it is a hang; say so)
    if enabled()
        && BEAT.load(Ordering::Relaxed) != 0
        && now >= BEAT.load(Ordering::Relaxed)
        && work()
    {
        let mut out = crate::console::Console;
        let _ = core::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "stalldiag: hart {h} woke by its heartbeat with work queued: a lost poke\n"
            ),
        );
    }
}

/// Look at the console and the other harts; report if nothing has been said for `QUIET_NS` and every hart is idle.
fn check(h: usize, now: u64) {
    let takes = crate::console::output_takes();
    if takes != SEEN_TAKES.load(Ordering::Relaxed) || SEEN_AT.load(Ordering::Relaxed) == 0 {
        SEEN_TAKES.store(takes, Ordering::Relaxed);
        SEEN_AT.store(now.max(1), Ordering::Relaxed);
        return;
    }
    if now.saturating_sub(SEEN_AT.load(Ordering::Relaxed)) < QUIET_NS {
        return;
    }
    let started = crate::smp::started();
    let long = now.saturating_sub(SEEN_AT.load(Ordering::Relaxed)) >= BUSY_QUIET_NS;
    if !long && !idle_and_held(h, started, now) {
        return;
    }
    if REPORTED_TAKES.swap(takes, Ordering::SeqCst) != takes {
        report(started, now, Some(long));
        REPORTED_TAKES.store(crate::console::output_takes(), Ordering::SeqCst);
    }
}

/// Every hart but `h` is idle, and has been at every look for `HOLD_NS`.
fn idle_and_held(h: usize, started: usize, now: u64) -> bool {
    let all_idle = (0..started).all(|x| {
        x == h
            || HALTED.try_get(x).is_some_and(|a| a.load(Ordering::SeqCst))
            || PASSED
                .try_get(x)
                .is_some_and(|a| now.saturating_sub(a.load(Ordering::Relaxed)) < RECENT_NS)
    });
    if !all_idle {
        ALL_IDLE_SINCE.store(0, Ordering::Relaxed);
        return false;
    }
    let since = ALL_IDLE_SINCE.load(Ordering::Relaxed);
    if since == 0 {
        ALL_IDLE_SINCE.store(now.max(1), Ordering::Relaxed);
        return false;
    }
    now.saturating_sub(since) >= HOLD_NS
}

/// The report on request (`debug_stat` 476, test kernels).
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub fn report_now() {
    report(crate::smp::started(), crate::timer::now_ns(), None);
}

/// The report's first line (a frame of its own: KT13). `stalled`: `Some(long)` from the watch, `None` for a report a test asked for, which says so and not that the system was quiet.
#[inline(never)]
#[cold]
fn header(started: usize, now: u64, stalled: Option<bool>) {
    use core::fmt::Write as _;
    let mut out = crate::console::Console;
    match stalled {
        Some(long) => {
            let (quiet, harts) = if long {
                (BUSY_QUIET_NS, "whatever the harts do")
            } else {
                (QUIET_NS, "every hart idle")
            };
            let _ = writeln!(
                out,
                "stalldiag: no output for {} s, {harts}, of {started} (now {} ms)",
                quiet / 1_000_000_000,
                now / 1_000_000
            );
        }
        None => {
            let _ = writeln!(
                out,
                "stalldiag: asked for by a test, no stall, of {started} (now {} ms)",
                now / 1_000_000
            );
        }
    }
}

#[inline(never)]
#[cold]
fn report(started: usize, now: u64, stalled: Option<bool>) {
    use core::fmt::Write as _;
    let mut out = crate::console::Console;
    header(started, now, stalled);
    for h in 0..started {
        hart_line(h, now);
    }
    // (the lines below allocate, and an allocation that fails panics: beside busy harts with frames tight, a quiet test must not be ended by its report)
    if crate::kmem::frames_tight() {
        let _ = writeln!(
            out,
            "stalldiag: frames are tight: threads and processes not listed"
        );
        return;
    }
    for line in crate::thread::stall_lines(started) {
        let _ = writeln!(out, "stalldiag: {line}");
    }
    crate::user::report_stall();
    crate::user::report_processes();
}

/// One hart's counters, read with no lock (a frame of its own; each print is a call of `put`, so that no frame holds many format arguments: KT13).
#[inline(never)]
#[cold]
fn hart_line(h: usize, now: u64) {
    let p = crate::percpu::hart(h);
    let o = Ordering::Relaxed;
    put("stalldiag: hart", h as u64);
    put("running", p.running.load(o));
    put(
        "halted",
        u64::from(HALTED.try_get(h).is_some_and(|a| a.load(o))),
    );
    put(
        "ms since idle pass",
        PASSED
            .try_get(h)
            .map_or(0, |a| now.saturating_sub(a.load(o)) / 1_000_000),
    );
    put("timer ticks", p.timer_ticks.load(o));
    put("ipis", p.ipis.load(o));
    put("resched ipis", p.resched_ipis.load(o));
    put("idle halts", p.idle_wfi.load(o));
    put("idle suspend", p.idle_suspend.load(o));
    put("\n", 0);
}

/// ` <name> <v>` on the console (a line ends with the name `\n`).
#[inline(never)]
#[cold]
fn put(name: &str, v: u64) {
    use core::fmt::Write as _;
    let mut out = crate::console::Console;
    if name == "\n" {
        let _ = writeln!(out);
    } else {
        let _ = write!(out, " {name} {v}");
    }
}
