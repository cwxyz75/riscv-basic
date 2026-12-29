//! The pause detector (T284), the kernel's half: each hart records how late it took its own timer interrupt against the value it
//! programmed into `stimecmp`, and a timing test asks whether a pause covered its window. The rule (what is kept, what covers a
//! window, when to take a window again) is `kcore::pause`, tested on the host.
//!
//! A timer interrupt late by more than a test's bound means that the hart did not take it for that long: the host did not run the
//! emulated hart (QEMU's `time` follows the host clock, so a stopped vCPU thread finds its deadline long past), or the hart ran with
//! interrupts off for that long. The second is a kernel delay that this detector cannot tell from the first in one sample; a kernel
//! that does it at every wake still fails, because three covered windows in a row fail a test (`kcore::pause::Resampler`), and the
//! `latency-trace` build measures interrupts-off spans directly. What the detector does tell apart is the case that matters for the
//! timing tests: a wake that the scheduler delayed after an interrupt taken on time (no pause), from a wake that came late because the
//! interrupt itself came late (a pause).
//!
//! What tells the two apart is that a pause of the whole emulator stops every vCPU at once: a window counts as covered only when two harts took
//! an interrupt that late inside it (`kcore::pause::covering`; on a one-hart machine the one hart), while a kernel that holds
//! interrupts off, waits for a lock in the timer handler or delays a wake does it on one hart. The host can also leave one vCPU's
//! thread off its CPUs and run the others (seen with the busy hart of a timing test: every other one idle). That counts only where
//! it is shown: a thread spinning on the hart stamps it (`ran`), and at the first interrupt since a stamp the time since it is time
//! in which the hart executed nothing (`kcore::pause::stopped_for`).
//! Two helpers keep every hart able to be late: after taking a timer interrupt a hart arms a sentinel 1 ms ahead until its handler arms the next event, and while a test
//! watches (`watch`) every hart keeps a deadline at most 1 ms ahead (a heartbeat). The recording runs in every kernel (one `time` read
//! and a few relaxed atomics per arm, a counter per interrupt);
//! only the readout is for test kernels: `debug_stat` 216 to 218 (SYSCALLS.md).

use crate::percpu::Table;
use core::sync::atomic::{AtomicU64, Ordering};
use kcore::pause::HartRing;

/// When each hart's timer interrupt is due by what it programmed (`time` counter cycles, `kcore::pause::rearm`; `u64::MAX`: nothing
/// armed). Written by `armed` before the CSR, with interrupts off, so an interrupt taken afterwards is measured against the value that
/// raised it or a later one (a lateness is never overstated).
static ARMED: Table<AtomicU64> = Table::new(AtomicU64::new(u64::MAX), || AtomicU64::new(u64::MAX));
static RINGS: Table<HartRing> = Table::new(HartRing::new(), HartRing::new);
/// The stops each hart was shown to have made (`kcore::pause::stopped_for`): (arrival, microseconds not run).
static STOPPED: Table<HartRing> = Table::new(HartRing::new(), HartRing::new);
/// The timer and external interrupts each hart has taken: with `ran`'s stamp, whether the kernel ran on the hart since.
static IRQS: Table<AtomicU64> = Table::new(AtomicU64::new(0), || AtomicU64::new(0));
/// `ran`'s last two stamps on each hart with no interrupt between them: the time (counter cycles) of the earlier one (`u64::MAX`:
/// there is none) and of the later, and `IRQS` then.
static RAN_PREV: Table<AtomicU64> =
    Table::new(AtomicU64::new(u64::MAX), || AtomicU64::new(u64::MAX));
static RAN_AT: Table<AtomicU64> = Table::new(AtomicU64::new(0), || AtomicU64::new(0));
static RAN_IRQS: Table<AtomicU64> =
    Table::new(AtomicU64::new(u64::MAX), || AtomicU64::new(u64::MAX));

