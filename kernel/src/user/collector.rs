//! The collector (KSC6, OD297 layer 4, KERNEL-V1-SPEC 4.6 as amended on 2026-12-05, INVARIANTS SW1): a kernel thread that runs the reachability passes
//! that free objects nothing can reach (cycles of channel ends queued in each other's channels), so that **no system call and no process exit runs a pass**.
//!
//! * **The pass looks only at what is in flight** (OSP6, OD297 layer 3, OD324: `kcore::collect`): trial deletion over the objects whose every reference is in a
//!   queued message, so its cost is what is in flight, not what is live. Its state is [`PASS`], under its own lock.
//! * **Triggers only ask, by atomics** (ORG3). A call that finds the objects in flight past the threshold of the last pass (`Shared::collect_due`), a teardown whose
//!   drain no pass has begun after (`Shared::request_pass_after`), a creation short of room (`Shared::room_step`), the memory-pressure level at LOW or CRITICAL
//!   (`Shared::on_pressure`) and the refusal of one of the five calls that answer at once (`Shared::on_refusal`, SFU7, OD306) store the registry's `wanted` flag (one
//!   swap: `kcore::collect::Words`) and wake the thread after their locks; none of them takes a lock of the object domain or the collector's. The thread sleeps in
//!   `thread::wait_prepared` (the plan's one prepare-first sleep, pair P12): it prepares to block, **then** reads the flag, the phase and the pressure level (atomics),
//!   and sleeps only if none says there is work, so a request made after the reads finds it prepared and the sleep returns at once; a request made while a pass
//!   runs stays until that pass has ended and a new one has begun (a pass that began before the request does not cover it).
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
//! * **One lock of its own** ([`COLLECTOR`], class `Collector`, exception 2 of OD316): the pass's, the whole-graph sweep's and the thread's priority state. A unit
//!   takes it alone: the pass runs over the registry's shared part (`kcore::object::Cx`), the thread's own dying list and an answer of its own; the wakes the answer collected are made after the lock. Calls never take it except a creating call short of room (`help`, one unit on that call's
//!   thread). The kernel's own handle table is read by the sweep's roots in a step of its own.
//! * **The lift is asked by atomics and applied by the thread** (P11): a refusal or CRITICAL memory adds to the registry's count of lifts asked
//!   (`Words::ask_lift`); the collector thread, at the start and the end of each unit, decides its own lift from `Shared::lift_wanted` ([`LIFTED`]). A helper (a
//!   creating call's round) never sets a priority.
//! * **A busy system cannot starve it** (KERNEL-V1-SPEC 4.6 item 4, ODV1's rule: [`starve_deadline`], [`tick`]): work waiting for the thread (a kick, a unit begun or
//!   more ready after one) is stamped ([`SINCE`]); the timer is armed for the moment it will have waited [`STARVE_NS`] (`thread::program_timer`) and the tick that finds
//!   it past lifts the thread to [`BOOST_PRIO`] ([`STARVED`]) until a unit ends with nothing ready. The priority is a function of the two flags
//!   ([`apply_priority`]: set until neither moved since), written by whichever of the thread and the tick moved last, so neither a late raise nor a late lowering is
//!   left behind. Suite: `collector_is_not_starved`, negative controls `fault-collector-no-boost` and `fault-collector-no-tick-arm`.
//! * **The pressure objects follow the level here** (T320, ORG3): a call's end that sees the level move only kicks the thread, which brings the objects up to
//!   date (`ipc::sync_pressure_view`: one walker) and asks for a pass if the level calls for one, then notes the level shown.

use super::*;
use core::sync::atomic::{AtomicU64, Ordering};
use kcore::collect::Role;

/// The collector's base priority: below a default user thread (10), above the idle thread. The background passes (a threshold, a teardown's request) take what
/// the machine has to spare; a creation short of room does the work itself (`help_unit`), at its own priority.
pub const COLLECTOR_PRIO: kcore::sched::Prio = 8;

/// The priority the collector is lifted to while garbage has outrun the passes (`Shared::overdue`: the count is half as much again as the threshold the last pass left),
/// until a pass ends and the count is back under it: above every ordinary thread (the top of the normal range), below the real-time ones. A busy system cannot
/// starve the collection that bounds the garbage (the amendment to 4.6), and an idle or lightly loaded one never sees the lift (OD301).
pub const BOOST_PRIO: kcore::sched::Prio = kcore::sched::PRIO_NORMAL_MAX;

