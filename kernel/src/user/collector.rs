//! The collector (KSC6, OD297 layer 4, KERNEL-V1-SPEC 4.6 as amended on 2026-12-05, INVARIANTS SW1): a kernel thread that runs the reachability passes
//! that free objects nothing can reach (cycles of channel ends queued in each other's channels), so that **no system call and no process exit runs a pass**.
//!
//! * **The pass looks only at what is in flight** (OSP6, OD297 layer 3, OD324: `kcore::collect`): trial deletion over the objects whose every reference is in a
//!   queued message, so its cost is what is in flight, not what is live. Its state is [`PASS`], under its own lock.
//! * **Triggers only ask.** A call that finds the objects in flight past the threshold of the last pass (`Registry::collect_due`), a teardown whose drain no
//!   pass has begun after (`Registry::request_pass_after`), a creation short of room (`Registry::room_step`), the memory-pressure level at LOW or CRITICAL
//!   (`Registry::on_pressure`) and the refusal of one of the five calls that answer at once (`Registry::on_refusal`, SFU7, OD306) set the registry's `wanted` flag, in the section
//!   that made the decision, and wake the thread. The thread sleeps in `wait_deadline_private`, which looks at the flag under the big lock and, finding
//!   nothing, registers its sleep in that same section; every setter of the flag sets it under that lock and wakes after, so no request is lost between the look
//!   and the sleep (SCHED-SMP-SPEC 3.7; when the object domain leaves the big lock, `obj-split`, the thread moves to the prepare-first form); a request made while a pass runs stays until that pass has
//!   ended and a new one has begun (a pass that began before the request does not cover it).
//! * **One unit, one section, one preemption point** (KW1): the thread begins a pass or runs one slice of it (`UserState::collect_unit`; a slice is 256 slots
//!   or marked objects, one process table's 256 slots of roots, or a bounded part of what the freeing left owed), and passes `irq::window()` before the next.
//!   A pass never restarts: what the graph does meanwhile is marked by the barrier and what became garbage meanwhile is left for the next pass.
//! * **Its priority is a background one, and a caller that needs room lends its own.** The thread runs at [`COLLECTOR_PRIO`], below a default user thread
//!   (10): a pass over a large registry never delays a thread that has work, and one that is asked for by a threshold or a teardown happens when a hart has
//!   nothing better to do. A creating call that is short of room does not wait for it to be scheduled: each round it begins the pass if none runs, or runs one
//!   slice of the running one (`UserState::help_unit`), at **its own** priority, and is then made again by the kernel after a preemption point
//!   (`trap::room_restart`, the pattern of the fence's restart, OD284); it answers QUOTA or NO_MEMORY only when a pass that began after its shortage has ended
//!   and freed nothing. So a busy system cannot starve the collection that a refusal waits for (the work is lent to the waiter, as the fence lends its waiter's
//!   priority to a walker), and an idle one runs the passes that nothing waits for.
//! * **One lock of its own** ([`PASS`], class `Collector`): the thread takes the object lock once for each unit, as a system call does, and the collector's
//!   lock inside it; it holds neither across a unit.

use super::*;
use core::sync::atomic::{AtomicU64, Ordering};

/// The collector's base priority: below a default user thread (10), above the idle thread. The background passes (a threshold, a teardown's request) take what
/// the machine has to spare; a creation short of room does the work itself (`help_unit`), at its own priority.
pub const COLLECTOR_PRIO: kcore::sched::Prio = 8;

/// The priority the collector is lifted to while garbage has outrun the passes (`Registry::overdue`: the count is half as much again as the threshold the last pass left),
/// until a pass ends and the count is back under it: above every ordinary thread (the top of the normal range), below the real-time ones. A busy system cannot
/// starve the collection that bounds the garbage (the amendment to 4.6), and an idle or lightly loaded one never sees the lift (OD301).
pub const BOOST_PRIO: kcore::sched::Prio = kcore::sched::PRIO_NORMAL_MAX;

/// Is the thread lifted now?
static BOOSTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The marked objects, the slots or the roots one slice of a pass covers (the figure of the old 4.6: an implementation choice, not contract).
pub const SLICE_BUDGET: usize = 256;

/// The collector thread's id (0 before it is made).
static TID: AtomicU64 = AtomicU64::new(0);

