//! The pause detector's rule (T284): how a timing test tells a pause of the host from a delay of the kernel.
//!
//! A bound on host time fails when the host does not run an emulated hart: QEMU's `time` counter follows the host clock, so a
//! hart that was not run for 20 ms finds its timer interrupt 20 ms late, and a wake it should have made is that late too. The kernel
//! can see this happen: every hart programs its own one-shot timer (Sstc `stimecmp`), and when the interrupt is taken the
//! difference between the `time` counter and the value programmed is how late the hart took it. An interrupt late by more than a
//! test's own bound is a **pause**: the host did not run the hart, or the hart ran with interrupts off for that long.
//!
//! Each hart keeps the pauses it saw in a small ring ([`HartRing`]), written only by that hart with interrupts off and read by any;
//! one slot is one word ([`pack`]), so a reader never sees half a sample. A test measures in **windows** (one sleep of a latency
//! probe, say): a window that a pause overlaps ([`covers`]) says nothing about the kernel and is taken again, and [`Resampler`]
//! decides, window by window, whether to keep a sample, take it again, or give up: three covered windows in a row are a failure (a
//! host that never runs the hart is still a failure, and so is a kernel that holds interrupts off at every wake), and a window with
//! no pause is judged by the test's bound as before.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Samples kept per hart: the newest win.
pub const RING: usize = 128;
/// Latenesses below this (microseconds) are not kept: they are the emulator's ordinary jitter, far below any test's bound, and
/// keeping them would push the pauses out of the ring.
pub const FLOOR_US: u64 = 200;
/// How many covered windows in a row make a test fail ([`Resampler`]).
pub const MAX_COVERED_IN_A_ROW: u32 = 3;

const LATE_BITS: u32 = 24;
const LATE_MAX: u64 = (1 << LATE_BITS) - 1;
const ARRIVAL_MAX: u64 = (1 << (64 - LATE_BITS)) - 1;

/// One sample as one word: when the interrupt was taken (microseconds since boot, 40 bits: about 12 days) and how late
/// (microseconds, 24 bits: about 16 s; longer saturates). 0 is the empty slot (no interrupt is taken at time 0 and 0 late).
pub fn pack(arrival_us: u64, late_us: u64) -> u64 {
    (arrival_us.min(ARRIVAL_MAX) << LATE_BITS) | late_us.min(LATE_MAX)
}

/// The inverse of [`pack`]: (arrival, late), microseconds.
pub fn unpack(word: u64) -> (u64, u64) {
    (word >> LATE_BITS, word & LATE_MAX)
}

/// Whether a timer interrupt taken at `arrival_us`, `late_us` late, overlaps the window `[start_us, end_us]`: the hart was not
/// taking its interrupt from `arrival - late` to `arrival`, and that span meets the window.
pub fn covers(arrival_us: u64, late_us: u64, start_us: u64, end_us: u64) -> bool {
    arrival_us >= start_us && arrival_us.saturating_sub(late_us) <= end_us
}

/// One hart's pauses. One writer (the hart, in its timer interrupt, interrupts off); readers on any hart.
pub struct HartRing {
    slots: [AtomicU64; RING],
    next: AtomicUsize,
}

impl HartRing {
    #[allow(clippy::large_stack_frames)] // KT13: a const fn that builds a static at compile time; no run-time frame
    #[allow(clippy::new_without_default)] // (no `Default`: a ring is a kilobyte, built at compile time in a static, never on a stack: KT13)
    pub const fn new() -> HartRing {
        HartRing {
            slots: [const { AtomicU64::new(0) }; RING],
            next: AtomicUsize::new(0),
        }
    }

    /// Record a timer interrupt taken at `arrival_us`, `late_us` late: kept when it is at least [`FLOOR_US`] late. Only the owning
    /// hart calls this.
    pub fn record(&self, arrival_us: u64, late_us: u64) {
        if late_us < FLOOR_US {
            return;
        }
        let i = self.next.load(Ordering::Relaxed) % RING;
        if let Some(slot) = self.slots.get(i) {
            slot.store(pack(arrival_us, late_us), Ordering::Release);
        }
        self.next.store(i.wrapping_add(1) % RING, Ordering::Release);
    }