/// The marked objects, the slots or the roots one slice of a pass covers (the figure of the old 4.6: an implementation choice, not contract).
pub const SLICE_BUDGET: usize = 256;

/// The collector thread's id (0 before it is made).
static TID: AtomicU64 = AtomicU64::new(0);

/// How long the collector may have work waiting before the timer tick lifts it over the ordinary threads (KERNEL-V1-SPEC 4.6 item 4: a busy system cannot starve
/// the collector; ODV1's rule for the deferred-work workers, the same words). Work **waiting** is a unit that is ready and not begun, or one begun and not ended.
const STARVE_NS: u64 = 20_000_000;

/// When the oldest unserved work began to wait, in `thread::now_ns` time (0: nothing waits). Stamped by a kick (compare-and-swap from 0), at the start of a unit
/// and at its end if more is ready; cleared at the end of a unit that leaves nothing to do. Read by the tick.
static SINCE: AtomicU64 = AtomicU64::new(0);
/// The thread is lifted to [`BOOST_PRIO`] by the starvation bound (a flag; the lift of P11 is the thread's own decision, [`LIFTED`]).
static STARVED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// The thread's own lift decision (P11), stored by the thread when its `Boost` changes.
static LIFTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// A unit is running (set before the unit, cleared at its end): the work a unit has begun waits for the thread to finish it whether or not more is `ready`.
static BUSY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Units (the collector's and creating calls' rounds) between their start and their counts (`count`): `debug_stat` 367 reads it, so a reader that sees no pass running
/// and none asked for also sees every pass that began or ended counted in 320, 321 and 324 (the phase changes inside a unit and the counts are made after it).
static UNITS_UNCOUNTED: AtomicU64 = AtomicU64::new(0);
/// The starvation lifts made by the tick (`debug_stat` 368).
static STARVE_LIFTS: AtomicU64 = AtomicU64::new(0);
/// How long the work had waited when the tick last lifted the thread, in ns (`debug_stat` 370): about [`STARVE_NS`] when the timer was armed for the deadline, as
/// long as the next tick of another cause when it was not.
static LAST_LAG: AtomicU64 = AtomicU64::new(0);

/// How long the work had waited at the last starvation lift, in ns (`debug_stat` 370).
pub fn starve_lag() -> u64 {
    LAST_LAG.load(Ordering::Relaxed)
}

/// Does work wait for the thread: a unit runs, or one is `ready` (a stamp alone does not say: a kick whose work was served, or one that only asked for a lift, leaves
/// one behind, and a lift for work that is not there would outlast it).
fn waiting() -> bool {
    // (the words `ready` reads are not all `SeqCst`: the fence makes the look one of the total order the flags are in)
    kcore::sync::fence(Ordering::SeqCst);
    BUSY.load(Ordering::SeqCst) || ready()
}

/// The starvation lifts the tick has made (`debug_stat` 368).
pub fn starve_lifts() -> u64 {
    STARVE_LIFTS.load(Ordering::Relaxed)
}

/// The collector thread's priority from the two flags, set until neither has moved since it was set: the thread writes [`LIFTED`] and the tick writes
/// [`STARVED`], each then calls this, so neither a late raise nor a late lowering is lost or left behind (the rule of `deferred::Worker::apply_lift`). The priority
/// is a function of the two words, written by whichever of the two parties moved last.
fn apply_priority() {
    let tid = TID.load(Ordering::Acquire);
    if tid == 0 {
        return;
    }
    loop {
        let (l, s) = (
            LIFTED.load(Ordering::SeqCst),
            STARVED.load(Ordering::SeqCst),
        );
        thread::set_priority(tid, if l || s { BOOST_PRIO } else { COLLECTOR_PRIO });
        kcore::sync::fence(Ordering::SeqCst);
        if LIFTED.load(Ordering::SeqCst) == l && STARVED.load(Ordering::SeqCst) == s {
            return;
        }
    }
}

/// Stamp the start of a wait, if none is stamped.
fn stamp_wait() -> Option<u64> {
    let t = thread::now_ns().max(1);
    SINCE
        .compare_exchange(0, t, Ordering::SeqCst, Ordering::Relaxed)
        .is_ok()
        .then_some(t)
}