/// Size the per-hart tables (OD279).
pub fn size_for(harts: usize) {
    ARMED.init(harts);
    RINGS.init(harts);
    STOPPED.init(harts);
    IRQS.init(harts);
    RAN_PREV.init(harts);
    RAN_AT.init(harts);
    RAN_IRQS.init(harts);
}
/// While a timing test measures (until this `now_ns` time), every hart arms its timer at most `HEARTBEAT_NS` ahead (`cap`), so a hart
/// that the host stops is late for an interrupt whatever it was doing: without it a hart that runs a thread with nothing else armed
/// (tickless, L13) has no deadline that a pause could make late.
static WATCH_UNTIL: AtomicU64 = AtomicU64::new(0);
const HEARTBEAT_NS: u64 = 1_000_000;
/// How far ahead the sentinel is that `timer_taken` arms until the handler arms the real next event.
const SENTINEL_NS: u64 = 1_000_000;
/// The same in counter cycles, computed once (the counter's rate is fixed at boot).
static SENTINEL_CYCLES: AtomicU64 = AtomicU64::new(0);

fn hart() -> usize {
    crate::percpu::this().index.load(Ordering::Relaxed)
}

fn record_in(ring: &HartRing, now: u64, cycles: u64) {
    let us = crate::timer::ns_from_cycles(cycles) / 1000;
    ring.record(crate::timer::ns_at(now) / 1000, us);
}

fn record(h: usize, now: u64, late_cycles: u64) {
    if let Some(r) = RINGS.try_get(h) {
        record_in(r, now, late_cycles);
    }
}

/// This hart is about to program `stimecmp` with `cycles`: record when the interrupt it raises is due, and keep as a sample an interrupt
/// this write cancels after it fell due (the hart never took it: `kcore::pause::rearm`). A value already past is due from the moment it
/// is written (the scheduler arms an event that is already due whenever its clock lags the counter; that is not the hardware's
/// lateness), unless an interrupt still pending was due earlier, which a re-arm must not hide.
pub fn armed(cycles: u64) {
    let h = hart();
    if let Some(a) = ARMED.try_get(h) {
        let now = crate::timer::now();
        let (due, missed) = kcore::pause::rearm(a.load(Ordering::Relaxed), cycles, now);
        a.store(due, Ordering::Relaxed);
        if missed > 0 {
            record(h, now, missed);
        }
    }
}

/// This hart has taken an interrupt (`timer_taken` calls it for the timer's, the external one's handlers for theirs): count it,
/// and keep what it shows the hart not to have run (`ran`). Interrupts are off. The kernel's few instructions from the trap's entry
/// to here, and anything firmware did in machine mode since the stamp, count into the stop: neither is seen by the count.
pub fn interrupted() {
    let h = hart();
    let Some(n) = IRQS.try_get(h) else {
        return;
    };
    // (its own hart writes it, with interrupts off)
    let irqs = n.load(Ordering::Relaxed).wrapping_add(1);
    n.store(irqs, Ordering::SeqCst);
    if WATCH_UNTIL.load(Ordering::Relaxed) == 0 {
        return;
    }
    let (Some(prev), Some(at), Some(stamped), Some(stopped)) = (
        RAN_PREV.try_get(h),
        RAN_AT.try_get(h),
        RAN_IRQS.try_get(h),
        STOPPED.try_get(h),
    ) else {
        return;
    };
    // (the earlier stamp: a hart stopped inside `ran` before it read the clock writes a later one that is already past the stop. A
    // hart that was running would have stamped many times since, so the earlier of its last two is then as young as the later)
    let stamp = prev.load(Ordering::SeqCst).min(at.load(Ordering::SeqCst));
    let now = crate::timer::now();
    let cycles = kcore::pause::stopped_for(stamp, stamped.load(Ordering::SeqCst), irqs, now);
    if cycles > 0 {
        record_in(stopped, now, cycles);
    }
}

/// The calling thread is running on its hart now. Only for a thread that is pinned to its hart and spins without blocking while a
/// timing test watches (the latency test's load): see `kcore::pause::stopped_for`.
pub fn ran() {
    let h = hart();
    if let (Some(n), Some(prev), Some(at), Some(stamped)) = (
        IRQS.try_get(h),
        RAN_PREV.try_get(h),
        RAN_AT.try_get(h),
        RAN_IRQS.try_get(h),
    ) {
        // (the count before the time: an interrupt taken between the two leaves the stamp with a count that no later one follows.
        // `SeqCst`, so that the compiler keeps the order the handler relies on)
        let count = n.load(Ordering::SeqCst);
        let before = if stamped.load(Ordering::SeqCst) == count {
            at.load(Ordering::SeqCst)
        } else {
            u64::MAX
        };
        prev.store(before, Ordering::SeqCst);
        at.store(crate::timer::now(), Ordering::SeqCst);
        stamped.store(count, Ordering::SeqCst);
    }
}