    /// How long (microseconds) the kept samples at least `min_late_us` late say the hart was not taking its interrupt inside
    /// `[start_us, end_us]`: the sum of each sample's span `[arrival - late, arrival]` clipped to the window.
    pub fn paused_in(&self, start_us: u64, end_us: u64, min_late_us: u64) -> u64 {
        self.slots
            .iter()
            .map(|s| s.load(Ordering::Acquire))
            .filter(|&w| w != 0)
            .map(unpack)
            .filter(|&(_, late)| late >= min_late_us)
            .map(|(at, late)| overlap(at.saturating_sub(late), at, start_us, end_us))
            .fold(0u64, u64::saturating_add)
    }

    /// The largest lateness (microseconds) of a kept sample that overlaps `[start_us, end_us]`, or 0.
    pub fn worst_in(&self, start_us: u64, end_us: u64) -> u64 {
        self.slots
            .iter()
            .map(|s| s.load(Ordering::Acquire))
            .filter(|&w| w != 0)
            .map(unpack)
            .filter(|&(at, late)| covers(at, late, start_us, end_us))
            .map(|(_, late)| late)
            .max()
            .unwrap_or(0)
    }
}

/// A hart writes `new` to `stimecmp` at counter value `now` (all in counter cycles; `u64::MAX`: nothing armed), and `old` was what it
/// had armed and not yet taken. Returns (when the interrupt it now waits for is due, how long the old one is overdue if this write
/// cancels it). A future value is due then. A value already past raises the interrupt at once, so the hardware is late only from
/// `now`, the moment it was written; but if the old interrupt was already due and is still pending, it has been due since `old`, and
/// a re-arm must not hide that (a hart back from a pause re-arms the deadline it missed before it takes the interrupt). A write that
/// moves a due interrupt into the future, or turns it off, cancels it: the hart never took it, and it is overdue by `now - old` (the
/// pause detector keeps that as a sample, like an interrupt taken that late).
pub fn rearm(old: u64, new: u64, now: u64) -> (u64, u64) {
    let pending = old != u64::MAX && old <= now;
    if new == u64::MAX || new > now {
        (new, if pending { now.saturating_sub(old) } else { 0 })
    } else if pending {
        (old, 0)
    } else {
        (now, 0)
    }
}

/// The worst pause over several harts' rings in a window: (hart, lateness in microseconds), or None when no kept sample overlaps it.
pub fn worst_of<'a>(
    rings: impl IntoIterator<Item = &'a HartRing>,
    start_us: u64,
    end_us: u64,
) -> Option<(usize, u64)> {
    rings
        .into_iter()
        .enumerate()
        .map(|(h, r)| (h, r.worst_in(start_us, end_us)))
        .filter(|&(_, late)| late > 0)
        .max_by_key(|&(_, late)| late)
}

/// The pause time of several harts' rings inside a window, summed (microseconds), counting only samples at least `min_late_us` late
/// (an emulator's ordinary lateness of a few hundred microseconds is a hart that ran, not one that was stopped): what a test that
/// bills by the clock must allow for, since a hart that was not run was still charged to the thread it was running.
pub fn paused_total<'a>(
    rings: impl IntoIterator<Item = &'a HartRing>,
    start_us: u64,
    end_us: u64,
    min_late_us: u64,
) -> u64 {
    rings
        .into_iter()
        .map(|r| r.paused_in(start_us, end_us, min_late_us))
        .fold(0u64, u64::saturating_add)
}

/// Whether a pause covers a window, as a timing test judges it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cover {
    /// No hart took an interrupt more than the bound late inside the window.
    None,
    /// Only one hart of several did (hart, microseconds late), and it was not shown to have been stopped ([`covering_witnessed`]): a
    /// hart that ran with interrupts off for that long looks the same, so it does not excuse the window (a failure message names it, so a single-vCPU stall of the host is still diagnosable).
    OneHart { hart: usize, late_us: u64 },
    /// The host did not run it (at least two harts were that late inside the window, or the only hart of a one-hart machine, or one
    /// hart was shown to have executed nothing for that long): the worst (hart, microseconds). The window says nothing about the kernel.
    Pause { hart: usize, late_us: u64 },
}

/// Judge a window against `bound_us`: a pause covers it only when it is seen on two harts (one, on a one-hart machine). A pause of
/// the host stops every vCPU at once (the injector stops the whole process); a kernel that holds interrupts off, waits for a lock in
/// the timer handler, or delays a wake, does it on one hart, so the rule cannot excuse it on a machine of several harts.
pub fn covering<'a>(
    rings: impl IntoIterator<Item = &'a HartRing>,
    start_us: u64,
    end_us: u64,
    bound_us: u64,
) -> Cover {
    covering_with(rings, &[], start_us, end_us, bound_us)
}