/// When the next timer tick must look at the collector: the moment its waiting work will have waited [`STARVE_NS`], unless it is lifted by the bound already.
/// `None` when nothing waits. The hart's timer is armed for it (`thread::program_timer`), so the bound holds on a machine where every hart runs a thread
/// nothing preempts.
pub fn starve_deadline() -> Option<u64> {
    if cfg!(any(
        feature = "fault-collector-no-boost",
        feature = "fault-collector-no-tick-arm"
    )) {
        return None;
    }
    let since = SINCE.load(Ordering::SeqCst);
    (since != 0 && !STARVED.load(Ordering::SeqCst) && waiting())
        .then(|| since.saturating_add(STARVE_NS))
}

/// The timer tick's look (every hart, interrupts off, no lock held): work that has waited [`STARVE_NS`] unserved lifts the thread to [`BOOST_PRIO`] until it has run
/// its units and found nothing left. One load when nothing waits. (Negative controls `fault-collector-no-boost`: no lift; `fault-collector-no-tick-arm`: the timer
/// is not armed for it.)
pub fn tick() -> bool {
    if cfg!(feature = "fault-collector-no-boost") {
        return false;
    }
    let since = SINCE.load(Ordering::SeqCst);
    if since == 0 {
        return false;
    }
    if !waiting() {
        // (a stamp nothing waits behind: cleared, with the lift it may have left (the thread asleep at the raised priority), so that the next work is timed from its own
        // start; work that came meanwhile, whose stamp the old one refused, is timed again)
        if SINCE
            .compare_exchange(since, 0, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            if STARVED.swap(false, Ordering::SeqCst) {
                apply_priority();
            }
            if waiting() {
                stamp_wait();
            }
        }
        return false;
    }
    let lag = thread::now_ns().wrapping_sub(since);
    if lag >= STARVE_NS && !STARVED.swap(true, Ordering::SeqCst) {
        // (the thread's unit may have ended between the look and the flag: it clears the flag after clearing the stamp, so one of the two sees the other; if the work
        // is gone the lift is taken back)
        if SINCE.load(Ordering::SeqCst) == 0 || !waiting() {
            STARVED.store(false, Ordering::SeqCst);
            apply_priority();
            return false;
        }
        LAST_LAG.store(lag, Ordering::Relaxed);
        apply_priority();
        STARVE_LIFTS.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    false
}

/// What the collector's lock guards: its state (the pass, the whole-graph sweep, the thread's priority state) and the answer its units collect their wakes in
/// (taken out for a unit and put back after the wakes are made).
struct State {
    col: kcore::collect::Collector,
    ans: Option<kcore::fbox::FBox<kcore::observe::Answer>>,
}

/// The collector's state (OSP6, ORG3): its own lock, class `Collector` (before `HT` and `OBJ`: a unit takes tables and objects under it), taken by
/// the collector thread and by a creating call short of room (`help`), never on a hot path.
static COLLECTOR: klock::Spin<State, crate::lockcheck::Machine> = klock::Spin::new(
    klock::Class::Collector,
    0,
    State {
        col: kcore::collect::Collector::new(),
        ans: None,
    },
);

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

/// Wake the collector: a pass is asked for (the registry's `wanted` flag was stored by the caller, before this; the thread reads it after it has prepared to
/// block, so a wake that arrives before it has gone to sleep is not lost).
pub fn kick() {
    let tid = TID.load(Ordering::Acquire);
    if tid != 0 {
        // (the work waits from now: the tick lifts the thread if it has not served it in time; a kick that asked for no pass (a lift alone) has no work to time)
        if ready() {
            if let Some(mine) = stamp_wait() {
                // (the thread may have served the work and cleared before the stamp landed: taken back, with the look again as `end_wait` does)
                if !waiting() {
                    let _ = SINCE.compare_exchange(mine, 0, Ordering::SeqCst, Ordering::Relaxed);
                    if waiting() {
                        stamp_wait();
                    }
                }
            }
        }
        super::wake::wake_id(tid);
    }
}

/// The collector's triggers (ORG3: **atomics only**: no section, no lock, no state): called by the call that saw them, after its work, with the caller waking the
/// collector (`kick`) when this says so. Three, all of which only ask:
/// * the objects in flight past the threshold of the last pass (OSP6, OD324: `Shared::trigger_count`), for every call of the full path; half as much again
///   (`overdue`) is a lift the collector thread applies to itself;
/// * the memory-pressure level (SFU7, OD306), whatever the call: LOW asks, CRITICAL asks and lifts (`Shared::on_pressure`; the level is memd's,
///   `ledger::PRESSURE`; the pressure objects themselves are brought to it by the collector's own unit, not here);
/// * the refusal of one of the five calls that answer QUOTA or NO_MEMORY at once (`status`: the answer's, if it was one; `ksys::ask_on_refusal`): asks and lifts.
///   The last two ask only when an event came after the latest pass began (`Shared::garbage_possible`): there is something a pass could free.
pub(super) fn triggers(n: usize, creating: bool, status: Option<abi::status::Status>) -> bool {
    let Some(shared) = obj_shared() else {
        return false;
    };
    let mut wake = false;
    // (KLIM1: dead jobs wait for the unlink: asked by one atomic load, as the others)
    wake |= unlinks_pending();
    // (OSP6: the trigger counts the objects in flight, which any call that moves handles changes (a write, a call, a read, a close that destroys a
    // channel), so every call of the full path looks; a hot write past it comes here (`Full::Collect`). Under KSC6's live trigger, the negative
    // control, only the creating calls did)
    if creating || !kcore::object::LIVE_TRIGGER {
        // (garbage that has outrun the passes lifts the collector, which applies it to itself when it runs: `Shared::lift_wanted`)
        wake |= shared.collect_due();
    }
    let level = crate::ledger::PRESSURE.level();
    if level != kcore::pressure::Level::Normal {
        let ask = shared.on_pressure(level);
        if ask.wake || ask.lift {
            PRESSURE_ASKS.fetch_add(1, Ordering::Relaxed);
        }
        wake |= ask.wake || ask.lift;
    }
    let ask = ksys::ask_on_refusal(shared, n, status);
    if ask.wake || ask.lift {
        REFUSAL_ASKS.fetch_add(1, Ordering::Relaxed);
    }
    // (a lift asked and no pass new: the collector may be asleep with a pass running behind it, so it is woken to apply the lift at its next unit)
    wake | ask.wake | ask.lift
}

/// The refusal trigger for the calls that run in a section of their own (`process_create`, `thread_spawn` and the blocks of a LARGE `vmo_create`: not `dispatch_view`'s):
/// called with the status the call is answering. Returns whether the caller wakes the collector.
pub(super) fn refused_in_section(n: usize, status: Option<abi::status::Status>) -> bool {
    triggers(n, false, status)
}

/// Is a pass running or asked for? (The end-of-suite checks and the suite's waits.) **No lock**: the phase and the asked-for flag are atomics.
///
/// Also true while a destruction's references are owed on a dying list (the collector's own, one a creating call's round is paying, or any call's in its
/// section), or while a thread is paying a list at all (the cleanup of a body it took out is running, which no count shows): nothing is idle while a shell is outstanding, and one that no list will ever pay keeps it true (the leak oracle: the checks after it time out and
/// name it). ORG1, review finding 3.
pub fn busy() -> bool {
    obj_shared()
        .is_some_and(|sh| sh.sweep_active() || sh.pass_wanted() || sh.dying_owed() != (0, 0))
        // (a payer that has taken a body out runs its owner's cleanup with no lock held, and the body is counted ended from the taking out)
        || crate::thread::payers_active()
        // (a dead job's slot waits for the collector's unlink: nothing is idle while one does, KLIM1)
        || unlinks_pending()
        // (and the reaps the payers left: a pager whose channel's reader was closed waits for its payer's `pagers_reap`. Read after the payers: a
        // payer that is gone has marked its reaps already, and one that is not shows in the count above)
        || obj_shared().is_some_and(|sh| {
            sh.pager_dead_pending() || sh.dead_peers_pending(kcore::object::CLOSE_JOB_EXC) != 0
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
        ksys::Unit::Release | ksys::Unit::Idle | ksys::Unit::NeedKernel => {}
    }
}

/// What a destruction's credit goes through: the ledger's gate, as every charge and credit (LGS3: the frame ledger's audit reads between none of its steps).
fn credit_bracket(f: &mut dyn FnMut()) {
    let _gate = kmem::ledger_gate(false);
    f();
}

/// The answer a unit collects its wakes in, fitted to the machine's threads and ports. An allocation, so it is made **before** the collector's lock is
/// taken (`Answer::fit`: before any lock): the one the last unit gave back is taken out under the lock, fitted with the lock let go, and put in the unit's hands.
/// `None` when memory is short.
fn unit_answer(
    shared: &kcore::object::Shared<ipc::KObj>,
    role: Role,
) -> Option<kcore::fbox::FBox<kcore::observe::Answer>> {
    // (a helper has its call's section: the answer is beside it, interrupts off until the unit delivers it, HR2)
    #[cfg(all(debug_assertions, feature = "fault-alloc"))]
    debug_assert!(!thread::holds_full_section() || !irq::enabled());
    let kept = COLLECTOR.lock().ans.take();
    let made = match kept {
        Some(a) => Some(a),
        None => kcore::fbox::FBox::try_new_with(kcore::observe::Answer::new).ok(),
    };
    let fitted = match made {
        Some(mut a) => {
            if a.fit().is_ok() {
                return Some(a);
            }
            Some(a)
        }
        None => None,
    };
    // (kept for the next round: nothing is lost by a refusal)
    let mut g = COLLECTOR.lock();
    if g.ans.is_none() {
        g.ans = fitted;
    }
    // (a helper's round that cannot be made answers the creating call that waits for a pass, NO_MEMORY being true, as for a pass that ends unfinished (T177); a
    // counter only: the words of a pass that runs are not touched)
    if role == Role::Helper {
        shared.round_unmade();
    }
    None
}

/// The threads an answer of the collector's names, woken: the vector's, then the chain's. Interrupts off.
fn wake_collected(shared: &kcore::object::Shared<ipc::KObj>, ans: &mut kcore::observe::Answer) {
    crate::heap::nofail(|| {
        thread::wake_chain(ans, shared.recs());
    });
}

/// The wakes a unit's answer collected, made with the collector's lock let go (no object lock held), and the answer given back for the next unit.
/// Interrupts off, since before the answer collected: it may own wakes on its chain.
fn deliver(
    shared: &kcore::object::Shared<ipc::KObj>,
    mut ans: kcore::fbox::FBox<kcore::observe::Answer>,
) {
    if !ans.is_empty() {
        wake_collected(shared, &mut ans);
        debug_assert!(
            !ans.needs_full_after(),
            "a destruction left bindings or references for the full path"
        );
        ans.clear();
    }
    let mut g = COLLECTOR.lock();
    if g.ans.is_none() {
        g.ans = Some(ans);
    }
}

/// One unit as `role`, under the collector's lock alone: the registry's shared part, the process table's index, the thread's own dying list and
/// the unit's answer. `NeedKernel` when the sweep's roots reached the kernel's table (`kernel_step` does it). The wakes the unit's destructions collected are made
/// after the lock. `Idle` when the machine is not up yet or memory is short.
fn run_unit(role: Role) -> ksys::Unit {
    let (Some(shared), Some(timers), Some(procs)) =
        (obj_shared(), super::hot::hot_timers(), proc_index())
    else {
        return ksys::Unit::Idle;
    };
    let Some(ans) = unit_answer(shared, role) else {
        // (no memory for the unit's answer: a creating call that waits for a pass is answered, NO_MEMORY being true, as for a pass that ends unfinished, T177 (done in
        // `unit_answer`, under the collector's lock); the collector thread sleeps a while before it tries again)

        return ksys::Unit::Idle;
    };
    // (one section from the unit to its wakes: an answer with wakes on its chain owns them, so nothing may preempt it between the match and the delivery)
    crate::irq::off(|| {
        let (unit, ans) = collect_unit(shared, timers, procs, role, ans);
        deliver(shared, ans);
        unit
    })
}

/// [`run_unit`]'s hold of the collector's lock. A frame of its own (KT13).
#[inline(never)]
fn collect_unit(
    shared: &kcore::object::Shared<ipc::KObj>,
    timers: &kcore::timer::TimerSet,
    procs: &ksys::ProcShared,
    role: Role,
    mut ans: kcore::fbox::FBox<kcore::observe::Answer>,
) -> (ksys::Unit, kcore::fbox::FBox<kcore::observe::Answer>) {
    let mut g = COLLECTOR.lock();
    // (P11: the collector thread alone sets its own priority, and only when it changes; a helper never does: it would set its caller's)
    let level = crate::ledger::PRESSURE.level();
    g.col.boost.apply(role, shared, level, &mut |lift| {
        if lift {
            LIFTS.fetch_add(1, Ordering::Relaxed);
        }
        LIFTED.store(lift, Ordering::SeqCst);
        apply_priority();
    });
    let reach = kcore::object::Reach {
        shared,
        timers,
        ledger: Some(kmem::ledger()),
        bracket: Some(credit_bracket),
    };
    // (ORG1: the thread's own list: what a pass's freeing left owed is paid by the thread that began it, after the lock)
    let mut dying = thread::dying_get();
    let unit = {
        let mut cx = kcore::object::Cx {
            reach: &reach,
            dying: &mut dying,
            ans: &mut ans,
        };
        ksys::collect::unit(&mut g.col, &mut cx, procs, None, role, SLICE_BUDGET)
    };
    // (P11: the start of the next unit would lower a lift this unit served, but the thread may sleep before it: lower it now, in the same hold)
    let level = crate::ledger::PRESSURE.level();
    g.col.boost.apply(role, shared, level, &mut |lift| {
        LIFTED.store(lift, Ordering::SeqCst);
        apply_priority();
    });
    thread::dying_put(dying);
    (unit, ans)
}

/// The step of the sweep's roots that reads the kernel's own handle table (ORG4, U1: `COLLECTOR`, then the table's own `HT`, in the order; no `OBJ0`): done only
/// if the sweep is still at that step (another hart's round may have taken it).
fn kernel_step() {
    let Some(shared) = obj_shared() else { return };
    let mut g = COLLECTOR.lock();
    let sw = &mut g.col.sweep;
    if shared.sweep_active() && sw.roots_are_pending() && sw.root_next == u64::MAX {
        let k = ksys::collect::KernelRoots {
            ktable: super::ktable(),
            root_job: super::root_job(),
            job_heads: crate::kmem::job_heads(),
        };
        if ksys::collect::scan_kernel(sw, shared, &k, SLICE_BUDGET) {
            sw.roots_done();
        }
    }
}

/// `run_unit`, and the kernel's roots step when the unit needs it.
fn unit(role: Role) -> ksys::Unit {
    let u = run_unit(role);
    if u == ksys::Unit::NeedKernel {
        kernel_step();
    }
    u
}

/// Bring the pressure objects up to the level the ledger and the frame allocator noted (T320, ORG3: the collector's walk, one walker), if it differs from the
/// level shown, and note the level shown. The level is a trigger of the pass as well (SFU7, OD306): LOW asks, CRITICAL asks and lifts, once per change.
fn sync_pressure() -> bool {
    let cell = &crate::ledger::PRESSURE;
    let level = cell.level();
    if level == cell.shown() {
        return true;
    }
    let (Some(shared), Some(timers)) = (obj_shared(), super::hot::hot_timers()) else {
        return false;
    };
    // (the answer of the walk: the wakes of the observers of each pressure object, made after it)
    let Some(mut ans) = kcore::fbox::FBox::try_new_with(kcore::observe::Answer::new).ok() else {
        return false;
    };
    if ans.fit().is_err() {
        return false;
    }
    // (one section from the walk to its wakes, as `run_unit`'s)
    crate::irq::off(|| {
        {
            let mut v = kcore::observe::View::new(shared, timers, &mut ans);
            ipc::sync_pressure_view(&mut v, &mut kmem::lazy_jobs(), level, &mut |a| {
                if !a.is_empty() {
                    wake_collected(shared, a);
                }
            });
        }
        cell.set_shown(level);
        let ask = shared.on_pressure(level);
        if ask.wake || ask.lift {
            PRESSURE_ASKS.fetch_add(1, Ordering::Relaxed);
        }
        deliver(shared, ans);
    });
    true
}

/// Does the collector thread have work: a pass or a sweep runs or is asked for, the pressure level moved, or dead jobs wait for the unlink (atomics: the look of
/// the prepare-first sleep).
fn ready() -> bool {
    work() || obj_shared().is_some_and(|sh| sh.orphans_pending())
}

/// [`ready`] but for the lists handed over (HR2), which a unit does not serve: what says that an idle unit had something it could not do.
fn work() -> bool {
    obj_shared().is_some_and(|sh| sh.sweep_active() || sh.pass_wanted())
        || crate::ledger::PRESSURE.moved()
        || unlinks_pending()
}

/// Do dead jobs wait for the unlink (KLIM1), or retired swap places for their reaping (KLIM7)? Two atomic loads: the ledger's unlink stack and the swap map's
/// count of retired places. (The name is the trigger the calls' ends already look at: a call that freed the last slot of a dead area wakes the thread here.)
pub(crate) fn unlinks_pending() -> bool {
    kmem::ledger_if_made()
        .is_some_and(|j| j.unlinks_pending() || j.machine().swap().reaps_pending())
}

/// The jobs unlinked at a time by one step of the thread: a slice's budget (KW1), with a preemption point after it.
const UNLINK_BUDGET: usize = SLICE_BUDGET;

/// Take the dead jobs' slots out of their parents' child lists and give the slots back (KLIM1, OD407 (1): one consumer of the ledger's unlink
/// stack, beside the creating calls), a slice at a time, with no lock held. Each slot takes its parent's `JOB` lock alone. Freeing a parent's record may push it on the stack for the next slice.
fn unlink_jobs() {
    let Some(jobs) = kmem::ledger_if_made() else {
        return;
    };
    // (inside the ledger's gate, as every release of a job's last use: the frame ledger's audit reads between none of its steps (`kmem::audit_gate`); a few slots a
    // gate, the gate holding interrupts off, with a preemption point between: KW1)
    let mut left = UNLINK_BUDGET;
    while left > 0 && jobs.unlinks_pending() {
        let n = UNLINK_STEP.min(left);
        let done = {
            let mut lazy = kmem::lazy_jobs();
            kcore::job::JobsAt::ledger(&mut lazy).unlink_pending(n)
        };
        if done == 0 {
            break;
        }
        left = left.saturating_sub(done);
        irq::window();
    }
}

/// The slots one hold of the ledger's gate unlinks.
const UNLINK_STEP: usize = 16;

/// Reap the swap places whose area is gone (KLIM7, OD407 (7)): the map taken out of the store and dropped 16 blocks at a time with a preemption point between
/// (`irq::window`, nothing held), the payer credited and its use released in the ledger's gate, the place given back. At most 32 places at once, each at most
/// 33,289 blocks; one retired meanwhile is found by the next round (the thread looks at `ready` before it sleeps).
fn reap_swap() {
    if !kmem::ledger_if_made().is_some_and(|j| j.machine().swap().reaps_pending()) {
        return;
    }
    let mut lazy = kmem::lazy_jobs();
    let jobs: &mut dyn kcore::job::JobsAt = &mut lazy;
    jobs.swap_reap();
}

/// The thread: sleep until a pass runs or is asked for or the level moved, then do one unit, clean up what it destroyed and pass a preemption point.
fn main(_: usize) {
    loop {
        // (P12: the thread prepares to block, **then** looks (`ready`: atomics, no lock), then sleeps; every setter stores first and kicks after its locks, so a
        // request after the look finds the thread prepared and the sleep returns at once)
        thread::wait_prepared(ready, || thread::Registered::Yes, u64::MAX);
        // (a unit begins: its wait is timed from here, so a thread a busier one preempts in the middle of its work is lifted too)
        BUSY.store(true, Ordering::SeqCst);
        SINCE.store(thread::now_ns().max(1), Ordering::SeqCst);
        let synced = sync_pressure();
        let before = crate::arch::instret();
        UNITS_UNCOUNTED.fetch_add(1, Ordering::SeqCst);
        let u = unit(Role::Collector);
        INSTRET_BY_COLLECTOR.fetch_add(
            crate::arch::instret().wrapping_sub(before),
            Ordering::Relaxed,
        );
        count(u, false);
        UNITS_UNCOUNTED.fetch_sub(1, Ordering::SeqCst);
        // (KLIM1: the jobs that died since the last round leave their parents' lists, a slice of them, before the unit's own preemption point)
        unlink_jobs();
        reap_swap();
        if !synced || u == ksys::Unit::Idle && work() && !unlinks_pending() {
            // (no memory for an answer: sleep a while, not a busy loop, and try again; the wait ends early at once for nothing: `ready` is not asked)
            let _ = thread::wait_prepared(
                || false,
                || thread::Registered::Yes,
                thread::now_ns().saturating_add(10_000_000),
            );
        }
        // (HR2: what ending threads had left to pay once their charge was given back is paid here, with the unit's own list)
        if let Some(sh) = obj_shared() {
            let mut list = thread::dying_get();
            list.adopt(sh);
            thread::dying_put(list);
        }
        // (ORG1: what the unit destroyed is on the collector's own dying list: its references paid in slices, the cleanups (the pages of a VMO, a process whose
        // last handle was in a cycle) done with no lock held, the reaps of the peers it closed; the answer the observers gave is taken at the end of the call)
        off_path(super::wake::pay_dying());
        notify();
        end_wait();
        // (KW1: a preemption point between two units)
        irq::window();
    }
}

/// The end of a unit: more ready, and the next unit's wait is timed from here; nothing ready, and the wait and the starvation lift end (the lift lasts as long as
/// the work it was for).
fn end_wait() {
    BUSY.store(false, Ordering::SeqCst);
    if ready() {
        SINCE.store(thread::now_ns().max(1), Ordering::SeqCst);
    } else {
        SINCE.store(0, Ordering::SeqCst);
        if STARVED.swap(false, Ordering::SeqCst) {
            apply_priority();
        }
        // (work that came between the look and the clearing: timed from now)
        if ready() {
            stamp_wait();
        }
    }
}

/// One round of a creating call that is short of room (`trap::room_restart`): begin the pass if none runs, or run one slice of it, on this thread with no
/// registry's section (its `room_step`, asked in the section that refused the call, decides when the call answers). Sets no priority.
pub(super) fn help(sec: &mut kcore::fbox::FBox<kcore::observe::Section>) {
    // (what the call has released so far goes with the unit's own list, so that one payment takes both)
    debug_assert!(
        thread::dying_get().is_quiet(),
        "a list would be written over"
    );
    thread::dying_put(sec.take_dying());
    UNITS_UNCOUNTED.fetch_add(1, Ordering::SeqCst);
    let u = unit(Role::Helper);
    count(u, true);
    UNITS_UNCOUNTED.fetch_sub(1, Ordering::SeqCst);
    // (ORG1: what the round destroyed is on this thread's list: paid here, by the caller whose round it was, on the call's section, HR2)
    sec.put_dying(thread::dying_get());
    thread::dying_put(kcore::dying::Dying::new());
    off_path(super::call::pay(sec, false));
    // (the collector is asked as well: on another hart it runs the pass beside the call)
    kick();
}

/// Run a whole reachability sweep now (`debug_stat` 205), over a section of its own (the collector's lock is taken in it, and no other is held).
#[cfg(feature = "fault-alloc")]
pub(super) fn sweep_whole() {
    let root = super::root_job();
    super::call::with_section(|s| {
        let mut g = COLLECTOR.lock();
        s.sweep_whole(root, &mut g.col, SLICE_BUDGET);
    });
}

/// A per-hart counter summed over every started hart (no lock: plain words written by their own hart).
fn sum_harts(f: impl Fn(&crate::percpu::PerHart) -> u64) -> u64 {
    (0..crate::percpu::count()).fold(0u64, |a, i| a.wrapping_add(f(crate::percpu::hart(i))))
}

/// `debug_stat` 320 to 326, 328 to 331 and 333, 334, 366 and 367: the passes begun by the collector (320) and by creating calls (321), the slices run by each (322, 323), the passes
/// that ended (324), the live objects (325), the references the dying lists owe (326: pushed minus paid, the leak oracle with 366) and the shells outstanding (366), and
/// whether a pass runs or is asked for or the collector's unit has not finished counting (367). `None` for any other selector.
#[inline(never)]
pub fn stat(reg: &kcore::object::Registry<kcore::ipc::KObj>, which: u64) -> Option<u64> {
    Some(match which {
        320 => PASSES_BY_COLLECTOR.load(Ordering::Relaxed),
        321 => PASSES_BY_CALLERS.load(Ordering::Relaxed),
        322 => SLICES_BY_COLLECTOR.load(Ordering::Relaxed),
        323 => SLICES_BY_CALLERS.load(Ordering::Relaxed),
        324 => PASSES_ENDED.load(Ordering::Relaxed),
        325 => reg.live() as u64,
        // 326: the references the destructions begun have put on dying lists and no one has paid yet (ORG1: pushed minus paid; read with no lock, so it may be
        // torn by one step while calls run, and is 0 at rest); 366: the shells outstanding (a destroyed body kept in its slot until its references are paid and its
        // cleanup handed out: out of 325, the meter and the ledger, so only this shows one that no list holds any more); 367: 1 while a pass runs or is asked for, or
        // a unit of the collector or of a creating call has not made its counts (`UNITS_UNCOUNTED`): the slice that ends a pass sets the phase back to idle inside the
        // unit, and a pass's begin clears the request before it sets the phase, and 320, 321 and 324 are counted after the unit, so without it a reader could see no
        // pass running and the pass not yet counted (the obj0-devices smoke, run 48833193399: `a_cycle_of_channels_is_freed_by_the_collector_and_no_call_pays_for_a_pass`
        // read 479 begun and 478 ended). (The order of the loads matters, all `SeqCst`: the request before the phase, as a begin clears the request and then sets the phase, so a
        // reader that sees the request gone sees the phase set; the counter last, as an end sets the phase idle inside the counted unit, so a reader that sees the phase idle
        // and then the counter 0 is ordered after the unit's counts)
        326 => reg.dying_owed().0,
        366 => reg.dying_owed().1,
        367 => u64::from(
            reg.pass_wanted() || reg.sweep_active() || UNITS_UNCOUNTED.load(Ordering::SeqCst) != 0,
        ),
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