/// This hart has just taken its timer interrupt (called first in the trap handler's timer branch, before any lock is taken: a wait
/// for a lock is the kernel's delay, not the interrupt's). Records how late it came, then arms a sentinel `SENTINEL_NS` ahead until
/// the handler arms the real next event (every path of the timer branch does, `thread::program_timer`): a hart stopped between the two
/// would otherwise have nothing armed to be late for. (The stalls of the host-stall injector were seen to land just there, between a
/// taken interrupt and the re-arm, again and again: three of three undetected stalls in one boot of the planted-delay kernel.)
pub fn timer_taken() {
    interrupted();
    let h = hart();
    let now = crate::timer::now();
    let Some(a) = ARMED.try_get(h) else {
        return;
    };
    let armed = a.load(Ordering::Relaxed);
    if armed != u64::MAX && now >= armed {
        record(h, now, now.saturating_sub(armed));
    }
    let mut ahead = SENTINEL_CYCLES.load(Ordering::Relaxed);
    if ahead == 0 {
        ahead = crate::timer::cycles_from_ns(SENTINEL_NS).max(1);
        SENTINEL_CYCLES.store(ahead, Ordering::Relaxed);
    }
    let sentinel = now.saturating_add(ahead);
    a.store(sentinel, Ordering::Relaxed);
    crate::timer::write_raw(sentinel);
}

/// A timing test measures for the next `ns` nanoseconds (0: it has finished): every hart keeps a deadline at most 1 ms ahead meanwhile.
/// The other harts are told at once (a reschedule interrupt, whose handler re-arms through `thread::program_timer`): a hart that runs a
/// lone thread with nothing armed, or idles with nothing armed, would otherwise not re-arm until something else woke it. This hart
/// re-arms at its next switch or interrupt.
pub fn watch(ns: u64) {
    if ns != 0 {
        // (a stamp of an earlier measurement proves nothing about this one)
        for stamped in RAN_IRQS.iter() {
            stamped.store(u64::MAX, Ordering::SeqCst);
        }
    }
    WATCH_UNTIL.store(
        if ns == 0 {
            0
        } else {
            crate::timer::now_ns().saturating_add(ns).max(1)
        },
        Ordering::Relaxed,
    );
    if ns != 0 {
        crate::smp::kick_others();
    }
}

/// The event a hart arms (`thread::program_timer`): `ev`, or at most a heartbeat ahead while a test watches.
pub fn cap(ev: Option<u64>) -> Option<u64> {
    let until = WATCH_UNTIL.load(Ordering::Relaxed);
    if until == 0 {
        return ev; // (no test watches: no clock read on the common path)
    }
    let now = crate::timer::now_ns();
    if now >= until {
        return ev;
    }
    let beat = now.saturating_add(HEARTBEAT_NS);
    Some(ev.map_or(beat, |e| e.min(beat)))
}

fn rings() -> impl Iterator<Item = &'static HartRing> {
    RINGS.iter().take(crate::smp::started().max(1))
}

/// Whether a pause covers `[start_ns, end_ns]` (the `now_ns` clock) for a test whose bound is `bound_us`: seen on two harts (on a
/// one-hart machine, the one), or on one hart shown not to have run, `kcore::pause::covering_witnessed`. Besides the interrupts already taken late, a hart that is late **now**
/// counts (`overdue_now`): a test judges its window as it ends, when a hart that the host still has stopped has not yet taken the
/// interrupt that would record it (T287).
pub fn covering(start_ns: u64, end_ns: u64, bound_us: u64) -> kcore::pause::Cover {
    let overdue = overdue_now();
    kcore::pause::covering_witnessed(
        rings(),
        &overdue,
        STOPPED.iter().take(crate::smp::started().max(1)),
        start_ns / 1000,
        end_ns.div_ceil(1000),
        bound_us,
    )
}