/// [`covering`], also counting the harts that are late **now**: `overdue[h]` is how long (microseconds) hart `h` has had an interrupt
/// due and not taken at the moment the window is judged (0: none; a missing entry is 0). Such a hart has not run since its interrupt
/// fell due (or has run with interrupts off), and a ring cannot show it until the hart takes the interrupt, which a test that judges
/// its window at once would never see (T287: a window ended with two harts still stopped by the host, their sleepers' wakes overdue,
/// and the pause was not seen). The window ends at the moment of judging, so an overdue span always meets it.
pub fn covering_with<'a>(
    rings: impl IntoIterator<Item = &'a HartRing>,
    overdue: &[u64],
    start_us: u64,
    end_us: u64,
    bound_us: u64,
) -> Cover {
    let mut harts = 0usize;
    let mut late: alloc::vec::Vec<(usize, u64)> = rings
        .into_iter()
        .enumerate()
        .map(|(h, r)| {
            harts = h.saturating_add(1);
            let now = overdue.get(h).copied().unwrap_or(0);
            (h, r.worst_in(start_us, end_us).max(now))
        })
        .filter(|&(_, l)| l > bound_us)
        .collect();
    late.sort_unstable_by_key(|&(_, l)| core::cmp::Reverse(l));
    let need = if harts >= 2 { 2 } else { 1 };
    match late.first() {
        None => Cover::None,
        Some(&(hart, late_us)) if late.len() >= need => Cover::Pause { hart, late_us },
        Some(&(hart, late_us)) => Cover::OneHart { hart, late_us },
    }
}

/// How long (counter cycles) an interrupt taken at `now` shows its hart to have executed nothing, or 0: a thread spinning on the
/// hart stamped `stamp_at` when `stamp_irqs` interrupts had been taken, and this is the `irqs`th. It must be the first since the
/// stamp: the kernel runs on a spinning thread's hart only by an interrupt, so none of its code ran in between, and a thread that
/// spins stamps again within microseconds, so what lies between is time the hart was not run. A thread pinned to its hart, which
/// never blocks while it stamps, is meant.
pub fn stopped_for(stamp_at: u64, stamp_irqs: u64, irqs: u64, now: u64) -> u64 {
    if irqs == stamp_irqs.wrapping_add(1) {
        now.saturating_sub(stamp_at)
    } else {
        0
    }
}

/// [`covering_with`], with the harts shown not to have run ([`stopped_for`], kept in `stopped`): such a stop is a pause of the
/// host on one hart alone too (the host runs each emulated hart on its own thread, and can leave one of them off its CPUs).
pub fn covering_witnessed<'a>(
    rings: impl IntoIterator<Item = &'a HartRing>,
    overdue: &[u64],
    stopped: impl IntoIterator<Item = &'a HartRing>,
    start_us: u64,
    end_us: u64,
    bound_us: u64,
) -> Cover {
    let seen = covering_with(rings, overdue, start_us, end_us, bound_us);
    if matches!(seen, Cover::Pause { .. }) {
        return seen;
    }
    match worst_of(stopped, start_us, end_us) {
        Some((hart, late_us)) if late_us > bound_us => Cover::Pause { hart, late_us },
        _ => seen,
    }
}

/// The length of `[a0, a1]` inside `[b0, b1]` (0 when they do not meet).
pub fn overlap(a0: u64, a1: u64, b0: u64, b1: u64) -> u64 {
    a1.min(b1).saturating_sub(a0.max(b0))
}

/// What `debug_stat` 216 answers: 0 for no pause, else `(hart << 48) | late_us` (the lateness saturates at 48 bits).
pub fn encode(found: Option<(usize, u64)>) -> u64 {
    match found {
        None => 0,
        Some((h, late)) => ((h as u64 & 0xffff) << 48) | late.clamp(1, (1 << 48) - 1),
    }
}

/// The inverse of [`encode`].
pub fn decode(word: u64) -> Option<(usize, u64)> {
    (word != 0).then_some(((word >> 48) as usize, word & ((1 << 48) - 1)))
}

/// What to do with one window of a timing test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// No pause covered it: the sample counts, judged by the test's bound.
    Keep,
    /// A pause of the host covered it (hart, microseconds late): take the window again.
    Retake { hart: usize, late_us: u64 },
    /// [`MAX_COVERED_IN_A_ROW`] windows in a row were covered: the test fails (the last pause: hart, microseconds).
    GiveUp { hart: usize, late_us: u64 },
}

