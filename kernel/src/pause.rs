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
//! A sample alone cannot say which it was, so a test kernel also keeps, for each interrupt at least `PAUSED_MIN_US` late, what it
//! interrupted (`Interrupted`) and judges it (`kcore::pause::late_kind`) against the hart's last return from a trap and last halt:
//! `late_line` prints it, and the harness adds the symbol to the `kernel:0x` addresses.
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
use alloc::string::String;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use kcore::pause::{HartRing, Late, LateFacts, LateKind, LateRing};

/// What each hart's late timer interrupts found (test kernels).
static LATE: Table<LateRing> = Table::new(LateRing::new(), LateRing::new);

/// What a timer interrupt interrupted.
pub struct Interrupted {
    pub pc: u64,
    pub ra: u64,
    pub user: bool,
}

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
    LATE.init(harts);
}
/// While a timing test measures (until this `now_ns` time), every hart arms its timer at most `HEARTBEAT_NS` ahead (`cap`), so a hart
/// that the host stops is late for an interrupt whatever it was doing: without it a hart that runs a thread with nothing else armed
/// (tickless, L13) has no deadline that a pause could make late.
static WATCH_UNTIL: AtomicU64 = AtomicU64::new(0);
/// The watch in force arms no heartbeat (`witness`).
static NO_HEARTBEAT: AtomicBool = AtomicBool::new(false);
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
            note_late(h, missed, None, now.saturating_sub(missed));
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