/// How long (microseconds) each online hart other than this one has had a timer interrupt due and not taken, now (0: none). This hart
/// is excluded: it is running this code. An offline hart is excluded: it takes no wakes, and what it has armed says nothing.
pub fn overdue_now() -> alloc::vec::Vec<u64> {
    let me = hart();
    let now = crate::timer::now();
    (0..crate::smp::started().max(1))
        .map(|h| {
            if h == me || !crate::percpu::hart(h).online.load(Ordering::Acquire) {
                return 0;
            }
            let armed = ARMED
                .try_get(h)
                .map_or(u64::MAX, |a| a.load(Ordering::Relaxed));
            if armed != u64::MAX && now > armed {
                crate::timer::ns_from_cycles(now - armed) / 1000
            } else {
                0
            }
        })
        .collect()
}

/// This hart has just been held with interrupts off by the frame ledger's audit (`quiesce`: the stop of every hart is the kernel's own, a debug and test
/// path): a timer interrupt that fell due meanwhile is not the host's lateness, and three harts late at once would read as a host pause that covers the
/// window of a timing test. What was armed and is already past is taken as due now (T284; MLK1). Interrupts are off.
pub fn stop_ended() {
    if let Some(a) = ARMED.try_get(hart()) {
        let armed = a.load(Ordering::Relaxed);
        if armed != u64::MAX {
            a.store(armed.max(crate::timer::now()), Ordering::Relaxed);
        }
    }
}

/// This hart is going offline: nothing it armed is waited for any more (the hart takes no wakes), so it is not counted as overdue when it
/// comes back before it re-arms.
pub fn forget_armed() {
    if let Some(a) = ARMED.try_get(hart()) {
        a.store(u64::MAX, Ordering::Relaxed);
    }
}

/// What each hart has armed, relative to now in microseconds (a minus sign: due that long ago and not taken; "none": nothing armed),
/// for a failure message (`harts_go_offline_and_come_back`, T287: whether the sleepers' deadlines sit on a hart that is not taking them).
pub fn armed_report() -> alloc::string::String {
    use core::fmt::Write as _;
    let mut out = alloc::string::String::new();
    let now = crate::timer::now();
    for h in 0..crate::smp::started().max(1) {
        let armed = ARMED
            .try_get(h)
            .map_or(u64::MAX, |a| a.load(Ordering::Relaxed));
        if armed == u64::MAX {
            let _ = write!(out, " {h}: none");
        } else if armed >= now {
            let _ = write!(
                out,
                " {h}: +{}",
                crate::timer::ns_from_cycles(armed - now) / 1000
            );
        } else {
            let _ = write!(
                out,
                " {h}: -{}",
                crate::timer::ns_from_cycles(now - armed) / 1000
            );
        }
    }
    out
}

/// Samples less late than this are not counted by `paused_in`: the emulator's ordinary lateness is a hart that ran.
const PAUSED_MIN_US: u64 = 2_000;

/// How long, summed over the harts, the harts were not taking their timer interrupts inside `[start_ns, end_ns]` (microseconds),
/// counting only samples at least 2 ms late.
pub fn paused_in(start_ns: u64, end_ns: u64) -> u64 {
    kcore::pause::paused_total(
        rings(),
        start_ns / 1000,
        end_ns.div_ceil(1000),
        PAUSED_MIN_US,
    )
}

/// How long (microseconds) hart `h` was not taking its timer interrupts inside `[start_ns, end_ns]`, counting only samples at least 2 ms late
/// (T345): a thread running on `h` was charged that time on the CPU clock, which is the guest's clock, though the host did not run it. A kernel
/// that holds interrupts off on `h` for that long is counted too (no ring can tell it from the host); what is not counted is a CPU alarm
/// that the kernel armed late, which is no interrupt taken late.
pub fn paused_on(h: usize, start_ns: u64, end_ns: u64) -> u64 {
    RINGS.try_get(h).map_or(0, |r| {
        r.paused_in(start_ns / 1000, end_ns.div_ceil(1000), PAUSED_MIN_US)
    })
}

/// Print `##PAUSE <test> hart <h> late <us> us` (`kcore::testlog::pause`): a window of `test` that a pause covered.
pub fn report(test: &str, hart: usize, late_us: u64) {
    let _ = kcore::testlog::pause(&mut crate::console::Console, test, hart, late_us);
}