/// The re-sampling rule, one window at a time: a window covered by a pause later than the test's own bound is taken again, at most
/// [`MAX_COVERED_IN_A_ROW`] in a row; a kept window starts the count again.
#[derive(Clone, Copy, Debug, Default)]
pub struct Resampler {
    in_a_row: u32,
    /// Windows taken again so far.
    pub retaken: u32,
    /// The largest pause that made a window be taken again: (hart, microseconds).
    pub worst: Option<(usize, u64)>,
}

impl Resampler {
    pub const fn new() -> Resampler {
        Resampler {
            in_a_row: 0,
            retaken: 0,
            worst: None,
        }
    }

    /// Judge a window: `pause` is the worst pause that overlapped it ([`worst_of`]), `bound_us` the test's own bound. Only a pause
    /// later than the bound covers a window: a smaller one could not have failed it on its own.
    pub fn judge(&mut self, pause: Option<(usize, u64)>, bound_us: u64) -> Verdict {
        match pause {
            Some((hart, late_us)) if late_us > bound_us => {
                self.in_a_row = self.in_a_row.saturating_add(1);
                if self.worst.is_none_or(|(_, w)| late_us > w) {
                    self.worst = Some((hart, late_us));
                }
                if self.in_a_row >= MAX_COVERED_IN_A_ROW {
                    Verdict::GiveUp { hart, late_us }
                } else {
                    self.retaken = self.retaken.saturating_add(1);
                    Verdict::Retake { hart, late_us }
                }
            }
            _ => {
                self.in_a_row = 0;
                Verdict::Keep
            }
        }
    }
}

/// The value of `hoststall=<ms>:<period ms>` on the kernel line (the harness adds it when `OS_HOST_STALL` is set): (ms, period), or
/// None for anything else (both whole numbers, both positive).
pub fn parse_stall_arg(value: &str) -> Option<(u64, u64)> {
    let (ms, period) = value.split_once(':')?;
    let (ms, period) = (ms.parse::<u64>().ok()?, period.parse::<u64>().ok()?);
    (ms > 0 && period > 0).then_some((ms, period))
}

/// What a late timer interrupt found (`counter` cycles for the times): enough to say what kept the hart from taking it.
#[derive(Clone, Copy, Default)] // (no `Debug`: its frame is over the budget)
pub struct LateFacts {
    /// When the interrupt fell due.
    pub due: u64,
    /// The pc the interrupt was taken at.
    pub pc: u64,
    /// It was taken from user mode.
    pub user: bool,
    /// When the interrupt was taken.
    pub taken: u64,
    /// How long after a halt's end an interrupt that fell due in it may be taken and still be the halt's.
    pub slack: u64,
    /// The pc the hart's last return from a trap went to, when it was, and when that trap began (0: a thread's first entry).
    pub resume_pc: u64,
    pub resume_at: u64,
    pub resume_in: u64,
    /// The last halt of the idle loop (`wfi` or the firmware's suspend): when it began and ended.
    pub halt_in: u64,
    pub halt_out: u64,
    /// The instruction before `pc` in kernel code (0 from user mode, or not read).
    pub before: u32,
}

/// What held the interrupt up, as far as the hart's own records say.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LateKind {
    /// It fell due while the hart was halted: nothing held it, the hart was not run.
    Halted,
    /// It fell due inside a trap handler (interrupts off) and was taken at the first instruction after the return.
    TrapExit,
    /// It was taken at the instruction that turns interrupts on again: the section before it held them off.
    SectionEnd,
    /// It was taken just after a call into the firmware.
    Firmware,
    /// It was taken in the middle of ordinary code with interrupts on: the host did not run the hart.
    Running,
    /// It was never taken: the hart, interrupts off, programmed a new deadline over one already long past.
    Rearmed,
    /// It was already due when the last trap began, and was taken where that trap returned to: that trap's handler, or an earlier
    /// trap or section, held it.
    HeldBefore,
}

/// `wfi`/`ecall` are compared whole; `csrrsi` on `sstatus` with the `SIE` bit is how the kernel turns interrupts on (`irq::enable`).
const ECALL: u32 = 0x0000_0073;

/// Does `insn` set `sstatus.SIE` (`csrrsi rd, sstatus, imm` with bit 1 of the immediate)?
pub const fn sets_sie(insn: u32) -> bool {
    insn & 0x7f == 0x73 && (insn >> 12) & 7 == 6 && insn >> 20 == 0x100 && (insn >> 16) & 1 == 1
}