/// The in-flight collector's state (OSP6, `kcore::collect::Pass`): its own lock, class `Collector` (after `OBJ0`, before `HT` and `OBJ`: a pass takes
/// objects under it), taken by the collector thread and by a creating call short of room (`help`), never on a hot path.
static PASS: klock::Spin<kcore::collect::Pass, crate::bkl::Machine> =
    klock::Spin::new(klock::Class::Collector, 0, kcore::collect::Pass::new());

/// `f` on the collector's state, under its lock (`Collector`); called inside the object domain's section (`OBJ0` is before it in the order).
pub(super) fn with_pass<R>(f: impl FnOnce(&mut kcore::collect::Pass) -> R) -> R {
    let mut g = PASS.lock();
    f(&mut g)
}

/// Passes begun, and slices run, by the collector thread and by creating calls that were short of room (`debug_stat` 320 to 323: the suite's check that no
/// call pays for a pass reads them), and the passes that ended (324).
static PASSES_BY_COLLECTOR: AtomicU64 = AtomicU64::new(0);
static SLICES_BY_COLLECTOR: AtomicU64 = AtomicU64::new(0);
static PASSES_BY_CALLERS: AtomicU64 = AtomicU64::new(0);
static SLICES_BY_CALLERS: AtomicU64 = AtomicU64::new(0);
static PASSES_ENDED: AtomicU64 = AtomicU64::new(0);
/// The instructions the collector thread retired in its units (`debug_stat` 328): the suite's cost rows take the thread's own work off a window it ran in, so that
/// a figure says what the call cost and not what the pass it asked for did (KSC6).
static INSTRET_BY_COLLECTOR: AtomicU64 = AtomicU64::new(0);
/// SFU7 (OD306): the refusals of the five calls that asked for a pass (`debug_stat` 329), the lifts of the thread to [`BOOST_PRIO`] (330) and the asks and lifts the
/// memory-pressure level made (331).
static REFUSAL_ASKS: AtomicU64 = AtomicU64::new(0);
static LIFTS: AtomicU64 = AtomicU64::new(0);
static PRESSURE_ASKS: AtomicU64 = AtomicU64::new(0);

/// Make the collector thread (boot, once the scheduler runs and before the first user thread: it is a kernel thread that lives as long as the kernel, so it is part
/// of the threads' baseline the end-of-suite check compares with).
pub fn start() {
    if TID.load(Ordering::Acquire) != 0 {
        return;
    }
    let tid = thread::spawn_boot(
        kcore::kwindow::BootKthread::Collector,
        "collector",
        COLLECTOR_PRIO,
        main,
        0,
    );
    TID.store(tid, Ordering::Release);
}

/// Wake the collector: a pass is asked for (the registry's `wanted` flag was set in the section that decided so; this only wakes the thread, which looks at the
/// flag under the object lock before it sleeps again, so a wake that arrives before it has gone to sleep is not lost).
pub fn kick() {
    let tid = TID.load(Ordering::Acquire);
    if tid != 0 {
        super::wake::wake_id(tid);
    }
}

/// Lift the thread to [`BOOST_PRIO`] when garbage has outrun the passes (`urgent`, read by the caller). **Called in the section that read it** (the flag and the
/// priority change are one step against the collector's own lowering, which is made in its sections: two harts cannot leave the flag and the priority apart).
pub fn lift_in_section(urgent: bool) {
    let tid = TID.load(Ordering::Acquire);
    if tid != 0 && urgent && !BOOSTED.swap(true, Ordering::AcqRel) {
        LIFTS.fetch_add(1, Ordering::Relaxed);
        thread::set_priority(tid, BOOST_PRIO);
    }
}