/// The process whose threads may stamp by `debug_stat` 451: the one that last turned the watch on (218, which needs the debug
/// resource). 0: none.
pub static STAMPER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The calling thread is running on its hart now. Only for a thread that spins without blocking while a timing test watches (the
/// latency test's load; `ran_unbroken` for the CPU timers' spinners): see `kcore::pause::stopped_for`. A thread that may end while
/// a test watches calls `unstamp` first.
pub fn ran() {
    stamp();
}

/// Stamp this hart, and say when it was stamped last and when now, if no interrupt was taken between the two. The counter is read
/// once: a hart stopped after the read leaves the earlier time in the stamp, so the next call still sees the whole stop.
fn stamp() -> Option<(u64, u64)> {
    let h = hart();
    let (Some(n), Some(prev), Some(at), Some(stamped)) = (
        IRQS.try_get(h),
        RAN_PREV.try_get(h),
        RAN_AT.try_get(h),
        RAN_IRQS.try_get(h),
    ) else {
        return None;
    };
    // (the count before the time: an interrupt taken between the two leaves the stamp with a count that no later one follows.
    // `SeqCst`, so that the compiler keeps the order the handler relies on)
    let count = n.load(Ordering::SeqCst);
    let before = if stamped.load(Ordering::SeqCst) == count {
        at.load(Ordering::SeqCst)
    } else {
        u64::MAX
    };
    prev.store(before, Ordering::SeqCst);
    let now = crate::timer::now();
    at.store(now, Ordering::SeqCst);
    stamped.store(count, Ordering::SeqCst);
    (before != u64::MAX).then_some((before, now))
}

/// `ran`, for a thread whose timer the host may hold back past its own resuming: the emulator runs a resumed hart before it delivers
/// what fell due meanwhile, so by the next interrupt the thread has stamped again and `interrupted` sees no stop. **No** interrupt
/// between two stamps means no kernel code ran on the hart between them (it enters only by one; a user thread stamps by a system
/// call that does nothing else, `arch::riscv64::trap::stamp_call`, and a fault of its own takes the stamp back), so a gap of `PAUSED_MIN_US` or
/// more between them is time the hart executed nothing (or firmware in machine mode, which no count sees). Kept like
/// `interrupted`'s stops.
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub fn ran_unbroken() {
    let was = crate::irq::save_and_disable();
    if let (Some((before, now)), Some(stopped)) = (stamp(), STOPPED.try_get(hart())) {
        let gap = now.saturating_sub(before);
        if WATCH_UNTIL.load(Ordering::Relaxed) != 0
            && crate::timer::ns_from_cycles(gap) / 1000 >= PAUSED_MIN_US
        {
            record_in(stopped, now, gap);
        }
    }
    crate::irq::restore(was);
}

/// The spinning thread of this hart is ending: it leaves the hart with no interrupt, so its stamp would read the idle time up to
/// the next one as a stop.
pub fn unstamp() {
    let was = crate::irq::save_and_disable();
    if let Some(stamped) = RAN_IRQS.try_get(hart()) {
        stamped.store(u64::MAX, Ordering::SeqCst);
    }
    crate::irq::restore(was);
}

/// This hart has just taken its timer interrupt (called first in the trap handler's timer branch, before any lock is taken: a wait
/// for a lock is the kernel's delay, not the interrupt's). Records how late it came, then arms a sentinel `SENTINEL_NS` ahead until
/// the handler arms the real next event (every path of the timer branch does, `thread::program_timer`): a hart stopped between the two
/// would otherwise have nothing armed to be late for. (The stalls of the host-stall injector were seen to land just there, between a
/// taken interrupt and the re-arm, again and again: three of three undetected stalls in one boot of the planted-delay kernel.)
pub fn timer_taken(at: &Interrupted) {
    interrupted();
    let h = hart();
    let now = crate::timer::now();
    let Some(a) = ARMED.try_get(h) else {
        return;
    };
    let armed = a.load(Ordering::Relaxed);
    if armed != u64::MAX && now >= armed {
        record(h, now, now.saturating_sub(armed));
        note_late(h, now.saturating_sub(armed), Some(at), armed);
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

/// Keep what a late timer interrupt found (`at`: none, it was re-armed over and never taken). Interrupts are off, on hart `h`
/// itself. Nothing is done but the comparison when it is not late.
#[inline(never)] // (a frame of its own: this is under the trap handler and every re-arm)
fn note_late(h: usize, late_cycles: u64, at: Option<&Interrupted>, due: u64) {
    if !cfg!(feature = "test-knobs") {
        return;
    }
    let late_us = crate::timer::ns_from_cycles(late_cycles) / 1000;
    if late_us < PAUSED_MIN_US {
        return;
    }
    let Some(ring) = LATE.try_get(h) else {
        return;
    };
    let me = crate::percpu::this();
    let cause = me.resume_cause.load(Ordering::Relaxed);
    let (pc, ra, user, kind) = match at {
        Some(at) => {
            let facts = LateFacts {
                due,
                pc: at.pc,
                user: at.user,
                taken: crate::timer::now(),
                slack: crate::timer::cycles_from_ns(HALT_SLACK_NS),
                resume_in: me.resume_in.load(Ordering::Relaxed),
                resume_pc: me.resume_pc.load(Ordering::Relaxed),
                resume_at: me.resume_at.load(Ordering::Relaxed),
                halt_in: me.halt_in.load(Ordering::Relaxed),
                halt_out: me.halt_out.load(Ordering::Relaxed),
                before: if at.user {
                    0
                } else {
                    instruction_before(at.pc)
                },
            };
            (at.pc, at.ra, at.user, kcore::pause::late_kind(&facts))
        }
        None => (0, 0, false, LateKind::Rearmed),
    };
    ring.record(&Late {
        at_us: crate::timer::ns_at(crate::timer::now()) / 1000,
        late_us,
        pc,
        ra,
        thread: me.running.load(Ordering::Relaxed),
        user,
        kind,
        cause,
        a7: me.resume_a7.load(Ordering::Relaxed),
        from: if me.switch_at.load(Ordering::Relaxed) >= due {
            me.switch_from.load(Ordering::Relaxed).wrapping_add(1)
        } else {
            0
        },
    });
}

/// The four bytes before `pc` in the kernel's text.
fn instruction_before(pc: u64) -> u32 {
    let at = pc.wrapping_sub(4) as usize as *const u16;
    // SAFETY: `pc` is where a kernel instruction was about to run, so the four bytes before it are the kernel's text (or the padding
    // inside it), mapped readable; two aligned halves, since an instruction may start on any 2-byte boundary.
    unsafe {
        u32::from(core::ptr::read_volatile(at))
            | u32::from(core::ptr::read_volatile(at.wrapping_add(1))) << 16
    }
}

/// The hart is switching from thread `from` (interrupts off).
pub fn switching(from: u64) {
    if cfg!(feature = "test-knobs") {
        let me = crate::percpu::this();
        me.switch_from.store(from, Ordering::Relaxed);
        me.switch_at.store(crate::timer::now(), Ordering::Relaxed);
    }
}

/// The idle loop is about to halt the hart, and has come back (interrupts off).
pub fn halting() {
    if cfg!(feature = "test-knobs") {
        let me = crate::percpu::this();
        me.halt_in.store(crate::timer::now(), Ordering::Relaxed);
        me.halt_out.store(0, Ordering::Relaxed);
    }
}

pub fn halted() {
    if cfg!(feature = "test-knobs") {
        crate::percpu::this()
            .halt_out
            .store(crate::timer::now(), Ordering::Relaxed);
    }
}

/// The late interrupts kept by every hart, with the hart.
pub fn lates() -> impl Iterator<Item = (usize, Late)> {
    LATE.iter()
        .enumerate()
        .take(crate::smp::started().max(1))
        .flat_map(|(h, r)| r.records().map(move |l| (h, l)))
}

/// One record in words. The addresses are link addresses (the slide taken off), so that the harness can name them. (Each part has a
/// frame of its own: the 1 KiB budget.)
#[inline(never)]
pub fn describe(hart: usize, l: &Late) -> String {
    let mut s = String::new();
    let _ = write!(
        s,
        "late-irq: hart {hart}, {} us late, thread {}, ",
        l.late_us, l.thread
    );
    if l.kind != LateKind::Rearmed {
        where_said(&mut s, l);
    }
    verdict_said(&mut s, l);
    if l.from != 0 {
        let _ = write!(
            s,
            "; the hart switched from thread {} after it fell due, so the section may be that thread's",
            l.from - 1
        );
    }
    s
}

#[inline(never)]
fn where_said(s: &mut String, l: &Late) {
    let link = |a: u64| a.wrapping_sub(crate::arch::slide());
    let _ = if l.user {
        write!(s, "user pc {:#x}: ", l.pc)
    } else {
        write!(
            s,
            "pc kernel:{:#x} ra kernel:{:#x}: ",
            link(l.pc),
            link(l.ra)
        )
    };
}

#[inline(never)]
fn verdict_said(s: &mut String, l: &Late) {
    match l.kind {
        LateKind::Halted => s.push_str("HOST: it fell due while the hart was halted (the idle loop's wait or the firmware's suspend), nothing held it"),
        LateKind::Running => s.push_str("HOST: taken in the middle of ordinary code with interrupts on"),
        LateKind::Firmware => s.push_str("FIRMWARE: taken just after a call into it"),
        LateKind::SectionEnd => s.push_str(
            "KERNEL suspected: taken where interrupts are turned on again, so the section before held them off (or the host stopped the hart inside it)",
        ),
        LateKind::TrapExit => {
            s.push_str("KERNEL suspected: it fell due inside the handler of ");
            trap_said(s, l);
            s.push_str(", taken at the first instruction after its return (or the host stopped the hart inside it)");
        }
        LateKind::HeldBefore => {
            s.push_str("KERNEL suspected: already due when the last trap (");
            trap_said(s, l);
            s.push_str(") began and taken where it returned to, so that handler, or an earlier trap or section, held it off (or the host stopped the hart there)");
        }
        // (T284: the switch path was 69 us of instructions at most on one hart; on more harts the count was not clean. So this names
        // the shape, not a culprit, and no window is excused by it)
        LateKind::Rearmed if l.from != 0 => {
            s.push_str("SWITCH PATH: fell due before a thread switch and was held off through the leaving thread's section and the switch (a hart the host stopped there looks the same; on one hart the path was measured at 69 us of instructions at most); the last return from a trap was from ");
            trap_said(s, l);
        }
        LateKind::Rearmed => {
            s.push_str("KERNEL suspected: never taken, re-armed over with interrupts off (or the host stopped the hart there); the last return from a trap was from ");
            trap_said(s, l);
        }
    }
}

/// Which trap `l.cause` (an `scause`) and `l.a7` name.
#[inline(never)]
fn trap_said(s: &mut String, l: &Late) {
    let _ = match (l.cause >> 63, l.cause & !(1 << 63)) {
        (0, 8) => write!(s, "system call {}", l.a7),
        (0, c) => write!(s, "exception {c}"),
        (_, 5) => write!(s, "a timer interrupt"),
        (_, c) => write!(s, "interrupt {c} (external or inter-hart)"),
    };
}

/// The record of hart `hart`'s interrupt that was `late_us` late, in words.
#[inline(never)]
pub fn late_line(hart: usize, late_us: u64) -> String {
    match find_late(hart, late_us) {
        Some(l) => describe(hart, &l),
        None => unmatched_line(hart, late_us),
    }
}

#[inline(never)]
fn find_late(hart: usize, late_us: u64) -> Option<Late> {
    LATE.try_get(hart)?.records().find(|l| l.late_us == late_us)
}

/// (The figure was not a timer interrupt's: a stop the hart's stamps showed, or an interrupt still not taken.)
#[inline(never)]
fn unmatched_line(hart: usize, late_us: u64) -> String {
    let Some(l) = LATE.try_get(hart).and_then(LateRing::latest) else {
        return alloc::format!(
            "late-irq: hart {hart}, no late interrupt kept (none {late_us} us late was taken: a stop its stamps showed, or not taken yet)"
        );
    };
    let mut s = describe(hart, &l);
    let ago = (crate::timer::ns_at(crate::timer::now()) / 1000).saturating_sub(l.at_us) / 1000;
    let _ = write!(
        s,
        " [the last late interrupt kept, {ago} ms ago; none is {late_us} us late]"
    );
    s
}

/// A timing test measures for the next `ns` nanoseconds (0: it has finished): every hart keeps a deadline at most 1 ms ahead meanwhile.
/// The other harts are told at once (a reschedule interrupt, whose handler re-arms through `thread::program_timer`): a hart that runs a
/// lone thread with nothing armed, or idles with nothing armed, would otherwise not re-arm until something else woke it. This hart
/// re-arms at its next switch or interrupt.
pub fn watch(ns: u64) {
    NO_HEARTBEAT.store(false, Ordering::Relaxed);
    watch_for(ns);
    if ns != 0 {
        crate::smp::kick_others();
    }
}

/// `watch` with no heartbeat, for a test of when a timer fires: a heartbeat would have every hart look at its CPU clocks each
/// millisecond and hide an alarm that the kernel armed late. Only the stamps of spinning threads (`ran`) are then evidence
/// beyond the interrupts that were armed anyway.
#[cfg(not(feature = "release"))]
pub fn witness(ns: u64) {
    NO_HEARTBEAT.store(true, Ordering::Relaxed);
    watch_for(ns);
}

fn watch_for(ns: u64) {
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
}

/// The event a hart arms (`thread::program_timer`): `ev`, or at most a heartbeat ahead while a test watches.
pub fn cap(ev: Option<u64>) -> Option<u64> {
    let until = WATCH_UNTIL.load(Ordering::Relaxed);
    if until == 0 || NO_HEARTBEAT.load(Ordering::Relaxed) {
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

/// An interrupt that fell due in a halt is the halt's only if it is taken this soon after it.
const HALT_SLACK_NS: u64 = 1_000_000;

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
    say(hart, late_us);
}

/// Print hart `hart`'s record of the interrupt `late_us` late (test kernels): a `##LATEIRQ` line, which the harness knows.
pub fn say(hart: usize, late_us: u64) {
    if cfg!(feature = "test-knobs") {
        let _ = writeln!(
            crate::console::Console,
            "##LATEIRQ {}",
            late_line(hart, late_us)
        );
    }
}