/// The rule. A halt comes first (the interrupt that ends it is taken at the instruction that turns interrupts on, after it), but
/// only if it was taken soon after: the idle loop's own work after the halt is the kernel's. Then an interrupt already due when the
/// hart last returned from a trap, taken where it returned to: the trap's handler if it fell due inside it, else that handler or
/// what came before it (the section that ends there, or an earlier trap: another interrupt was taken first). Never called the
/// host's: nothing shows that the kernel had let the interrupt in since it fell due.
pub fn late_kind(f: &LateFacts) -> LateKind {
    if f.due >= f.halt_in && f.due <= f.halt_out && f.taken.saturating_sub(f.halt_out) <= f.slack {
        LateKind::Halted
    } else if f.pc == f.resume_pc && f.due <= f.resume_at {
        if f.due >= f.resume_in {
            LateKind::TrapExit
        } else if !f.user && sets_sie(f.before) {
            LateKind::SectionEnd
        } else {
            LateKind::HeldBefore
        }
    } else if !f.user && sets_sie(f.before) {
        LateKind::SectionEnd
    } else if !f.user && f.before == ECALL {
        LateKind::Firmware
    } else {
        LateKind::Running
    }
}

/// The late interrupts a hart keeps.
pub const LATE_RECORDS: usize = 8;

/// One late timer interrupt.
#[derive(Clone, Copy)]
pub struct Late {
    /// When it was taken (microseconds, the clock of the harts' other samples).
    pub at_us: u64,
    pub late_us: u64,
    pub pc: u64,
    pub ra: u64,
    pub thread: u64,
    pub user: bool,
    pub kind: LateKind,
    /// The last trap's `scause` and `a7` (for [`LateKind::TrapExit`]).
    pub cause: u64,
    pub a7: u64,
    /// The thread the hart switched from after the interrupt fell due, plus one (0: it did not switch).
    pub from: u64,
}

#[derive(Default)]
struct LateSlot([AtomicU64; 9]);

/// One hart's last [`LATE_RECORDS`] late timer interrupts. One writer (the hart, interrupts off); a reader on another hart may see a
/// record half replaced (a diagnostic, read after the window it describes).
pub struct LateRing {
    slots: [LateSlot; LATE_RECORDS],
    next: AtomicUsize,
}

impl LateRing {
    #[allow(clippy::large_stack_frames)] // KT13: a const fn that builds a static at compile time; no run-time frame
    #[allow(clippy::new_without_default)] // (as `HartRing`)
    pub const fn new() -> LateRing {
        LateRing {
            slots: [const { LateSlot([const { AtomicU64::new(0) }; 9]) }; LATE_RECORDS],
            next: AtomicUsize::new(0),
        }
    }

    pub fn record(&self, l: &Late) {
        let i = self.next.load(Ordering::Relaxed) % LATE_RECORDS;
        if let Some(LateSlot(s)) = self.slots.get(i) {
            let flags = l.kind as u64 | u64::from(l.user) << 8;
            let words = [
                l.late_us, l.pc, l.ra, l.thread, flags, l.cause, l.a7, l.at_us, l.from,
            ];
            for (slot, v) in s.iter().zip(words) {
                slot.store(v, Ordering::Release);
            }
        }
        self.next
            .store(i.wrapping_add(1) % LATE_RECORDS, Ordering::Release);
    }

    /// The kept records, in no order.
    pub fn records(&self) -> impl Iterator<Item = Late> + '_ {
        self.slots.iter().filter_map(Self::read)
    }

    /// The last record made.
    pub fn latest(&self) -> Option<Late> {
        let next = self.next.load(Ordering::Acquire);
        let i = next.wrapping_add(LATE_RECORDS - 1) % LATE_RECORDS;
        self.slots.get(i).and_then(Self::read)
    }

    fn read(LateSlot(s): &LateSlot) -> Option<Late> {
        let [late_us, pc, ra, thread, flags, cause, a7, at_us, from] =
            core::array::from_fn(|i| s.get(i).map_or(0, |v| v.load(Ordering::Acquire)));
        let kind = match flags & 0xff {
            0 => LateKind::Halted,
            1 => LateKind::TrapExit,
            2 => LateKind::SectionEnd,
            3 => LateKind::Firmware,
            5 => LateKind::Rearmed,
            6 => LateKind::HeldBefore,
            _ => LateKind::Running,
        };
        (late_us != 0).then_some(Late {
            at_us,
            late_us,
            pc,
            ra,
            thread,
            user: flags >> 8 & 1 != 0,
            kind,
            cause,
            a7,
            from,
        })
    }
}