/// The collector's triggers, **in the section of the call or the commit that saw them** (the registry's flag is set and the thread lifted there; the caller wakes it
/// after the section when this says so: no wait, no pass, no slice and no other lock). Three, all of which only ask:
/// * the objects in flight past the threshold of the last pass (OSP6, OD324: `Registry::trigger_count`), for every call of the full path, lifting when it is
///   half as much again (`overdue`);
/// * the memory-pressure level (SFU7, OD306), whatever the call: LOW asks, CRITICAL asks and lifts (`Registry::on_pressure`; the level is memd's, `ledger::PRESSURE`);
/// * the refusal of one of the five calls that answer QUOTA or NO_MEMORY at once (`status`: the answer's, if it was one; `ksys::ask_on_refusal`): asks and lifts.
///   The last two ask only when an event came after the latest pass began (`Registry::garbage_possible`): there is something a pass could free.
pub(super) fn triggers(
    s: &mut UserState,
    n: usize,
    creating: bool,
    status: Option<abi::status::Status>,
) -> bool {
    let mut wake = false;
    let mut lift = false;
    // (OSP6: the trigger counts the objects in flight, which any call that moves handles changes (a write, a call, a read, a close that destroys a
    // channel), so every call of the full path looks; a hot write past it comes here (`Full::Collect`). Under KSC6's live trigger, the negative
    // control, only the creating calls did)
    if creating || !kcore::object::LIVE_TRIGGER {
        wake |= s.objs().collect_due();
        lift |= s.objs().overdue();
    }
    let level = crate::ledger::PRESSURE.level();
    if level != kcore::pressure::Level::Normal {
        let ask = s.objs().on_pressure(level);
        if ask.wake || ask.lift {
            PRESSURE_ASKS.fetch_add(1, Ordering::Relaxed);
        }
        wake |= ask.wake;
        lift |= ask.lift;
    }
    let ask = ksys::ask_on_refusal(&mut s.objs(), n, status);
    if ask.wake || ask.lift {
        REFUSAL_ASKS.fetch_add(1, Ordering::Relaxed);
    }
    wake |= ask.wake;
    lift |= ask.lift;
    // (lifted here, in the section that read it)
    lift_in_section(lift);
    wake
}

/// The memory-pressure level moved (the end of the section that sees the change brings the pressure objects to it, T320): the same trigger, once per change.
/// Returns whether the caller wakes the collector (after the section).
pub(super) fn level_moved_objs(objs: &mut ipc::Kobjs, level: kcore::pressure::Level) -> bool {
    let ask = objs.on_pressure(level);
    if ask.wake || ask.lift {
        PRESSURE_ASKS.fetch_add(1, Ordering::Relaxed);
    }
    lift_in_section(ask.lift);
    ask.wake
}

/// The refusal trigger for the calls that run in a section of their own (`process_create`, `thread_spawn` and the blocks of a LARGE `vmo_create`: not `dispatch`'s):
/// called in that section with the status it is answering. Returns whether the caller wakes the collector after it.
pub(super) fn refused_in_section(
    s: &mut UserState,
    n: usize,
    status: Option<abi::status::Status>,
) -> bool {
    triggers(s, n, false, status)
}

/// Is a pass running or asked for? (The end-of-suite checks and the suite's waits.)
///
/// Also true while a destruction's references are owed on a dying list (the collector's own, one a creating call's round is paying, or any call's in its
/// section): nothing is idle while a shell is outstanding, and one that no list will ever pay keeps it true (the leak oracle: the checks after it time out and
/// name it). ORG1, review finding 3.
pub fn busy() -> bool {
    locked_state(|s| {
        s.objs().sweep_active() || s.objs().pass_wanted() || s.reg.dying_owed() != (0, 0)
    })
}

/// The slices of dying lists the collector and creating calls' rounds paid (`debug_stat` 334), on this hart.
fn off_path(slices: u64) {
    crate::irq::off(|| {
        crate::percpu::this()
            .slices_off_path
            .fetch_add(slices, Ordering::Relaxed)
    });
}

/// Count one unit of work done by the collector (`by_caller` false) or by a creating call's round.
fn count(unit: ksys::Unit, by_caller: bool) {
    let (passes, slices) = if by_caller {
        (&PASSES_BY_CALLERS, &SLICES_BY_CALLERS)
    } else {
        (&PASSES_BY_COLLECTOR, &SLICES_BY_COLLECTOR)
    };
    match unit {
        ksys::Unit::Began => {
            passes.fetch_add(1, Ordering::Relaxed);
        }
        ksys::Unit::Slice(step) => {
            slices.fetch_add(1, Ordering::Relaxed);
            if matches!(step, kcore::object::SweepStep::Done(_)) {
                PASSES_ENDED.fetch_add(1, Ordering::Relaxed);
            }
        }
        ksys::Unit::Release | ksys::Unit::Idle => {}
    }
}

/// The thread: sleep until a pass runs or is asked for, then do one unit, clean up what it destroyed and pass a preemption point.
fn main(_: usize) {
    loop {
        // (the look and the registration of the sleep are one step against any waker: `wait_deadline_private` prepares to block first, then looks)
        thread::wait_deadline_private(
            || with_state(|s| s.objs().sweep_active() || s.objs().pass_wanted()),
            u64::MAX,
        );
        let before = crate::arch::instret();
        // (the lift ends when the pass it was asked for has ended and nothing asks again, the count is under the mark and the level is not CRITICAL (`Registry::lift_wanted`):
        // it is lowered in the section that read that)
        let unit = locked_state(|s| {
            let unit = with_pass(|p| s.collect_unit(p, SLICE_BUDGET));
            if !s.objs().lift_wanted(crate::ledger::PRESSURE.level())
                && BOOSTED.swap(false, Ordering::AcqRel)
            {
                thread::set_priority(thread::current(), COLLECTOR_PRIO);
            }
            unit
        });
        INSTRET_BY_COLLECTOR.fetch_add(
            crate::arch::instret().wrapping_sub(before),
            Ordering::Relaxed,
        );
        count(unit, false);
        // (ORG1: what the unit destroyed is on the collector's own dying list: its references paid in slices, the cleanups (the pages of a VMO, a process whose
        // last handle was in a cycle) done with no lock held, the reaps of the peers it closed; the answer the observers gave is taken at the end of the section,
        // `bkl::unlock`)
        off_path(super::wake::pay_dying());
        notify();
        // (KW1: a preemption point between two units)
        irq::window();
    }
}

/// One round of a creating call that is short of room (`trap::room_restart`): begin the pass if none runs, or run one slice of it, in a section of its own.
/// (the registry's `room_step`, asked in the section that refused the call, decides when the call answers).
pub fn help() {
    let unit = locked_state(|s| with_pass(|p| s.help_unit(p, SLICE_BUDGET)));
    count(unit, true);
    // (ORG1: what the round destroyed is on this thread's list: paid here, by the caller whose round it was)
    off_path(super::wake::pay_dying());
    // (the collector is asked as well: on another hart it runs the pass beside the call)
    kick();
}

/// A per-hart counter summed over every started hart (no lock: plain words written by their own hart).
fn sum_harts(f: impl Fn(&crate::percpu::PerHart) -> u64) -> u64 {
    (0..crate::percpu::count()).fold(0u64, |a, i| a.wrapping_add(f(crate::percpu::hart(i))))
}

/// `debug_stat` 320 to 326, 328 to 331 and 333, 334, 366 and 367: the passes begun by the collector (320) and by creating calls (321), the slices run by each (322, 323), the passes
/// that ended (324), the live objects (325), the references the dying lists owe (326: pushed minus paid, the leak oracle with 366) and the shells outstanding (366), and
/// whether a pass runs or is asked for (367). `None` for any other selector.
#[inline(never)]
pub fn stat(s: &UserState, which: u64) -> Option<u64> {
    Some(match which {
        320 => PASSES_BY_COLLECTOR.load(Ordering::Relaxed),
        321 => PASSES_BY_CALLERS.load(Ordering::Relaxed),
        322 => SLICES_BY_COLLECTOR.load(Ordering::Relaxed),
        323 => SLICES_BY_CALLERS.load(Ordering::Relaxed),
        324 => PASSES_ENDED.load(Ordering::Relaxed),
        325 => s.reg.live() as u64,
        // 326: the references the destructions begun have put on dying lists and no one has paid yet (ORG1: pushed minus paid; read with no lock, so it may be
        // torn by one step while calls run, and is 0 at rest); 366: the shells outstanding (a destroyed body kept in its slot until its references are paid and its
        // cleanup handed out: out of 325, the meter and the ledger, so only this shows one that no list holds any more); 367: 1 while a pass runs or is asked for
        326 => s.reg.dying_owed().0,
        366 => s.reg.dying_owed().1,
        367 => u64::from(s.reg.sweep_active() || s.reg.pass_wanted()),
        328 => INSTRET_BY_COLLECTOR.load(Ordering::Relaxed),
        329 => REFUSAL_ASKS.load(Ordering::Relaxed),
        330 => LIFTS.load(Ordering::Relaxed),
        331 => PRESSURE_ASKS.load(Ordering::Relaxed),
        // 333 and 334: the slices of owed references paid since boot by anyone, and the part of them paid by the collector and creating calls' rounds (the rest are
        // the loops of `handle_close`, exits and teardowns)
        333 => sum_harts(|h| h.slices_paid.load(Ordering::Relaxed)),
        334 => sum_harts(|h| h.slices_off_path.load(Ordering::Relaxed)),
        _ => return None,
    })
}
