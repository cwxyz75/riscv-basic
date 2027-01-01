//! SMP bring-up checks (S5a): the secondary harts came online with their own state, their own
//! timers and working IPIs.

use crate::percpu;
use crate::{smp, thread};
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use kcore::sched2::MS;

type Test = (&'static str, fn() -> Result<(), String>);

/// `wfi` must return when an enabled interrupt is pending even though `sstatus.SIE` is clear (privileged spec): the
/// idle protocol relies on it to close the window between "nothing to run" and "sleep" (SCHED-SMP-SPEC 3.9, task 4).
fn wfi_returns_with_interrupts_masked() -> Result<(), String> {
    let start = crate::timer::now();
    crate::irq::off(|| {
        // the timer interrupt is enabled (STIE) but globally masked here; program it one tick ahead
        crate::timer::program(Some(crate::timer::now_ns() + 1_000_000));
        crate::arch::cpu_idle(); // returns at once if an interrupt is already pending
    });
    let waited = crate::timer::now() - start;
    if waited > 200 * 10_000 {
        return Err(alloc::format!("idle took {waited} cycles to return"));
    }
    Ok(())
}

static RT_ARRIVED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Which harts held a probe (a flag for each hart: a table sized for the machine, OD279).
static RT_HARTS: percpu::Table<core::sync::atomic::AtomicBool> =
    percpu::Table::new(core::sync::atomic::AtomicBool::new(false), || {
        core::sync::atomic::AtomicBool::new(false)
    });
static RT_WAIT_FAILED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Count this probe in and spin until the count of all the probes' arrivals is `all`: whether it was before `deadline`.
fn rt_meet(all: usize, deadline: u64) -> bool {
    RT_ARRIVED.fetch_add(1, Ordering::SeqCst);
    while RT_ARRIVED.load(Ordering::SeqCst) < all {
        if RT_WAIT_FAILED.load(Ordering::SeqCst) || thread::ticks() > deadline {
            RT_WAIT_FAILED.store(true, Ordering::SeqCst);
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

fn rt_probe(n: usize) {
    // (the bound of a failing run, well above the watchdog's 500 ms)
    let deadline = thread::ticks() + 2000;
    // (interrupts on until every probe has run: a spawn may still need an answer from a hart that already has one)
    if !rt_meet(n, deadline) {
        return;
    }
    // With interrupts off and no call that blocks, a probe keeps its hart until it is done here: `n` counted in at once
    // are `n` threads running on `n` harts at the same moment. (A hart noted on the way says nothing of that: the thread can be
    // moved after, and its hart taken by another.)
    crate::irq::off(|| {
        RT_HARTS
            .get(percpu::this().index.load(Ordering::Relaxed))
            .store(true, Ordering::SeqCst);
        // (each counts in a second time: `2 * n` is every probe here)
        rt_meet(2 * n, deadline);
    });
}

/// SCHED-SMP-SPEC task 11: as many real-time threads as there are harts, all above the thread that starts them, all free to
/// run anywhere, hold every hart at once (each waits, keeping its hart, for the others to do the same, so one hart with two of
/// them would time out): the push marks and pulls spread them, and the starting thread is preempted to make room.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn rt_threads_take_the_harts() -> Result<(), String> {
    let n = smp::started();
    RT_ARRIVED.store(0, Ordering::SeqCst);
    for f in RT_HARTS.iter() {
        f.store(false, Ordering::SeqCst);
    }
    RT_WAIT_FAILED.store(false, Ordering::SeqCst);
    let prio = crate::sched_tests::MAIN_PRIO + 10;
    let mut tids = alloc::vec::Vec::new();
    // (all in one critical section: a spawn that preempted its caller at once would leave the rest unstarted)
    crate::irq::off(|| {
        for _ in 0..n {
            tids.push(thread::spawn_free("rt_probe", prio, rt_probe, n));
        }
    });
    for t in tids {
        thread::join(t);
    }
    if RT_WAIT_FAILED.load(Ordering::SeqCst) {
        return Err(format!(
            "the real-time threads did not run at once on {n} harts ({} of {} arrivals; harts held: {:?}; ipis {:?}; timer {:?}; online {:?})",
            RT_ARRIVED.load(Ordering::SeqCst),
            2 * n,
            rt_harts_used(),
            (0..n).map(|i| percpu::hart(i).resched_ipis.load(Ordering::SeqCst)).collect::<alloc::vec::Vec<_>>(),
            (0..n).map(|i| percpu::hart(i).timer_ticks.load(Ordering::SeqCst)).collect::<alloc::vec::Vec<_>>(),
            (0..n).map(|i| percpu::hart(i).online.load(Ordering::SeqCst)).collect::<alloc::vec::Vec<_>>()
        ));
    }
    let used = rt_harts_used();
    if used.len() != n {
        return Err(format!("{n} threads held harts {used:?}"));
    }
    Ok(())
}

/// The harts a probe held, lowest first.
fn rt_harts_used() -> alloc::vec::Vec<usize> {
    RT_HARTS
        .iter()
        .enumerate()
        .filter(|(_, f)| f.load(Ordering::SeqCst))
        .map(|(h, _)| h)
        .collect()
}

static SLEEPER_STOP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn short_sleeper(_: usize) {
    while !SLEEPER_STOP.load(Ordering::Relaxed) {
        thread::sleep_ns(100_000); // 100 microseconds
    }
}

/// Where each of the pair is running while it waits for the go (`light_pair_harts`): hart index plus one, 0 before it first runs.
static LIGHT_AT: [core::sync::atomic::AtomicUsize; 2] = [
    core::sync::atomic::AtomicUsize::new(0),
    core::sync::atomic::AtomicUsize::new(0),
];
/// Raised when the pair is on two harts (or the wait for that gave up).
static LIGHT_GO: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// How long the last pair waited to be on two harts, in microseconds (200 000 and over: it never was), for the failure messages.
static LIGHT_WAIT_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn periodic_light(which: usize) {
    // (T231, red epic gates 51857746018 and 51864581161: spread sends a new thread to the lowest idle hart; a first thread that has run and gone to sleep before the
    // second is placed leaves its hart looking idle, so the second joins it and every wake of both returns to that hart. So each spins where it runs, saying where, until
    // the creator has seen the two on two harts, then both sleep)
    while !LIGHT_GO.load(Ordering::Acquire) && !SLEEPER_STOP.load(Ordering::Relaxed) {
        if let Some(slot) = LIGHT_AT.get(which) {
            slot.store(
                percpu::this().index.load(Ordering::Relaxed) + 1,
                Ordering::Relaxed,
            );
        }
        core::hint::spin_loop();
    }
    while !SLEEPER_STOP.load(Ordering::Relaxed) {
        thread::sleep_ns(500_000); // 500 microseconds
    }
}

/// How many harts took a thread's wakes for 100 ms: harts whose idle loop was entered at least ten times (a hart no thread is homed on idles once and stays there).
fn harts_with_wakes(n: usize) -> usize {
    wake_deltas(n).iter().filter(|&&d| d >= 10).count()
}

/// The idle-loop entries of every hart over 100 ms.
fn wake_deltas(n: usize) -> alloc::vec::Vec<u64> {
    let entries = |h: usize| {
        percpu::hart(h).idle_wfi.load(Ordering::Relaxed)
            + percpu::hart(h).idle_suspend.load(Ordering::Relaxed)
    };
    let before: alloc::vec::Vec<u64> = (0..n).map(entries).collect();
    thread::sleep_ns(100 * MS);
    (0..n)
        .map(|h| entries(h).saturating_sub(before[h]))
        .collect()
}

/// PM4 (KERNEL-V1-SPEC 5.6): two light periodic threads on four harts. Under `pack` at most two harts leave idle; under `spread` they sit on separate harts.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn pack_keeps_light_threads_on_few_harts() -> Result<(), String> {
    let n = smp::started();
    if n < 4 {
        return Ok(());
    }
    let mut busy = [0usize; 2];
    thread::set_placement(1);
    busy[0] = light_pair_harts(n, false);
    // (spread puts two light threads on two harts unless the first had already slept when the second was placed: a timing the measurement does not control, so a few tries)
    thread::set_placement(0);
    for _ in 0..3 {
        busy[1] = busy[1].max(light_pair_harts(n, true));
        if busy[1] >= 2 {
            break;
        }
    }
    thread::set_placement(0);
    if busy[0] > 2 {
        return Err(format!(
            "under pack {} harts took wakes of two light threads, wanted at most two",
            busy[0]
        ));
    }
    if busy[1] < 2 {
        return Err(format!(
            "under spread {} harts took wakes of two light threads, wanted two (the last pair was on two harts after {} us)",
            busy[1],
            LIGHT_WAIT_US.load(Ordering::Relaxed)
        ));
    }
    Ok(())
}

/// Two light periodic threads made together: how many harts take their wakes. Under `spread` the pair is first waited for to be on two harts (under `pack` it is
/// meant to stay on few, and nothing is waited for).
fn light_pair_harts(n: usize, spread: bool) -> usize {
    SLEEPER_STOP.store(false, Ordering::Relaxed);
    LIGHT_GO.store(false, Ordering::Relaxed);
    for slot in &LIGHT_AT {
        slot.store(0, Ordering::Relaxed);
    }
    // (both are created with interrupts off, before either has run)
    let (a, b) = crate::irq::off(|| {
        (
            thread::spawn_free("light_a", 20, periodic_light, 0),
            thread::spawn_free("light_b", 20, periodic_light, 1),
        )
    });
    // (the pair on two harts before either sleeps: bounded, and the measurement says if it never was)
    let from = thread::now_ns();
    loop {
        let (x, y) = (
            LIGHT_AT[0].load(Ordering::Relaxed),
            LIGHT_AT[1].load(Ordering::Relaxed),
        );
        if !spread || (x != 0 && y != 0 && x != y) || thread::now_ns() - from > 200 * MS {
            break;
        }
        thread::yield_now();
    }
    LIGHT_WAIT_US.store((thread::now_ns() - from) / 1000, Ordering::Relaxed);
    LIGHT_GO.store(true, Ordering::Release);
    thread::sleep_ns(20 * MS); // (let them settle in)
    let took = harts_with_wakes(n);
    SLEEPER_STOP.store(true, Ordering::Relaxed);
    thread::join(a);
    thread::join(b);
    took
}

static TICKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn counting_sleeper(_: usize) {
    while !SLEEPER_STOP.load(Ordering::Relaxed) {
        TICKS.fetch_add(1, Ordering::Relaxed);
        thread::sleep_ns(300_000);
    }
}

/// Each hart's counters at one moment (`harts_go_offline_and_come_back`'s failure message): timer ticks, inter-hart interrupts, idle entries,
/// idle microseconds, whether it runs a thread, and its state.
fn hart_window_snapshot(n: usize) -> alloc::vec::Vec<[u64; 6]> {
    (0..n)
        .map(|h| {
            let p = percpu::hart(h);
            [
                p.timer_ticks.load(Ordering::Relaxed),
                p.ipis.load(Ordering::Relaxed),
                p.idle_wfi.load(Ordering::Relaxed) + p.idle_suspend.load(Ordering::Relaxed),
                p.idle_ns.load(Ordering::Relaxed) / 1000,
                p.running.load(Ordering::Relaxed),
                u64::from(p.hart_state.load(Ordering::Relaxed)),
            ]
        })
        .collect()
}

/// The window between two snapshots, per hart: the first four counters as deltas, then running and state as they ended.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn hart_window_report(a: &[[u64; 6]], b: &[[u64; 6]], elapsed_ns: u64) -> String {
    use core::fmt::Write as _;
    let mut out = String::new();
    let _ = write!(
        out,
        "window {} us; per hart (ticks, ipis, idle entries, idle us; running, state):",
        elapsed_ns / 1000
    );
    for (h, (x, y)) in a.iter().zip(b).enumerate() {
        let _ = write!(out, " {h}: (");
        for i in 0..4 {
            let _ = write!(
                out,
                "{}{}",
                y[i].wrapping_sub(x[i]),
                if i < 3 { ", " } else { "; " }
            );
        }
        let _ = write!(out, "{}, {})", y[4], y[5]);
    }
    out
}

static PIN_HELD: AtomicBool = AtomicBool::new(false);
/// When the drain test's sleeper is due (0: it is not asleep yet), and whether it has run since.
static SLEEPER_DUE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static SLEEPER_RAN: AtomicBool = AtomicBool::new(false);
/// In every try the sleeper ran before the drainer had its interrupts off; or no interrupt was pending half a second after it was due: nothing was tested.
static DRAIN_LATE: AtomicBool = AtomicBool::new(false);
static DRAIN_NO_TICK: AtomicBool = AtomicBool::new(false);
const DRAIN_TRIES: usize = 20;
static DRAIN_OWED: AtomicBool = AtomicBool::new(false);
static DRAIN_SWITCHED: AtomicBool = AtomicBool::new(false);
static DRAIN_DROPPED: AtomicUsize = AtomicUsize::new(0);
/// Several of a drain's parts.
const DRAIN_ITEMS: usize = 8 * klock::kdomain::SAFE_POINT_ITEMS;
static RETIRED_DROPPED: AtomicUsize = AtomicUsize::new(0);

unsafe fn count_a_drop(_: usize) {
    RETIRED_DROPPED.fetch_add(1, Ordering::SeqCst);
}

/// A read section held for 50 ms.
fn pin_holder(_: usize) {
    let was = crate::irq::save_and_disable();
    {
        let _section = klock::kdomain::pin();
        PIN_HELD.store(true, Ordering::SeqCst);
        let until = thread::now_ns() + 50 * MS;
        while thread::now_ns() < until {
            core::hint::spin_loop();
        }
    }
    crate::irq::restore(was);
}

fn retirer(n: usize) {
    for _ in 0..n {
        klock::kdomain::retire_raw(1, count_a_drop);
    }
}

/// T284: a hart that goes offline empties its epoch bag first, also when another hart is inside a read section and nothing is due yet: no other hart can
/// empty it afterwards. Fails if the draining hart goes on once a reclaim gives back nothing.
fn a_hart_going_offline_waits_for_its_bag() -> Result<(), String> {
    const ITEMS: usize = 8;
    if smp::started() < 3 {
        return Ok(());
    }
    PIN_HELD.store(false, Ordering::SeqCst);
    RETIRED_DROPPED.store(0, Ordering::SeqCst);
    let holder = thread::spawn_on("pin_holder", 20, pin_holder, 0, 1);
    while !PIN_HELD.load(Ordering::SeqCst) {
        core::hint::spin_loop();
    }
    thread::join(thread::spawn_on("retirer", 20, retirer, ITEMS, 2));
    let off = thread::hart_set_online(2, false);
    let dropped = RETIRED_DROPPED.load(Ordering::SeqCst);
    thread::join(holder);
    off.map_err(|e| format!("hart 2 would not go offline: {e:?}"))?;
    thread::hart_set_online(2, true).map_err(|e| format!("hart 2 would not come back: {e:?}"))?;
    if dropped != ITEMS {
        return Err(format!(
            "hart 2 went offline with {} of {ITEMS} retired blocks in its bag",
            ITEMS - dropped
        ));
    }
    Ok(())
}

/// The sleeper of [`a_switch_asked_for_during_a_drain_is_made_before_it_returns`]: above the drainer on the same hart, so its wake is a switch.
fn drain_sleeper(_: usize) {
    let due = thread::now_ns() + 5 * MS;
    SLEEPER_DUE.store(due, Ordering::SeqCst);
    while thread::now_ns() < due {
        thread::sleep_ns(due.saturating_sub(thread::now_ns()));
    }
    SLEEPER_RAN.store(true, Ordering::SeqCst);
}

/// With the sleeper asleep: retire a bag of several parts, sit with interrupts off until the sleeper is due and the timer's interrupt is pending, and
/// drain. What the drain returned with is recorded, not asserted here: a switch owed would make this thread's own end stop the kernel.
///
/// A host that holds the hart for long enough lets the sleeper come due and run before the drainer has its interrupts off. Then the set-up is made again, with a
/// new sleeper, up to [`DRAIN_TRIES`] times. Only the set-up is repeated, before anything is retired or drained, never the check: no fault is hidden by it.
fn drain_past_a_wake(hart: usize) {
    for _ in 0..DRAIN_TRIES {
        SLEEPER_DUE.store(0, Ordering::SeqCst);
        SLEEPER_RAN.store(false, Ordering::SeqCst);
        let sleeper = thread::spawn_on("drain_sleeper", 21, drain_sleeper, 0, hart);
        while SLEEPER_DUE.load(Ordering::SeqCst) == 0 {
            thread::yield_now();
        }
        let due = SLEEPER_DUE.load(Ordering::SeqCst);
        let drained = crate::irq::off(|| {
            // (interrupts are off: a sleeper that has not run yet cannot before the drain lets its interrupt in, whatever the clock says)
            if SLEEPER_RAN.load(Ordering::SeqCst) {
                return false;
            }
            retirer(DRAIN_ITEMS);
            // (the interrupt, not the clock: an emulator raises it some milliseconds after the time it is armed for)
            while !(thread::now_ns() >= due && crate::irq::timer_pending()) {
                if thread::now_ns() >= due + 500 * MS {
                    DRAIN_NO_TICK.store(true, Ordering::SeqCst);
                    break;
                }
                core::hint::spin_loop();
            }
            crate::user::drain_epoch_bag();
            DRAIN_OWED.store(thread::switch_owed(), Ordering::SeqCst);
            DRAIN_SWITCHED.store(SLEEPER_RAN.load(Ordering::SeqCst), Ordering::SeqCst);
            DRAIN_DROPPED.store(RETIRED_DROPPED.load(Ordering::SeqCst), Ordering::SeqCst);
            true
        });
        thread::join(sleeper);
        if drained {
            return;
        }
    }
    DRAIN_LATE.store(true, Ordering::SeqCst);
}

/// X7 (T284): a timer interrupt taken while a drain keeps the thread on its hart wakes a higher-priority thread and moves the designation; the switch is made
/// before the drain returns. Fails with the switch left standing: the caller's exit, block or yield would then act on the other thread.
fn a_switch_asked_for_during_a_drain_is_made_before_it_returns() -> Result<(), String> {
    let hart = usize::from(smp::started() > 1); // (the two need one hart between them, any hart)
    RETIRED_DROPPED.store(0, Ordering::SeqCst);
    DRAIN_LATE.store(false, Ordering::SeqCst);
    DRAIN_NO_TICK.store(false, Ordering::SeqCst);
    thread::join(thread::spawn_on(
        "drainer",
        20,
        drain_past_a_wake,
        hart,
        hart,
    ));
    if DRAIN_LATE.load(Ordering::SeqCst) {
        return Err(
            "the sleeper ran before the drain began in every try: the test proved nothing".into(),
        );
    }
    if DRAIN_NO_TICK.load(Ordering::SeqCst) {
        return Err(
            "no timer interrupt was pending 500 ms after the sleeper was due: the test proved nothing"
                .into(),
        );
    }
    if DRAIN_OWED.load(Ordering::SeqCst) {
        return Err("the drain returned with a switch owed (X7)".into());
    }
    if !DRAIN_SWITCHED.load(Ordering::SeqCst) {
        return Err("no switch was made during the drain: the test proved nothing".into());
    }
    let dropped = DRAIN_DROPPED.load(Ordering::SeqCst);
    if dropped != DRAIN_ITEMS {
        return Err(format!(
            "the drain gave back {dropped} of {DRAIN_ITEMS} retired blocks: it switched before it had finished"
        ));
    }
    Ok(())
}

/// PM1 (KERNEL-V1-SPEC 5.3): harts go offline and come back in a random order while sleepers keep waking (their timers migrate), the last online hart refuses, and the
/// offline hart takes no wakes and shows as offline; everything is online again at the end.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn harts_go_offline_and_come_back() -> Result<(), String> {
    use crate::percpu::{HART_OFFLINE, HART_ONLINE};
    let n = smp::started();
    if n < 3 {
        return Ok(());
    }
    SLEEPER_STOP.store(false, Ordering::Relaxed);
    let sleepers: alloc::vec::Vec<_> = (0..4)
        .map(|_| thread::spawn_free("counting_sleeper", 20, counting_sleeper, 0))
        .collect();
    let state = |h: usize| percpu::hart(h).hart_state.load(Ordering::Acquire);
    let b0 = TICKS.load(Ordering::Relaxed);
    thread::sleep_ns(10 * MS);
    let baseline = TICKS.load(Ordering::Relaxed) - b0; // (wakes in 10 ms with every hart online)
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut result = Ok(());
    'rounds: for round in 0..8 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let v = 1 + (seed >> 33) as usize % (n - 1);
        if let Err(e) = thread::hart_set_online(v as u64, false) {
            result = Err(format!(
                "round {round}: hart {v} would not go offline: {e:?}"
            ));
            break;
        }
        let entries = |h: usize| {
            percpu::hart(h).idle_wfi.load(Ordering::Relaxed)
                + percpu::hart(h).idle_suspend.load(Ordering::Relaxed)
        };
        // (for the failure message, T267 part T49: what every hart did in the window, so a stalled vCPU and a misplaced timer can be told apart)
        // (T284: a window that a pause of the host covered, two harts' timer interrupts more than 2 ms late inside it, is taken again,
        // at most three in a row: the injector showed a 20 ms stall inside the 10 ms window leave the sleepers 5 wakes of 26. No
        // heartbeat here: it would wake the offline hart, which is what the test counts.)
        let e0 = entries(v);
        let mut rs = kcore::pause::Resampler::new();
        let (s0, n0, t0, t1, s1, n1) = loop {
            let (s0, n0) = (hart_window_snapshot(n), thread::now_ns());
            let t0 = TICKS.load(Ordering::Relaxed);
            thread::sleep_ns(10 * MS);
            let t1 = TICKS.load(Ordering::Relaxed);
            let (s1, n1) = (hart_window_snapshot(n), thread::now_ns());
            let pause = match crate::pause::covering(n0, n1, 2_000) {
                kcore::pause::Cover::Pause { hart, late_us } => Some((hart, late_us)),
                _ => None,
            };
            match rs.judge(pause, 2_000) {
                kcore::pause::Verdict::Keep => break (s0, n0, t0, t1, s1, n1),
                kcore::pause::Verdict::Retake { hart, late_us } => {
                    crate::pause::report("harts_go_offline_and_come_back", hart, late_us)
                }
                kcore::pause::Verdict::GiveUp { hart, late_us } => {
                    crate::pause::report("harts_go_offline_and_come_back", hart, late_us);
                    break (s0, n0, t0, t1, s1, n1); // (judged as it is: a host that never runs the harts is a failure)
                }
            }
        };
        if state(v) != HART_OFFLINE || percpu::hart(v).online.load(Ordering::Acquire) {
            result = Err(format!(
                "round {round}: hart {v} is not offline (state {})",
                state(v)
            ));
            break;
        }
        if t1 < t0 + (baseline / 4).max(2) {
            // (T287: where the sleepers' timers sit and what each hart has armed, read as the window is judged, and the pause record of
            // the window: a stopped vCPU shows deadlines on online harts overdue and not taken, a timer left behind shows a deadline on
            // the offline hart)
            result = Err(format!(
                "round {round}: the sleepers made {} wakes in 10 ms with hart {v} offline (baseline {baseline}); {}; timers:{} armed \
                 (us from now):{}; harts late now (us): {:?}; host paused in the window (us, summed): {}",
                t1 - t0,
                hart_window_report(&s0, &s1, n1.saturating_sub(n0)),
                thread::timer_report(&sleepers),
                crate::pause::armed_report(),
                crate::pause::overdue_now(),
                crate::pause::paused_in(n0, thread::now_ns())
            ));
            break;
        }
        // (FC1: a hart going offline gives its frame cache back, after its magazines, whose emptied slabs free their frames into it, T271)
        let cached = percpu::hart(v).frame_cache.mirror();
        if cached != 0 {
            result = Err(format!(
                "round {round}: the offline hart {v} kept {cached} frames in its cache"
            ));
            break;
        }
        if entries(v).saturating_sub(e0) > 3 {
            result = Err(format!(
                "round {round}: the offline hart {v} kept taking wakes ({} idle entries)",
                entries(v) - e0
            ));
            break;
        }
        // all but one: every other hart off, then the last one refuses
        if round == 3 {
            for h in (1..n).filter(|&h| h != v) {
                if let Err(e) = thread::hart_set_online(h as u64, false) {
                    result = Err(format!("hart {h} would not go offline: {e:?}"));
                    break 'rounds;
                }
            }
            if thread::hart_set_online(0, false).is_ok() {
                result = Err("the last online hart went offline".into());
                break;
            }
            thread::sleep_ns(5 * MS);
            if TICKS.load(Ordering::Relaxed) <= t1 {
                result = Err("the sleepers stopped with one hart online".into());
                break;
            }
            for h in (1..n).filter(|&h| h != v) {
                if let Err(e) = thread::hart_set_online(h as u64, true) {
                    result = Err(format!("hart {h} would not come back: {e:?}"));
                    break 'rounds;
                }
            }
        }
        if let Err(e) = thread::hart_set_online(v as u64, true) {
            result = Err(format!(
                "round {round}: hart {v} would not come back: {e:?}"
            ));
            break;
        }
        if state(v) != HART_ONLINE {
            result = Err(format!(
                "round {round}: hart {v} is not online after coming back"
            ));
            break;
        }
    }
    // (whatever happened, leave every hart online for the tests after this one)
    for h in 1..n {
        let _ = thread::hart_set_online(h as u64, true);
    }
    SLEEPER_STOP.store(true, Ordering::Relaxed);
    for t in sleepers {
        thread::join(t);
    }
    result?;
    if smp::online() != n {
        return Err(format!("{} of {n} harts online at the end", smp::online()));
    }
    // work still lands on every hart again
    thread::set_placement(0);
    let mut took = 0;
    for _ in 0..3 {
        took = took.max(light_pair_harts(n, true));
        if took >= 2 {
            break;
        }
    }
    if took < 2 {
        return Err(format!(
            "after the round only {took} harts took the wakes of two light threads (the last pair was on two harts after {} us)",
            LIGHT_WAIT_US.load(Ordering::Relaxed)
        ));
    }
    Ok(())
}

/// PM2 (KERNEL-V1-SPEC 5.5): a hart with nothing to do for a long time enters the firmware's retentive suspend, and a hart whose next
/// event is a hundred microseconds away uses `wfi`. On QEMU the two are equivalent in effect (OpenSBI's default retentive suspend is
/// a `wfi`); the counters are what tells them apart.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn long_idle_suspends_and_a_short_sleeper_does_not() -> Result<(), String> {
    let n = smp::started();
    if n < 3 {
        return Ok(());
    }
    // hart 1 idle for 100 ms: its entries are suspends (when the firmware has the call)
    let (s0, w0) = (
        percpu::hart(1).idle_suspend.load(Ordering::Relaxed),
        percpu::hart(1).idle_wfi.load(Ordering::Relaxed),
    );
    thread::sleep_ns(100 * MS);
    // (one long idle is one entry, begun before the window: the count since boot is what shows it)
    let suspends = percpu::hart(1).idle_suspend.load(Ordering::Relaxed);
    let _ = s0;
    let _wfis = percpu::hart(1).idle_wfi.load(Ordering::Relaxed) - w0;
    if smp::suspend_supported() && suspends == 0 {
        return Err(format!(
            "an idle hart with no timer event never entered the retentive suspend in 100 ms (idle-wait entries {_wfis}, idle ns {})",
            percpu::hart(1).idle_ns.load(Ordering::Relaxed)
        ));
    }
    // hart 2 runs a thread that sleeps 100 us at a time: its idles are short: no suspend entries
    SLEEPER_STOP.store(false, Ordering::Relaxed);
    let before = thread::DEFAULT_AFFINITY.swap(2, Ordering::SeqCst);
    let t = thread::spawn("short_sleeper", 20, short_sleeper, 0);
    thread::DEFAULT_AFFINITY.store(before, Ordering::SeqCst);
    thread::sleep_ns(10 * MS); // (let it settle in)
    let s1 = percpu::hart(2).idle_suspend.load(Ordering::Relaxed);
    let w1 = percpu::hart(2).idle_wfi.load(Ordering::Relaxed);
    thread::sleep_ns(100 * MS);
    let suspends2 = percpu::hart(2).idle_suspend.load(Ordering::Relaxed) - s1;
    let wfis2 = percpu::hart(2).idle_wfi.load(Ordering::Relaxed) - w1;
    SLEEPER_STOP.store(true, Ordering::Relaxed);
    thread::join(t);
    if wfis2 < 20 {
        return Err(format!(
            "hart 2, with a 100 us sleeper, idled through the wait instruction only {wfis2} times in 100 ms"
        ));
    }
    if suspends2 > 2 {
        return Err(format!("hart 2, with a 100 us sleeper, entered the long-idle suspend {suspends2} times in 100 ms"));
    }
    Ok(())
}

/// A thread that takes a pager need, as a call of any thread does at its end (`need_restart`): it left none of its own.
fn need_thief(_: usize) {
    let _ = crate::vmofam::take_need();
}

/// A pager need is its thread's (smoke 47061581984): a need this thread left is not taken by a call of another, which would wait for a page of a pager it
/// may itself be; the thread's own call takes it, and the flag that says a need is held stays up until then.
fn a_pager_need_is_taken_only_by_its_thread() -> Result<(), String> {
    let need = kcore::aspace::PagerNeed {
        pager: 7,
        vmo: kcore::aspace::VmoRef { id: 8, uid: 80 },
        page: 9,
        pages: 1,
    };
    crate::vmofam::put_need(need);
    let t = thread::spawn("need_thief", 20, need_thief, 0);
    thread::join(t);
    let flag_after_thief = crate::vmofam::need_pending();
    let mine = crate::vmofam::take_need();
    let flag_after_mine = crate::vmofam::need_pending();
    if mine != Some(need) {
        return Err(format!(
            "another thread's take left this thread's need as {mine:?}"
        ));
    }
    if !flag_after_thief {
        return Err(
            "the flag that says a need is held went down with another thread's take".into(),
        );
    }
    if flag_after_mine {
        return Err("the flag stayed up with no need held".into());
    }
    Ok(())
}

/// LA1: a thread's lock-census path tag goes with it across a switch (`thread::reschedule` reads it into a local before the switch and writes it back
/// after, on whichever hart the thread resumes). Two threads, each with a tag of its own, sleep a millisecond (a switch, perhaps to another hart, with the
/// other thread and the idle loop running meanwhile) and check, each time they wake, that the hart's tag is theirs again.
static CENSUS_BAD: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static CENSUS_ROUNDS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

fn census_path_thread(id: usize) {
    // (two ids in the unused range between the kernel threads' kinds and `OTHER_THREAD`)
    let own = 200 + id as u16;
    crate::irq::off(|| crate::census::set_path(own));
    for _ in 0..20 {
        thread::sleep_ns(MS);
        if crate::irq::off(crate::census::path_now) != own {
            CENSUS_BAD.fetch_add(1, Ordering::SeqCst);
        }
        CENSUS_ROUNDS.fetch_add(1, Ordering::SeqCst);
    }
}

fn census_path_survives_a_switch() -> Result<(), String> {
    CENSUS_BAD.store(0, Ordering::SeqCst);
    CENSUS_ROUNDS.store(0, Ordering::SeqCst);
    let before = crate::irq::off(crate::census::path_now);
    let (a, b) = crate::irq::off(|| {
        (
            thread::spawn_on("census_a", 20, census_path_thread, 0, 0),
            thread::spawn_on("census_b", 20, census_path_thread, 1, 0),
        )
    });
    thread::join(a);
    thread::join(b);
    if CENSUS_ROUNDS.load(Ordering::SeqCst) != 40 {
        return Err(String::from("a census thread stopped early"));
    }
    let bad = CENSUS_BAD.load(Ordering::SeqCst);
    if bad != 0 {
        return Err(format!(
            "{bad} of 40 wakes found another thread's path tag on the hart: a switch does not carry the tag with the thread"
        ));
    }
    // (and this thread's own tag is as it was: its sleeps in `join` switched too)
    let after = crate::irq::off(crate::census::path_now);
    if after != before {
        return Err(format!("this thread's tag was {before} and is {after}"));
    }
    Ok(())
}

/// LA1, run 47968164690: the reap after a switch (`thread::reap_prev`) is counted under its own path, `switch_reap`, and not under the path of the thread that
/// resumed. A thread tagged 200 (a path of the kernel tests) yields in a loop on hart 0; twenty detached threads on the same hart wait for a flag and exit
/// together, and the switch to the yielder frees their stacks: the slots go to the hart's cache (MLK4: no take of `KSTACK`) and the ninth, with the cache full, drains
/// a batch to the slot set, which is a take of `KSTACK` in the refill column: it is on `switch_reap` and none, in either column, is on the yielder's tag.
static CENSUS_STOP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static CENSUS_GO: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn census_yielder(_: usize) {
    crate::irq::off(|| crate::census::set_path(200));
    while !CENSUS_STOP.load(Ordering::SeqCst) {
        thread::yield_now();
    }
}

fn census_mortal(_: usize) {
    while !CENSUS_GO.load(Ordering::SeqCst) {
        thread::yield_now();
    }
}

fn census_reap_has_its_own_path() -> Result<(), String> {
    if !crate::census::on() {
        return Ok(()); // (a boot with `census=on` checks it; the kernel line of a local run may leave it off)
    }
    const MORTALS: usize = 20;
    let kstack = klock::Class::Kstack as usize;
    let reap = usize::from(crate::census::path::SWITCH_REAP);
    let t = |p: usize, refilling: bool| crate::census::takes(p, kstack, refilling);
    CENSUS_STOP.store(false, Ordering::SeqCst);
    CENSUS_GO.store(false, Ordering::SeqCst);
    let (reap0, own0) = (t(reap, true), t(200, true).wrapping_add(t(200, false)));
    let y = thread::spawn_on("census_yield", 20, census_yielder, 0, 0);
    thread::sleep_ns(2 * MS); // (the yielder is the only thread of the hart that is ready)
    for _ in 0..MORTALS {
        thread::spawn_detached_on("census_mortal", 20, census_mortal, 0, 0);
    }
    CENSUS_GO.store(true, Ordering::SeqCst);
    for _ in 0..400 {
        if t(reap, true) > reap0 {
            break;
        }
        thread::sleep_ns(MS);
    }
    CENSUS_STOP.store(true, Ordering::SeqCst);
    thread::join(y);
    let (reaped, charged) = (
        t(reap, true).wrapping_sub(reap0),
        t(200, true).wrapping_add(t(200, false)).wrapping_sub(own0),
    );
    if reaped == 0 {
        return Err(String::from(
            "the reap of twenty exited detached threads took no KSTACK lock under the path switch_reap",
        ));
    }
    if charged != 0 {
        return Err(format!("{charged} takes of KSTACK by a reap were counted under the path of the thread that resumed"));
    }
    Ok(())
}

/// MLK3: a reclaim pass run by a thread under memory pressure is counted under its own path, `reclaim_pass`, not under the path of the call it runs on. This thread
/// takes the tag 200 (a call's stand-in) and runs a pass: its take of `VMOSTORE` (the pop of the queue) is on `reclaim_pass` and none is on 200; the tag is back after.
fn census_reclaim_pass_has_its_own_path() -> Result<(), String> {
    if !crate::census::on() {
        return Ok(());
    }
    let store = klock::Class::VmoStore as usize;
    let pass = usize::from(crate::census::path::RECLAIM_PASS);
    let t = |p: usize| crate::census::takes(p, store, false);
    let (p0, o0) = (t(pass), t(200));
    let before = crate::irq::off(crate::census::path_now);
    crate::irq::off(|| crate::census::set_path(200));
    let _ = crate::user::reclaim_pass(1, 1, crate::user::Between::Nothing);
    let during = crate::irq::off(crate::census::path_now);
    crate::irq::off(|| crate::census::set_path(before));
    if during != 200 {
        return Err(format!(
            "the pass left the tag {during}, not the call's 200"
        ));
    }
    let (passed, charged) = (t(pass).wrapping_sub(p0), t(200).wrapping_sub(o0));
    if passed == 0 {
        return Err(String::from(
            "the pass took no VMOSTORE lock under the path reclaim_pass",
        ));
    }
    if charged != 0 {
        return Err(format!(
            "{charged} takes of VMOSTORE by the pass were counted under the call's path"
        ));
    }
    Ok(())
}

/// ODV1 (was LA1's `census_call_tail_drain_has_its_own_path`): the device worker's unit is counted under the worker's own path, `device_worker`, not under the path of
/// whatever queued it. This thread takes the tag 200 (a call's stand-in), queues the unit (`deferred::queue_device_unit`: no lock, one push and a wake) and waits for the worker
/// to have run it: the takes of the `IOMMU` lock the unit makes (it ends every look at the store with one) are on `device_worker` and none is on 200; the tag is back after.
fn census_device_worker_has_its_own_path() -> Result<(), String> {
    deferred_kicks_are_made()?;
    device_worker_census()
}

/// ODV1 (the kick points): a queue whose wake is only owed (made where a lock is held) is made at the next point where no lock is held. A wake owed on this hart with
/// nothing of ours ending a section is made by the points a sleeping or idle hart reaches (a switch, the idle loop, a trap's return, the timer tick), within 50 ms. (The
/// end of an outermost object-lock section is the suite's: every `close` of a domain or a vector queues under one.)
fn deferred_kicks_are_made() -> Result<(), String> {
    crate::deferred::start();
    let ran = || crate::deferred::stat(361).unwrap_or(0);
    // (an owed wake with no section to end)
    let r1 = ran();
    crate::deferred::queue_device_unit_owed();
    // (a plain sleep, which does not wake the worker itself: only the kick points can)
    let t = crate::thread::now_ns();
    while ran() == r1 && crate::thread::now_ns().saturating_sub(t) < 50_000_000 {
        crate::thread::sleep_ns(500_000);
    }
    if ran() == r1 {
        return Err(String::from(
            "a wake owed to this hart was not made within 50 ms (no switch, idle entry, trap return or tick delivered it)",
        ));
    }
    Ok(())
}

fn device_worker_census() -> Result<(), String> {
    if !crate::census::on() {
        return Ok(());
    }
    // (the smp tests run before the boot's workers are made: idempotent)
    crate::deferred::start();
    // (the class the unit takes even with nothing to do: the interrupt table's, `AIA`, for its looks at the routes. Since ODV4 an idle unit takes no `IOMMU`: its
    // look at the dying domains is a set and a domain's own lock, and "unfinished" is three counters)
    let aia = klock::Class::Aia as usize;
    let worker = usize::from(crate::census::path::DEVICE_WORKER);
    let t = |p: usize| crate::census::takes(p, aia, false);
    let (d0, o0) = (t(worker), t(200));
    let ran0 = crate::deferred::stat(361).unwrap_or(0);
    let before = crate::irq::off(crate::census::path_now);
    crate::irq::off(|| crate::census::set_path(200));
    let seen = crate::deferred::DEVICE.completions();
    crate::deferred::queue_device_unit();
    // (a real sleep, lending the worker this thread's priority: the worker runs below it, and a yield would never hand it the hart. A batch of the unit with nothing to
    // do ends no wait, so the wait is bounded by the clock too)
    let t0 = crate::timer::now();
    let limit = crate::timer::cycles_from_ns(5_000_000_000);
    while crate::deferred::stat(361).unwrap_or(0) == ran0
        && crate::timer::now().wrapping_sub(t0) < limit
    {
        crate::deferred::DEVICE
            .wait_completion_until(seen, crate::thread::now_ns().saturating_add(50_000_000));
    }
    let during = crate::irq::off(crate::census::path_now);
    crate::irq::off(|| crate::census::set_path(before));
    if during != 200 {
        return Err(format!(
            "waiting for the worker left the tag {during}, not the call's 200"
        ));
    }
    if crate::deferred::stat(361).unwrap_or(0) == ran0 {
        return Err(String::from(
            "the device worker did not run the unit in 5 s",
        ));
    }
    let (worked, charged) = (t(worker).wrapping_sub(d0), t(200).wrapping_sub(o0));
    if worked == 0 {
        return Err(String::from(
            "the unit took no AIA lock under the path device_worker",
        ));
    }
    if charged != 0 {
        return Err(format!(
            "{charged} takes of AIA by the unit were counted under the call's path"
        ));
    }
    Ok(())
}

/// ORG5: the wrapper of the census path for the shared work every call can run, `object_cleanup`'s around `pay_dying`, counts its entry and puts the tag
/// back. This thread takes the tag 200 (a call's stand-in) and runs it with nothing to do: after it the hart's tag is 200 again and the path has one entry
/// more. (`fp_slow`'s and the slow return's wrappers run only at a trap's entry and return from user mode, and `thread_end`'s runs to the thread's end
/// and puts nothing back: the suite's `incidental_work_has_its_own_paths` reaches those.)
fn census_paths_restore_the_tag() -> Result<(), String> {
    if !crate::census::on() {
        return Ok(());
    }
    let p = usize::from(crate::census::path::OBJECT_CLEANUP);
    let before = crate::irq::off(crate::census::path_now);
    let e0 = crate::census::entries(p);
    crate::irq::off(|| crate::census::set_path(200));
    crate::user::pay_dying_for_test();
    let after = crate::irq::off(crate::census::path_now);
    crate::irq::off(|| crate::census::set_path(before));
    if after != 200 {
        return Err(format!(
            "object_cleanup left the tag {after}, not the call's 200"
        ));
    }
    if crate::census::entries(p) == e0 {
        return Err(String::from("object_cleanup counted no entry of its path"));
    }
    Ok(())
}

pub const TESTS: &[Test] = &[
    ("census_paths_restore_the_tag", census_paths_restore_the_tag),
    (
        "census_device_worker_has_its_own_path",
        census_device_worker_has_its_own_path,
    ),
    ("census_reap_has_its_own_path", census_reap_has_its_own_path),
    (
        "census_reclaim_pass_has_its_own_path",
        census_reclaim_pass_has_its_own_path,
    ),
    (
        "census_path_survives_a_switch",
        census_path_survives_a_switch,
    ),
    (
        "wfi_returns_with_interrupts_masked",
        wfi_returns_with_interrupts_masked,
    ),
    ("rt_threads_take_the_harts", rt_threads_take_the_harts),
    (
        "a_pager_need_is_taken_only_by_its_thread",
        a_pager_need_is_taken_only_by_its_thread,
    ),
    (
        "long_idle_suspends_and_a_short_sleeper_does_not",
        long_idle_suspends_and_a_short_sleeper_does_not,
    ),
    (
        "pack_keeps_light_threads_on_few_harts",
        pack_keeps_light_threads_on_few_harts,
    ),
    (
        "harts_go_offline_and_come_back",
        harts_go_offline_and_come_back,
    ),
    (
        "a_hart_going_offline_waits_for_its_bag",
        a_hart_going_offline_waits_for_its_bag,
    ),
    (
        "a_switch_asked_for_during_a_drain_is_made_before_it_returns",
        a_switch_asked_for_during_a_drain_is_made_before_it_returns,
    ),
    ("harts_come_online", harts_come_online),
    ("ipi_reaches_every_hart", ipi_reaches_every_hart),
    (
        "lock_order_violations_are_detected",
        lock_order_violations_are_detected,
    ),
    (
        "a_wake_preempts_a_lower_priority_hart",
        a_wake_preempts_a_lower_priority_hart,
    ),
    ("user_threads_run_in_parallel", user_threads_run_in_parallel),
    (
        "a_hart_that_holds_the_others_stopped_keeps_its_thread",
        a_hart_that_holds_the_others_stopped_keeps_its_thread,
    ),
    (
        "a_payer_of_a_dying_list_keeps_the_collector_busy",
        a_payer_of_a_dying_list_keeps_the_collector_busy,
    ),
    (
        "teardown_with_threads_on_other_harts",
        teardown_with_threads_on_other_harts,
    ),
    ("unmap_while_siblings_touch", unmap_while_siblings_touch),
    (
        "a_shootdown_reaches_the_harts_the_space_ran_on",
        a_shootdown_reaches_the_harts_the_space_ran_on,
    ),
    (
        "decommit_while_siblings_touch",
        decommit_while_siblings_touch,
    ),
    ("protect_while_siblings_write", protect_while_siblings_write),
    (
        "a_trimmed_kernel_stack_is_gone_from_every_hart",
        a_trimmed_kernel_stack_is_gone_from_every_hart,
    ),
    (
        "kill_a_spinner_on_another_hart",
        kill_a_spinner_on_another_hart,
    ),
    (
        "user_mode_ticks_take_no_timer_ticks",
        user_mode_ticks_take_no_timer_ticks,
    ),
    (
        "user_clock_get_and_yield_take_no_timer_ticks",
        user_clock_get_and_yield_take_no_timer_ticks,
    ),
    (
        "timers_fire_on_every_hart_and_after_one_goes_offline",
        timers_fire_on_every_hart_and_after_one_goes_offline,
    ),
    (
        "cpu_timers_are_late_by_no_more_than_the_interrupt_latency",
        cpu_timers_are_late_by_no_more_than_the_interrupt_latency,
    ),
    (
        "the_cpu_timer_check_fails_when_the_kernel_is_late",
        the_cpu_timer_check_fails_when_the_kernel_is_late,
    ),
    ("smp_churn_stress", smp_churn_stress),
];

/// A thread pinned to the hart whose timer it arms: the timer (the handle in `arg`) is homed on this hart and is due in a millisecond.
fn timer_arm_here(arg: usize) {
    let t = abi::Handle(arg as u64);
    // (not 1 ms: a `timer_set` whose deadline has passed by the time it reads the clock fires in the call, on no hart's tick, and an emulated hart can
    // be held by the host for longer than that between the two readings)
    let _ = crate::user::timers::probe::arm(t, thread::now_ns() + 20 * MS);
}

/// OF1 (INVARIANTS TM1, TM2): a kernel timer object fires on the hart it was armed on, and a timer whose hart goes offline fires all the same, on the hart
/// that took it. Round one: for each hart, a thread pinned to it arms a timer due in 20 ms; the timer is homed on that hart, becomes signalled, and the
/// hart's count of timer-object expiries (`timer_fired`) moved by one and no other hart's did. Round two (two or more harts): a timer is armed on the
/// last hart for 100 ms ahead and the hart goes offline; it is signalled, the offline hart's count did not move and an online hart's did.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn timers_fire_on_every_hart_and_after_one_goes_offline() -> Result<(), String> {
    use crate::user::timers::probe;
    let n = smp::started();
    let fired = |h: usize| percpu::hart(h).timer_fired.load(Ordering::Relaxed);
    let all = || (0..n).map(fired).collect::<alloc::vec::Vec<u64>>();
    for h in 0..n {
        let t = probe::make().map_err(|e| format!("timer_create: {e:?}"))?;
        let before = all();
        let tid = thread::spawn_on("timer_arm", 20, timer_arm_here, t.0 as usize, h);
        thread::join(tid);
        let homed = probe::homed_on(t);
        let fired_in_time = wait_for(100, || probe::signalled(t));
        // (the tick counts its expiries after the timer's lock, which the signal is raised under (OSP7: no `OBJ0` around both), so the count may
        // trail the signal by a moment: the count is read once the total moved, or after a bound)
        let total = before.iter().sum::<u64>();
        wait_for(100, || all().iter().sum::<u64>() > total);
        let after = all();
        probe::close(t);
        if homed != Some(h) {
            return Err(format!("the timer armed on hart {h} is homed on {homed:?}"));
        }
        if !fired_in_time {
            return Err(format!(
                "the 20 ms timer armed on hart {h} did not fire in 100 ms"
            ));
        }
        for i in 0..n {
            let want = before[i] + u64::from(i == h);
            if after[i] != want {
                return Err(format!(
                    "hart {h}'s timer: the expiries run on hart {i} went from {} to {} (wanted {want})",
                    before[i], after[i]
                ));
            }
        }
    }
    if n < 2 {
        return Ok(());
    }
    periodic_timer_taken_on_another_hart(n)?;
    let v = n - 1;
    let t = probe::make().map_err(|e| format!("timer_create: {e:?}"))?;
    let before = all();
    let tid = thread::spawn_on("timer_arm", 20, timer_arm_here_late, t.0 as usize, v);
    thread::join(tid);
    let r = (|| {
        if probe::homed_on(t) != Some(v) {
            return Err(format!("the timer was not armed on hart {v}"));
        }
        thread::hart_set_online(v as u64, false)
            .map_err(|e| format!("hart {v} would not go offline: {e:?}"))?;
        let moved = probe::homed_on(t);
        if moved == Some(v) || moved.is_none() {
            return Err(format!(
                "the timer stayed homed on the offline hart {v}: {moved:?}"
            ));
        }
        if !wait_for(500, || probe::signalled(t)) {
            return Err(format!("the timer of the offline hart {v} did not fire"));
        }
        // (the count trails the signal, as above)
        let total = before.iter().sum::<u64>();
        wait_for(100, || all().iter().sum::<u64>() > total);
        let after = all();
        if after[v] != before[v] {
            return Err(format!("the offline hart {v} ran an expiry"));
        }
        if (0..v).map(|i| after[i] - before[i]).sum::<u64>() != 1 {
            return Err(format!(
                "the expiry did not run on an online hart: {before:?} then {after:?}"
            ));
        }
        Ok(())
    })();
    let back = thread::hart_set_online(v as u64, true);
    probe::close(t);
    r?;
    back.map_err(|e| format!("hart {v} would not come back: {e:?}"))
}

/// The CPU time each CPU-timer spinner had when it saw its timer fire (0: not yet), by hart (OF2).
static CPU_SEEN: [core::sync::atomic::AtomicU64; 8] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 8];
static CPU_STOP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// The longest time (ns) between two looks at the clock that each spinner made while the window was watched, by slot (T385): a spinner that was not run, or that the host
/// did not run, has a gap; the process round's failure line gives them, so that a stop of every hart (equal gaps, all at once) is told from one hart's late interrupt (one gap).
/// Set by each spinner when it first runs (T385): the process round arms its timer only when all of its threads run, as its bound assumes.
static CPU_UP: [core::sync::atomic::AtomicBool; 8] =
    [const { core::sync::atomic::AtomicBool::new(false) }; 8];
/// The clock (ns) at which each spinner saw the expiry counted (T385: with the window's start, how long after the alarm each hart's thread learnt of it).
static CPU_SEEN_AT: [core::sync::atomic::AtomicU64; 8] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 8];
static CPU_GAP: [core::sync::atomic::AtomicU64; 8] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 8];
/// The kernel timer objects' expiries run so far, over every hart, when the spinners started to watch.
/// Set once the base is stored and until the timer is armed, so that a spinner does not take an earlier expiry for the timer's.
static CPU_WATCH: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static CPU_FIRED_BASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn fired_total(n: usize) -> u64 {
    (0..n)
        .map(|h| percpu::hart(h).timer_fired.load(Ordering::Relaxed))
        .sum()
}

/// A thread that runs, and when the kernel's timer objects have fired one more time than `CPU_FIRED_BASE` says, records the CPU time it has then (with its
/// last interval charged) in `CPU_SEEN` at its slot `arg`. It polls an atomic only: no lock, so it adds no delay of its own to what it measures.
fn cpu_spinner(arg: usize) {
    let n = smp::started();
    let mut last = thread::now_ns();
    CPU_UP[arg].store(true, Ordering::Release);
    while !CPU_STOP.load(Ordering::Relaxed) {
        let now = thread::now_ns(); // (a read of the clock: no lock)
        if CPU_WATCH.load(Ordering::Relaxed)
            && now.saturating_sub(last) > CPU_GAP[arg].load(Ordering::Relaxed)
        {
            CPU_GAP[arg].store(now.saturating_sub(last), Ordering::Relaxed);
        }
        last = now;
        let fired = CPU_WATCH.load(Ordering::Relaxed)
            && CPU_SEEN[arg].load(Ordering::Relaxed) == 0
            && fired_total(n) > CPU_FIRED_BASE.load(Ordering::Relaxed);
        // (the pause detector's stamp: a hart shown to have executed nothing is evidence, whatever it had armed. After the look at the
        // count, so that the interrupts that made it true are followed by a stamp before this thread gives its stamp up)
        crate::pause::ran_unbroken();
        if fired {
            CPU_SEEN_AT[arg].store(now, Ordering::Relaxed);
            // (the charge takes this hart's run-queue lock with interrupts off: a wait there is the kernel's, and no stamp may span it)
            crate::pause::unstamp();
            CPU_SEEN[arg].store(thread::charge_and_cpu_ns(), Ordering::Relaxed);
        }
        core::hint::spin_loop();
    }
    crate::pause::unstamp();
}

/// The lateness this check allows a CPU timer: the interrupt's latency, and nothing else (`kcore::cpuclock`: the clock has no slack). A timer interrupt under
/// the emulator arrives within a few hundred microseconds of the programmed time; this is several times that, for a loaded host.
const CPU_TIMER_LATE_MAX: u64 = 4 * MS;

/// Say that a window is taken again because its clock had passed the deadline at the arming (test kernels' serial line).
fn say_passed_at_arming(passed: u32) {
    use core::fmt::Write as _;
    let _ = writeln!(
        crate::console::Console,
        "cpu timers: the CPU clock had passed the deadline when the arming returned; window taken again ({passed})"
    );
}

/// The most windows in a row taken again because the CPU clock had reached the deadline by the time the arming returned: the timer
/// then fires in the call, which the spinners' count does not see, and the window measures nothing.
const PASSED_AT_ARMING_MAX: u32 = 3;

/// The vector configuration every hart is put in before the CPU timers' check: `vill`, the reset state (a reserved `vtype` bit).
///
/// The emulator keys its translated code on the hart's vector configuration (`vtype`, `vill`, whether `vl` is the maximum), with the
/// vector unit off or on, and a hart keeps what was last set on it. The first pass of the expiry under a configuration the emulator
/// has not seen translates the whole path anew, 1 to 3 ms on a loaded host, which the spinner's CPU clock is charged, with no hart
/// stopped and no interrupt late for any witness to see (T284, OD507). Hardware has no such cost.
fn vector_config_reset(_: usize) {
    crate::fp::reset_vector_config();
}

/// One vector configuration on every hart, and one expiry of each CPU clock under it that is not judged for lateness, so that
/// every window the check judges runs code already translated (`vector_config_reset`). No thread that runs afterwards in these
/// tests sets a configuration.
fn warm_the_cpu_expiry() -> Result<(), String> {
    for h in 0..smp::started() {
        thread::join(thread::spawn_on("vec_reset", 20, vector_config_reset, 0, h));
    }
    // (the last hart: the arming reaches it by an inter-hart interrupt, when there is more than one)
    thread_cpu_timer_round(smp::started().min(CPU_SEEN.len()) - 1, None, false)?;
    // (a process's clock: its expiry is a path of its own)
    match joining_window().0 {
        Err(e) if !e.contains(" ns late;") => Err(e),
        _ => Ok(()),
    }
}

/// Round one of the CPU timers' check, on hart `h`: a thread pinned to it spins and a timer on its CPU clock must fire within the bound.
/// `plant`: the hart's inter-hart interrupt handler is held that long (ns) with interrupts off as the timer is armed, so that the kernel is late.
/// `judged`: whether the lateness is held to the bound (`false`: the warm-up, which only asks that the timer fires, and not early).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn thread_cpu_timer_round(h: usize, plant: Option<u64>, judged: bool) -> Result<(), String> {
    use crate::user::timers::probe;
    use kcore::timer::CpuSubject;
    let n = smp::started().min(CPU_SEEN.len());
    let step = 5 * MS;
    let seen_here = &CPU_SEEN[h];
    // (T345: the spinner's CPU time is the guest's clock while it runs, so a stop of the host's vCPU threads inside the window is charged to it and reads as a late
    // interrupt. A window that a pause covered, two harts' interrupts more than the bound late inside it, is taken again, at most three in a row (`kcore::pause`,
    // as `harts_go_offline_and_come_back`; or one hart shown not to have run by the spinner's stamps, OD500); no heartbeat, which would arm every hart 1 ms ahead and hide a CPU alarm that a hart took late on its own.)
    let mut rs = kcore::pause::Resampler::new();
    let mut passed = 0;
    loop {
        let t = probe::make().map_err(|e| format!("timer_create: {e:?}"))?;
        CPU_STOP.store(false, Ordering::SeqCst);
        CPU_WATCH.store(false, Ordering::SeqCst);
        seen_here.store(0, Ordering::SeqCst);
        CPU_GAP[h].store(0, Ordering::SeqCst);
        let tid = thread::spawn_on("cpu_spin", 20, cpu_spinner, h, h);
        thread::sleep_ns(2 * MS); // (it runs)
        CPU_FIRED_BASE.store(fired_total(n), Ordering::SeqCst);
        CPU_WATCH.store(true, Ordering::SeqCst);
        thread::charge_running();
        let deadline = thread::cpu_ns(tid) + step;
        let n0 = thread::now_ns();
        if let Some(ns) = plant {
            crate::smp::LATE_PLANT_NS.store(ns, Ordering::SeqCst);
            crate::smp::send_ipi(h, percpu::IPI_LATE_PLANT);
        }
        let armed = probe::arm_cpu(t, CpuSubject::Thread(tid), deadline);
        thread::charge_running();
        if armed.is_ok() && thread::cpu_ns(tid) >= deadline && passed < PASSED_AT_ARMING_MAX {
            // (the host held this thread between reading the clock and arming)
            passed += 1;
            say_passed_at_arming(passed);
            CPU_STOP.store(true, Ordering::SeqCst);
            thread::join(tid);
            probe::close(t);
            continue;
        }
        let seen = wait_for(100, || seen_here.load(Ordering::SeqCst) != 0);
        let n1 = thread::now_ns();
        CPU_STOP.store(true, Ordering::SeqCst);
        thread::join(tid);
        probe::close(t);
        armed.map_err(|e| format!("timer_set on a CPU clock: {e:?}"))?;
        if !seen {
            return Err(format!(
                "the timer for {step} ns of CPU time on hart {h} did not fire in 100 ms; armed (us from now):{}; harts late now (us): {:?}",
                crate::pause::armed_report(),
                crate::pause::overdue_now()
            ));
        }
        let at = seen_here.load(Ordering::SeqCst);
        if !judged && at >= deadline {
            break; // (an early timer falls through: it fails in the warm-up too)
        }
        // (T345: the spinner is charged the time the host did not run its hart, so what its own hart was paused inside the window comes off the lateness; a
        // hart taken late by the host once, 4.4 ms of 5.65 ms late, is not two harts, which is all the retake below excuses)
        let own_pause_ns = crate::pause::paused_on(h, n0, n1) * 1000;
        let bad =
            at < deadline || at - deadline - own_pause_ns.min(at - deadline) > CPU_TIMER_LATE_MAX;
        let pause = match crate::pause::covering(n0, n1, CPU_TIMER_LATE_MAX / 1000) {
            kcore::pause::Cover::Pause { hart, late_us } => Some((hart, late_us)),
            _ => None,
        };
        let verdict = if bad && at >= deadline {
            rs.judge(pause, CPU_TIMER_LATE_MAX / 1000)
        } else {
            kcore::pause::Verdict::Keep
        };
        match verdict {
            kcore::pause::Verdict::Retake { hart, late_us } => {
                crate::pause::report(
                    "cpu_timers_are_late_by_no_more_than_the_interrupt_latency",
                    hart,
                    late_us,
                );
                continue;
            }
            kcore::pause::Verdict::GiveUp { hart, late_us } => {
                crate::pause::report(
                    "cpu_timers_are_late_by_no_more_than_the_interrupt_latency",
                    hart,
                    late_us,
                );
            }
            kcore::pause::Verdict::Keep => {}
        }
        if bad {
            // (what tells a host pause from the kernel taking the alarm late: the harts' interrupts that were late inside the window, and what each has armed now)
            return Err(format!(
                "the thread on hart {h} had run {at} ns when its timer was seen to fire, the deadline was {deadline} ({} ns {}); windows taken again for a host pause: {}; \
                 host paused in the window (us, summed): {}; on hart {h} (taken off the lateness): {}; armed (us from now):{}; harts late now (us): {:?}; the window was {} us; the spinner's longest gap between two looks at the clock: {} us",
                at.abs_diff(deadline),
                if at < deadline { "early" } else { "late" },
                rs.retaken,
                crate::pause::paused_in(n0, n1),
                own_pause_ns / 1000,
                crate::pause::armed_report(),
                crate::pause::overdue_now(),
                n1.saturating_sub(n0) / 1000,
                CPU_GAP[h].load(Ordering::SeqCst) / 1000
            ));
        }
        break;
    }
    Ok(())
}

/// The check's windows are judged with the pause detector's witness (`pause::witness`): a hart that the host did not run, with no
/// timer interrupt armed, leaves no late one behind, only the stamps of the thread that spins on it.
fn cpu_timers_are_late_by_no_more_than_the_interrupt_latency() -> Result<(), String> {
    witnessed(cpu_timer_rounds)
}

/// The control of the check above: the kernel 10 ms late at taking the arming on a hart fails it, with no window excused: a witness
/// that took the held handler for a host stop would take the window again. Tried a few times, since a real pause may take one again,
/// and a timer interrupt late inside the hold comes off the lateness.
fn the_cpu_timer_check_fails_when_the_kernel_is_late() -> Result<(), String> {
    let h = smp::started().min(CPU_SEEN.len()) - 1;
    if h == 0 {
        return Ok(()); // (one hart: no other hart to hold)
    }
    let mut last = String::new();
    for _ in 0..5 {
        let r = witnessed(|| thread_cpu_timer_round(h, Some(10 * MS), true));
        crate::smp::LATE_PLANT_NS.store(crate::smp::LATE_PLANT_DEFAULT_NS, Ordering::SeqCst);
        match r {
            Err(e)
                if e.contains(" ns late)")
                    && e.contains("windows taken again for a host pause: 0;") =>
            {
                return Ok(())
            }
            Err(e) => last = e,
            Ok(()) => last = String::from("the check passed"),
        }
    }
    Err(format!(
        "a timer armed 10 ms late by the kernel never failed the check with no window excused; the last try: {last}"
    ))
}

fn witnessed(check: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    crate::pause::witness(60_000 * MS);
    let r = check();
    crate::pause::witness(0);
    r
}

/// OF2 (SYSCALLS.md "CPU clocks"; INVARIANTS TM3): a timer on a thread's CPU clock fires when the thread has run for its deadline, no earlier and late by no more
/// than the interrupt latency; one on a process's CPU clock counts every thread of the process and is late by no more than one latency per thread that
/// runs it at once. Round one, for each hart: a thread pinned to it spins, the timer is armed from the checking thread (on another hart, when there is one:
/// the arming reaches the spinner's hart with an IPI) for 5 ms of its CPU time. Round two: one thread per hart in a process with a CPU clock, one timer for 20
/// ms of the process's CPU time. The figures come from the spinner itself, read when it sees the expiry counted (no lock).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn cpu_timer_rounds() -> Result<(), String> {
    use crate::user::timers::probe;
    use kcore::timer::CpuSubject;
    let n = smp::started().min(CPU_SEEN.len());
    let step = 5 * MS;
    warm_the_cpu_expiry()?;
    for h in 0..n {
        thread_cpu_timer_round(h, None, true)?;
    }
    // the process: one thread per hart
    let table = thread::clock_table();
    let tag = table
        .alloc()
        .ok_or_else(|| String::from("no clock record"))?;
    CPU_STOP.store(false, Ordering::SeqCst);
    CPU_WATCH.store(false, Ordering::SeqCst);
    for slot in CPU_SEEN.iter() {
        slot.store(0, Ordering::SeqCst);
    }
    for up in CPU_UP.iter() {
        up.store(false, Ordering::SeqCst);
    }
    let tids: alloc::vec::Vec<_> = (0..n)
        .map(|h| {
            table.thread_started(tag);
            thread::spawn_free_clocked("cpu_spin", 20, cpu_spinner, h, tag)
        })
        .collect();
    let r = (|| {
        // (the same retake as the thread round: a window that a host pause covered is taken again, at most three in a row, the spinners running on)
        let mut rs = kcore::pause::Resampler::new();
        // (T385: the bound is for n threads that run: a thread the scheduler has queued behind another while an idle hart has not yet been woken for it (each hop of
        // the hand-on, an inter-hart interrupt and a hart to run, took 5 to 15 ms in the gate's runs, host-loaded) is not running when the clock is read, and the
        // process's clock then runs at n-1 threads' rate for that long; the placement is the scheduler's own tests', so the window begins when every thread runs)
        if !wait_for(200, || (0..n).all(|h| CPU_UP[h].load(Ordering::Acquire))) {
            return Err(format!(
                "the threads of the process did not all start running in 200 ms; started: {:?}",
                (0..n)
                    .map(|h| CPU_UP[h].load(Ordering::SeqCst))
                    .collect::<alloc::vec::Vec<_>>()
            ));
        }
        let mut passed = 0;
        loop {
            let t = probe::make().map_err(|e| format!("timer_create: {e:?}"))?;
            CPU_WATCH.store(false, Ordering::SeqCst);
            thread::sleep_ns(2 * MS);
            // (cleared after the sleep: a spinner that saw the last window's count just before the watch ended has stored by now)
            for slot in CPU_SEEN.iter().chain(CPU_GAP.iter()) {
                slot.store(0, Ordering::SeqCst);
            }
            CPU_FIRED_BASE.store(fired_total(n), Ordering::SeqCst);
            CPU_WATCH.store(true, Ordering::SeqCst);
            thread::charge_running();
            let deadline = thread::cpu_source().process_cpu(tag).unwrap_or(0) + 4 * step;
            let n0 = thread::now_ns();
            let armed = probe::arm_cpu(t, CpuSubject::Process(tag), deadline);
            thread::charge_running();
            if armed.is_ok()
                && thread::cpu_source().process_cpu(tag).unwrap_or(0) >= deadline
                && passed < PASSED_AT_ARMING_MAX
            {
                passed += 1;
                say_passed_at_arming(passed);
                probe::close(t);
                continue;
            }
            let all = wait_for(200, || {
                (0..n).all(|h| CPU_SEEN[h].load(Ordering::SeqCst) != 0)
            });
            let n1 = thread::now_ns();
            probe::close(t);
            armed.map_err(|e| format!("timer_set on a process CPU clock: {e:?}"))?;
            if !all {
                return Err(format!(
                    "the timer for {} ns of the process's CPU time did not fire in 200 ms",
                    4 * step
                ));
            }
            let total: u64 = (0..n).map(|h| CPU_SEEN[h].load(Ordering::SeqCst)).sum();
            // (the threads read their figures one after another, each after the expiry: the sum is never below the deadline)
            // (T345: each thread is charged what the host did not run its hart for, so the pauses of the harts come off the lateness)
            let paused_ns = crate::pause::paused_in(n0, n1) * 1000;
            let bound = n as u64 * CPU_TIMER_LATE_MAX;
            let bad =
                total < deadline || total - deadline - paused_ns.min(total - deadline) > bound;
            let pause = match crate::pause::covering(n0, n1, CPU_TIMER_LATE_MAX / 1000) {
                kcore::pause::Cover::Pause { hart, late_us } => Some((hart, late_us)),
                _ => None,
            };
            let verdict = if bad && total >= deadline {
                rs.judge(pause, CPU_TIMER_LATE_MAX / 1000)
            } else {
                kcore::pause::Verdict::Keep
            };
            match verdict {
                kcore::pause::Verdict::Retake { hart, late_us } => {
                    crate::pause::report(
                        "cpu_timers_are_late_by_no_more_than_the_interrupt_latency",
                        hart,
                        late_us,
                    );
                    continue;
                }
                kcore::pause::Verdict::GiveUp { hart, late_us } => {
                    crate::pause::report(
                        "cpu_timers_are_late_by_no_more_than_the_interrupt_latency",
                        hart,
                        late_us,
                    );
                }
                kcore::pause::Verdict::Keep => {}
            }
            if bad {
                return Err(format!(
                    "the process had run {total} ns across {n} threads when its timer was seen to fire, the deadline was {deadline} ({} ns {}; the bound is {bound} ns late, after {} us of host pause); \
                     windows taken again for a host pause: {}; armed (us from now):{}; harts late now (us): {:?}; the window was {} us; \
                     (T385) each thread's CPU time at its look (ns): {:?}; its longest gap between two looks at the clock (us): {:?}; timer interrupts taken by each hart so far: {:?}; \
                     paused in the window, by hart (us): {:?}; each thread saw the expiry this long after the window began (us): {:?}",
                    total.abs_diff(deadline),
                    if total < deadline { "early" } else { "late" },
                    paused_ns / 1000,
                    rs.retaken,
                    crate::pause::armed_report(),
                    crate::pause::overdue_now(),
                    n1.saturating_sub(n0) / 1000,
                    (0..n).map(|h| CPU_SEEN[h].load(Ordering::SeqCst)).collect::<alloc::vec::Vec<_>>(),
                    (0..n).map(|h| CPU_GAP[h].load(Ordering::SeqCst) / 1000).collect::<alloc::vec::Vec<_>>(),
                    (0..n).map(|h| percpu::hart(h).timer_ticks.load(Ordering::Relaxed)).collect::<alloc::vec::Vec<_>>(),
                    (0..n).map(|h| crate::pause::paused_on(h, n0, n1)).collect::<alloc::vec::Vec<_>>(),
                    (0..n).map(|h| CPU_SEEN_AT[h].load(Ordering::SeqCst).saturating_sub(n0) / 1000).collect::<alloc::vec::Vec<_>>()
                ));
            }
            return Ok(());
        }
    })();
    CPU_STOP.store(true, Ordering::SeqCst);
    for tid in tids {
        thread::join(tid);
        table.thread_ended(tag);
    }
    table.free(tag);
    r.and_then(|()| {
        if n >= 2 {
            a_thread_that_joins_the_process_mid_wait_does_not_make_its_timer_late()
        } else {
            Ok(())
        }
    })
}

/// OF2, review finding 1: a process timer is armed for the time left divided by the threads running it then; a thread that joins the process meanwhile, on
/// another hart, makes the clock run faster than that, and the timer must still fire within the latency of the instant the clock reaches the deadline (not at
/// the instant the arming computed). One thread runs, the timer is set for 40 ms of the process's CPU time, a second thread joins after about 10 ms: the clock
/// reaches the deadline after about 25 ms of wall time (the arming said 40), so a timer that waited for the arming's time would be 15 ms late in wall time and
/// the two threads would have run 30 ms more than the deadline between them.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn a_thread_that_joins_the_process_mid_wait_does_not_make_its_timer_late() -> Result<(), String> {
    let mut rs = kcore::pause::Resampler::new();
    loop {
        let (r, n0, n1) = joining_window();
        let Err(e) = r else { return Ok(()) };
        if !e.contains(" ns late;") {
            return Err(e);
        }
        let pause = match crate::pause::covering(n0, n1, CPU_TIMER_LATE_MAX / 1000) {
            kcore::pause::Cover::Pause { hart, late_us } => Some((hart, late_us)),
            _ => None,
        };
        match rs.judge(pause, CPU_TIMER_LATE_MAX / 1000) {
            kcore::pause::Verdict::Retake { hart, late_us } => crate::pause::report(
                "cpu_timers_are_late_by_no_more_than_the_interrupt_latency",
                hart,
                late_us,
            ),
            _ => return Err(e),
        }
    }
}

/// One window of the check above: what it found, and the window (ns; empty when it failed before the timer was armed).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn joining_window() -> (Result<(), String>, u64, u64) {
    let (mut n0, mut n1) = (0, 0);
    use crate::user::timers::probe;
    use kcore::timer::CpuSubject;
    let table = thread::clock_table();
    let Some(tag) = table.alloc() else {
        return (Err(String::from("no clock record")), 0, 0);
    };
    CPU_STOP.store(false, Ordering::SeqCst);
    CPU_WATCH.store(false, Ordering::SeqCst);
    for slot in CPU_SEEN.iter() {
        slot.store(0, Ordering::SeqCst);
    }
    let mut tids = alloc::vec::Vec::new();
    let r = (|| {
        let t = probe::make().map_err(|e| format!("timer_create: {e:?}"))?;
        table.thread_started(tag);
        tids.push(thread::spawn_free_clocked(
            "cpu_spin",
            20,
            cpu_spinner,
            0,
            tag,
        ));
        thread::sleep_ns(2 * MS);
        CPU_FIRED_BASE.store(fired_total(smp::started()), Ordering::SeqCst);
        CPU_WATCH.store(true, Ordering::SeqCst);
        thread::charge_running();
        let deadline = thread::cpu_source().process_cpu(tag).unwrap_or(0) + 40 * MS;
        n0 = thread::now_ns();
        let armed = probe::arm_cpu(t, CpuSubject::Process(tag), deadline);
        thread::sleep_ns(10 * MS);
        table.thread_started(tag);
        tids.push(thread::spawn_free_clocked(
            "cpu_spin",
            20,
            cpu_spinner,
            1,
            tag,
        ));
        let both = wait_for(200, || {
            (0..2).all(|h| CPU_SEEN[h].load(Ordering::SeqCst) != 0)
        });
        n1 = thread::now_ns();
        CPU_STOP.store(true, Ordering::SeqCst);
        probe::close(t);
        armed.map_err(|e| format!("timer_set on a process CPU clock: {e:?}"))?;
        if !both {
            return Err(String::from(
                "the process's timer did not fire in 200 ms with a thread that joined mid-wait",
            ));
        }
        let total: u64 = (0..2).map(|h| CPU_SEEN[h].load(Ordering::SeqCst)).sum();
        let paused_ns = crate::pause::paused_in(n0, n1) * 1000; // (T345, as above)
        if total < deadline
            || total - deadline - paused_ns.min(total - deadline) > 2 * CPU_TIMER_LATE_MAX
        {
            return Err(format!(
                "the process had run {total} ns across its two threads when its timer was seen to fire, the deadline was {deadline} ({} ns {}; the bound is {} ns late, after {} us of host pause)",
                total.abs_diff(deadline),
                if total < deadline { "early" } else { "late" },
                2 * CPU_TIMER_LATE_MAX,
                paused_ns / 1000
            ));
        }
        Ok(())
    })();
    CPU_STOP.store(true, Ordering::SeqCst);
    for tid in tids {
        thread::join(tid);
        table.thread_ended(tag);
    }
    table.free(tag);
    (r, n0, n1)
}

/// A periodic timer set on the last hart and taken from hart 0 fires its next period on hart 0, whose hardware timer the take armed (the home hart idle: it
/// would sleep through the period otherwise).
fn periodic_timer_taken_on_another_hart(n: usize) -> Result<(), String> {
    use crate::user::timers::probe;
    let t = probe::make().map_err(|e| format!("timer_create: {e:?}"))?;
    let r = (|| {
        let tid = thread::spawn_on("timer_arm", 20, timer_arm_periodic, t.0 as usize, n - 1);
        thread::join(tid);
        if !wait_for(100, || probe::signalled(t)) {
            return Err(String::from("the periodic timer did not fire on its hart"));
        }
        let tid = thread::spawn_on("timer_take", 20, timer_take_here, t.0 as usize, 0);
        thread::join(tid);
        if probe::homed_on(t) != Some(0) {
            return Err(format!(
                "a take on hart 0 left the timer homed on {:?}",
                probe::homed_on(t)
            ));
        }
        if !wait_for(100, || probe::signalled(t)) {
            return Err(String::from(
                "the periodic timer did not fire again after a take on another hart",
            ));
        }
        Ok(())
    })();
    probe::close(t);
    r
}

fn timer_arm_periodic(arg: usize) {
    let t = abi::Handle(arg as u64);
    let _ = crate::user::timers::probe::arm_every(t, thread::now_ns() + 2 * MS, 5 * MS);
}

fn timer_take_here(arg: usize) {
    let _ = crate::user::timers::probe::take(abi::Handle(arg as u64));
}

/// `timer_arm_here`, for a timer due 100 ms ahead (long enough for its hart to go offline first).
fn timer_arm_here_late(arg: usize) {
    let t = abi::Handle(arg as u64);
    let _ = crate::user::timers::probe::arm(t, thread::now_ns() + 100 * MS);
}

/// Wait up to `ms` milliseconds for `ready`.
fn wait_for(ms: u64, mut ready: impl FnMut() -> bool) -> bool {
    for _ in 0..ms {
        if ready() {
            return true;
        }
        thread::sleep_ns(MS);
    }
    ready()
}

#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn harts_come_online() -> Result<(), String> {
    let n = smp::started();
    if smp::online() != n {
        return Err(format!(
            "{} of {n} started harts came online",
            smp::online()
        ));
    }
    // each hart has its own record: distinct addresses, the index it was given
    for i in 0..n {
        let h = percpu::hart(i);
        if h.index.load(Ordering::Relaxed) != i {
            return Err(format!(
                "hart {i} has index {}",
                h.index.load(Ordering::Relaxed)
            ));
        }
        for j in 0..i {
            if core::ptr::eq(h, percpu::hart(j)) {
                return Err(format!("harts {i} and {j} share a record"));
            }
            if h.hart_id.load(Ordering::Relaxed) == percpu::hart(j).hart_id.load(Ordering::Relaxed)
            {
                return Err(format!("harts {i} and {j} share SBI id"));
            }
        }
    }
    // each secondary saw its own record's address in `tp` when it bound itself
    for i in 1..n {
        let h = percpu::hart(i);
        if h.tp_seen.load(Ordering::Relaxed) != h as *const percpu::PerHart as usize {
            return Err(format!(
                "hart {i} bound tp to {:#x}",
                h.tp_seen.load(Ordering::Relaxed)
            ));
        }
    }
    if !smp::stack_canaries_intact() {
        return Err(String::from(
            "a hart's boot stack overflowed into its canary",
        ));
    }
    // the calling hart's `tp` is its own record
    let me = percpu::this();
    if !(0..n).any(|i| core::ptr::eq(me, percpu::hart(i))) {
        return Err(String::from("tp is not one of the hart records"));
    }
    // (no hart has a periodic timer any more, L13: the timer tests are `idle_harts_take_no_timer_ticks` and the one-shot checks)
    Ok(())
}

#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn ipi_reaches_every_hart() -> Result<(), String> {
    let n = smp::started();
    for i in 1..n {
        let h = percpu::hart(i);
        let before = h.ipis.load(Ordering::SeqCst);
        smp::send_ipi(i, percpu::IPI_RESCHED);
        if !wait_for(1000, || h.ipis.load(Ordering::SeqCst) > before) {
            return Err(format!("hart {i} did not take the IPI"));
        }
        if h.pending.load(Ordering::SeqCst) != 0 {
            return Err(format!("hart {i} left its pending bits set"));
        }
    }
    // a second round, all at once: every hart counts at least one more
    let before: alloc::vec::Vec<u64> = (0..n)
        .map(|i| percpu::hart(i).ipis.load(Ordering::SeqCst))
        .collect();
    for i in 1..n {
        smp::send_ipi(i, percpu::IPI_RESCHED);
    }
    for (i, &was) in before.iter().enumerate().skip(1) {
        let h = percpu::hart(i);
        if !wait_for(1000, || h.ipis.load(Ordering::SeqCst) > was) {
            return Err(format!("hart {i} missed the second IPI"));
        }
    }
    // no interrupt storm afterwards (a software interrupt that is never cleared would re-fire
    // for ever and starve the timer): the counts hold still and the timers keep running
    let after: alloc::vec::Vec<(u64, u64)> = (0..n)
        .map(|i| {
            let h = percpu::hart(i);
            (
                h.ipis.load(Ordering::SeqCst),
                h.timer_ticks.load(Ordering::SeqCst),
            )
        })
        .collect();
    thread::sleep_ns(30 * MS);
    for (i, &(ipis, ticks)) in after.iter().enumerate().skip(1) {
        let h = percpu::hart(i);
        if h.ipis.load(Ordering::SeqCst) != ipis {
            return Err(format!("hart {i} keeps taking IPIs nobody sent"));
        }
        if h.timer_ticks.load(Ordering::SeqCst) > ticks + 3 {
            return Err(format!(
                "hart {i} takes timer interrupts nobody asked for after the IPIs"
            ));
        }
    }
    // PL6: the interrupts above were messages to the harts' IMSIC files; the firmware's IPI extension was never called
    if crate::arch::sbi::ipi_calls() != 0 {
        return Err(format!(
            "{} calls were made to the SBI IPI extension",
            crate::arch::sbi::ipi_calls()
        ));
    }
    Ok(())
}

/// The order test's failure text (out of line: the formatting's temporaries stay out of the loop's frame, KT13).
#[cold]
#[inline(never)]
fn order_mismatch(
    held: crate::lockcheck::Class,
    probe: crate::lockcheck::Class,
    instance: u32,
    legal: bool,
) -> String {
    format!(
        "holding {held:?} 0, taking {probe:?} {instance}: expected flagged={}",
        !legal
    )
}

/// The order test's count line, on the serial log (out of line, as above).
#[inline(never)]
fn order_count(probes: u32, classes: u32, flagged: u32) {
    use core::fmt::Write as _;
    let _ = writeln!(
        crate::console::Console,
        "lock order: {probes} ordered pairs of {classes} classes probed, {flagged} flagged"
    );
}

/// Every ordered pair of the classes (SCHED-SMP-SPEC 3.3, T85 (3)), generated from `Class::ALL`: holding one at instance 0, taking
/// another at instance 0, and for a class held two at a time a second instance above the first. The expected answer is the table
/// (a later class, a reentrant class again, a greater instance of a class that allows two); the take goes through the kernel's own
/// path for HEAP and UART and through the checker for the rest (the same pairs are proved on the host, `klock/tests/order.rs`).
/// Returns how many were probed and how many the checker flagged. (A frame of its own: KT13.)
#[inline(never)]
fn probe_every_pair() -> Result<(u32, u32), String> {
    use crate::lockcheck::{order_check, Class};
    let mut probes = 0u32;
    let mut flagged = 0u32;
    for &held in &Class::ALL {
        for &probe in &Class::ALL {
            let instances: &[u32] = if probe == held && probe.allows_two() {
                &[0, 1]
            } else {
                &[0]
            };
            for &instance in instances {
                let legal = probe > held
                    || (probe == held
                        && (probe.reentrant() || (probe.allows_two() && instance > 0)));
                let bad = order_check(held, probe, instance);
                if bad == legal {
                    return Err(order_mismatch(held, probe, instance, legal));
                }
                probes += 1;
                flagged += u32::from(bad);
            }
        }
    }
    Ok((probes, flagged))
}

fn lock_order_violations_are_detected() -> Result<(), String> {
    use crate::lockcheck::Class;
    let (probes, flagged) = probe_every_pair()?;
    let n = Class::ALL.len() as u32;
    let two = Class::ALL.iter().filter(|c| c.allows_two()).count() as u32;
    let reentrant = Class::ALL.iter().filter(|c| c.reentrant()).count() as u32;
    // (every descending pair, and every class taken again at the same instance unless it is reentrant)
    let want = n * (n - 1) / 2 + (n - reentrant);
    order_count(probes, n, flagged);
    if probes != n * n + two || flagged != want {
        return Err(order_short(probes, flagged, want));
    }
    let real = crate::lockcheck::VIOLATIONS.load(Ordering::SeqCst);
    if real != 0 {
        return Err(order_real(real));
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn order_short(probes: u32, flagged: u32, want: u32) -> String {
    format!("{probes} pairs probed, {flagged} flagged; the table flags {want}")
}

#[cold]
#[inline(never)]
fn order_real(real: u32) -> String {
    format!("{real} lock-order violations in the real run so far")
}

static STOP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static SPINNERS_UP: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static HI_DONE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static HI_ON_SECONDARY: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

fn low_spinner(_: usize) {
    SPINNERS_UP.fetch_add(1, Ordering::SeqCst);
    while !STOP.load(Ordering::Relaxed) {
        core::hint::spin_loop();
    }
}

fn high_runner(_: usize) {
    // (a bit for the trial, `HI_DONE` of the ones before it, if this one ran on a secondary hart)
    if percpu::this().index.load(Ordering::Relaxed) != 0 {
        HI_ON_SECONDARY.fetch_or(1 << HI_DONE.load(Ordering::SeqCst), Ordering::SeqCst);
    }
    HI_DONE.fetch_add(1, Ordering::SeqCst);
}

/// Low-priority spinners occupy every secondary hart; a higher-priority thread woken from the
/// boot hart (which is busy with a still higher one) must displace one of them: the hart is
/// told by a reschedule IPI and the thread runs there.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn a_wake_preempts_a_lower_priority_hart() -> Result<(), String> {
    let n = smp::started();
    if n < 2 || thread::class_name() != "fixed-priority" {
        return Ok(()); // (priorities mean nothing to the round-robin class)
    }
    const TRIALS: usize = 12;
    STOP.store(false, Ordering::SeqCst);
    SPINNERS_UP.store(0, Ordering::SeqCst);
    HI_DONE.store(0, Ordering::SeqCst);
    HI_ON_SECONDARY.store(0, Ordering::SeqCst);
    let spinners: alloc::vec::Vec<_> = (1..n)
        .map(|_| thread::spawn_free("low-spinner", 3, low_spinner, 0))
        .collect();
    let ipis_before: u64 = (1..n)
        .map(|i| percpu::hart(i).resched_ipis.load(Ordering::SeqCst))
        .sum();
    // wait (spinning: this thread must keep hart 0 busy) until every secondary runs a spinner
    let mut spins = 0u64;
    while SPINNERS_UP.load(Ordering::SeqCst) < n - 1 {
        spins += 1;
        if spins > 200_000_000 {
            STOP.store(true, Ordering::SeqCst);
            return Err(format!(
                "the spinners never got onto the other harts ({} of {} up; joined {}; ticks {:?}; resched ipis {:?}; running {:?})",
                SPINNERS_UP.load(Ordering::SeqCst),
                n - 1,
                thread::joined(),
                (0..n).map(|i| percpu::hart(i).timer_ticks.load(Ordering::SeqCst)).collect::<alloc::vec::Vec<_>>(),
                (0..n).map(|i| percpu::hart(i).resched_ipis.load(Ordering::SeqCst)).collect::<alloc::vec::Vec<_>>(),
                spinners.iter().map(|&t| thread::debug_state(t)).collect::<alloc::vec::Vec<_>>()
            ));
        }
        core::hint::spin_loop();
    }
    let mut highs = alloc::vec::Vec::new();
    for _ in 0..TRIALS {
        // (the precondition of a trial: every secondary hart is back on its spinner. `HI_DONE` is raised by the woken thread before it exits, so the next trial's wake
        // would otherwise find the hart still running the last one, at its own priority: nothing to displace, so the thread waits in the queue of this hart, where the
        // real-time throttle (NM1: this thread has run the hart's real-time band for `RT_HART_MAX` of a window, and a normal-band thread is queued here) gives
        // it the hart for a slice before the secondary pulls it)
        let mut settled = 0u64;
        while !(1..n).all(|i| {
            let r = percpu::hart(i).running.load(Ordering::SeqCst);
            spinners.contains(&r)
        }) {
            settled += 1;
            if settled > 200_000_000 {
                STOP.store(true, Ordering::SeqCst);
                return Err(String::from(
                    "a secondary hart did not go back to its spinner after a woken thread ended",
                ));
            }
            core::hint::spin_loop();
        }
        let before = HI_DONE.load(Ordering::SeqCst);
        highs.push(thread::spawn_free("high", 20, high_runner, 0));
        let mut waited = 0u64;
        while HI_DONE.load(Ordering::SeqCst) == before {
            waited += 1;
            if waited > 200_000_000 {
                STOP.store(true, Ordering::SeqCst);
                return Err(String::from(
                    "a higher-priority thread never ran: nothing displaced a spinner",
                ));
            }
            core::hint::spin_loop();
        }
    }
    STOP.store(true, Ordering::SeqCst);
    for t in spinners.into_iter().chain(highs) {
        thread::join(t);
    }
    let ran_on_secondary = HI_ON_SECONDARY.load(Ordering::SeqCst);
    let on_secondary = ran_on_secondary.count_ones() as usize;
    if on_secondary != TRIALS {
        return Err(format!(
            "only {on_secondary} of {TRIALS} woken threads ran on a secondary hart (the trials that did, as bits: {ran_on_secondary:#b})"
        ));
    }
    let ipis: u64 = (1..n)
        .map(|i| percpu::hart(i).resched_ipis.load(Ordering::SeqCst))
        .sum::<u64>()
        - ipis_before;
    // (one reschedule IPI per wake, except that the secondary's own tick may take the woken thread first: the pull at a tick
    // is as good a way to displace the spinner, and the IPI it makes redundant is then not sent)
    if ipis < (TRIALS as u64) * 2 / 3 {
        return Err(format!("{ipis} reschedule IPIs for {TRIALS} wake-ups"));
    }
    Ok(())
}

/// The right to stop the other harts is the hart's: a switch asked for meanwhile (a wake the reading's own section ends with) waits for the end of the hold, or the
/// thread that runs next on the hart asks for the right again and finds the hart its owner (red run 48607347662: `a hart stopping the others, stopping them again`).
/// A switch is asked for by hand here, and the preemption point must leave it owed while the others are held and take it after.
fn a_hart_that_holds_the_others_stopped_keeps_its_thread() -> Result<(), String> {
    let was = crate::irq::save_and_disable();
    let me = percpu::this();
    let stopped = crate::quiesce::stop_others();
    me.need_resched.store(true, Ordering::Relaxed);
    thread::preempt_point();
    let kept = me.need_resched.load(Ordering::Relaxed);
    drop(stopped);
    // (the first point after the hold takes the switch that was owed)
    thread::preempt_point();
    // (the point may have switched, and the thread resumed on another hart: its own flag is this hart's now)
    let taken = !percpu::this().need_resched.load(Ordering::Relaxed);
    crate::irq::restore(was);
    if !kept {
        return Err(String::from(
            "a hart that held the others stopped took the switch a wake asked for",
        ));
    }
    if !taken {
        return Err(String::from(
            "the switch owed during the hold was not taken at the first point after it",
        ));
    }
    Ok(())
}

/// A destruction's body is counted as ended when the payer takes it out for its owner's cleanup, which then runs with no lock held: while a thread pays a dying list at
/// all, `collector::busy` says so, or a leak check that waits for it reads the books in the middle of a cleanup (red runs of `no_process_or_vmo_survives_init`).
fn a_payer_of_a_dying_list_keeps_the_collector_busy() -> Result<(), String> {
    if !thread::paying_enter() {
        return Err(String::from("this thread was paying already"));
    }
    let during = crate::user::collector::busy();
    thread::paying_leave();
    if !during {
        return Err(String::from(
            "a thread that pays a list left the collector idle",
        ));
    }
    Ok(())
}

/// How many 1 ms sleeps `user_threads_run_in_parallel` waits for both spinners to reach their spin (a failure, not a hang).
const SPINNER_WAIT_TICKS: u32 = 2_000;

/// Wait until two more spinners than `before` have said they reached their spin (a frame of its own).
#[inline(never)]
fn wait_for_two_spinners(before: u64) -> bool {
    for _ in 0..SPINNER_WAIT_TICKS {
        if smp::SPINNERS_READY.load(Ordering::SeqCst) >= before + 2 {
            return true;
        }
        thread::sleep_ns(MS);
    }
    false
}

/// Two user processes, free to run anywhere, spin in user mode: at some moment two harts were in
/// user mode at the same time (the kernel counts the harts in user mode; recorded hart ids would
/// only show migration). The window starts when both have said they are at their spin (`debug_stat`
/// 455): before it a process demand-faults its start-up pages, and on a loaded host that took more
/// than the whole window (T284: `a` still in one page fault 58 ms after taking it).
fn user_threads_run_in_parallel() -> Result<(), String> {
    use crate::user;
    let n = smp::started();
    if n < 2 {
        return Ok(());
    }
    let before = smp::SPINNERS_READY.load(Ordering::SeqCst);
    let spinners = start_two_spinners()?;
    let ready = wait_for_two_spinners(before);
    user::reset_user_mode_high_water();
    thread::sleep_ns(80 * MS);
    let high = user::max_harts_in_user_mode();
    for (pid, tid, _end) in spinners {
        user::end_process(pid, -7);
        user::finish(pid, tid);
    }
    judge_parallel(ready, high)
}

/// One spinner of `user_threads_run_in_parallel` (a frame of its own), with the kernel's end of its startup channel, which lives as long as it does.
#[inline(never)]
fn start_spinner() -> Result<(u64, kcore::sched::Tid, crate::user::KernelEnd), String> {
    crate::user::start_with_roots(crate::user::CRASH_ELF, 3100).map_err(|e| format!("{e:?}"))
}

/// Both spinners; if the second cannot start, the first is ended.
#[inline(never)]
fn start_two_spinners() -> Result<[(u64, kcore::sched::Tid, crate::user::KernelEnd); 2], String> {
    let first = start_spinner()?;
    match start_spinner() {
        Ok(second) => Ok([first, second]),
        Err(e) => {
            crate::user::end_process(first.0, -7);
            crate::user::finish(first.0, first.1);
            Err(e)
        }
    }
}

/// The verdict of `user_threads_run_in_parallel` (a frame of its own).
#[inline(never)]
fn judge_parallel(ready: bool, high: usize) -> Result<(), String> {
    if !ready {
        return Err("a spinner never reached its spin".into());
    }
    if high < 2 {
        return Err(format!("never more than {high} hart in user mode at once"));
    }
    Ok(())
}

/// A user process whose main thread unmaps and remaps a page over and over while two sibling
/// threads (on other harts) read it: a stale translation would show the previous mapping's data.
fn unmap_while_siblings_touch() -> Result<(), String> {
    use crate::user;
    let (pid, tid) = user::start(user::CRASH_ELF, 40).map_err(|e| format!("{e:?}"))?;
    let code = user::finish(pid, tid);
    if code != 0 {
        return Err(format!("the process ended with {code}: a worker saw stale data (round {code}) or the protocol broke (9xx)"));
    }
    Ok(())
}

/// OD158 (1), TLB2: an unmap's shootdown goes to the harts that ran the address space (`ran_on`) less the caller, not to every hart: a process whose
/// thread has run on one hart fences nobody, one whose siblings read the page on other harts fences exactly those (`debug_stat` 271 to 274 around the
/// calls: crash mode 145 holds the checks and returns the number of the one that failed). QEMU drops its translations at every `satp` write, so this
/// shows the paths run and fence the right harts, not that the mask is wide enough: `kcore/tests/asid_model.rs`, `ran_on_concurrency.rs` and
/// `ksys/tests/shootdown_model.rs` are the oracles for that.
fn a_shootdown_reaches_the_harts_the_space_ran_on() -> Result<(), String> {
    use crate::user;
    // (AC1: it reads `debug_stat` counters, so it is handed a debug resource in a startup message)
    let (pid, tid, _end) =
        user::start_with_roots(user::CRASH_ELF, 145).map_err(|e| format!("{e:?}"))?;
    let code = user::finish(pid, tid);
    if code != 0 {
        return Err(format!("the process ended with {code}: the check of that number in `ran_on_fences_only_the_harts_the_space_ran_on` (init/src/bin/crash.rs) failed (1xx: the one-hart part, 2xx: the siblings' part, 9xx: the protocol broke)"));
    }
    Ok(())
}

/// MM6: the same for `vmo_decommit`: two sibling threads read a page whose frame the main thread decommits and gives to another VMO;
/// through a stale translation a worker would read that VMO's bytes where the decommitted page reads zeros.
fn decommit_while_siblings_touch() -> Result<(), String> {
    use crate::user;
    let (pid, tid) = user::start(user::CRASH_ELF, 102).map_err(|e| format!("{e:?}"))?;
    let code = user::finish(pid, tid);
    if code != 0 {
        return Err(format!("the process ended with {code}: a worker read through a stale translation (round {code}) or the protocol broke (9xx)"));
    }
    Ok(())
}

/// MM7: a protect that takes write permission away reaches the other harts: a worker that has written the page (so its hart caches a
/// writable translation) and writes it again after the protect must fault, and a fault ends the process (-1001). Through a stale
/// translation the write would go through and the process would end normally.
fn protect_while_siblings_write() -> Result<(), String> {
    use crate::user;
    // (twenty processes: a worker that is switched out loses its cached translation anyway, so one round proves little; with the
    // shootdown skipped, at least one of twenty must see the stale entry and exit 0)
    for round in 0..20 {
        let (pid, tid) = user::start(user::CRASH_ELF, 103).map_err(|e| format!("{e:?}"))?;
        let code = user::finish(pid, tid);
        if code != -1001 {
            return Err(format!("round {round}: the process ended with {code}, not -1001: a worker wrote through a stale writable translation (0), or the protocol broke (9xx)"));
        }
    }
    Ok(())
}

/// The toucher's address (a word of the stack being trimmed), the round the trim finished (0 before), what the toucher found and the
/// value it read last (`a_trimmed_kernel_stack_is_gone_from_every_hart`).
static TOUCH_VA: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static TOUCH_TRIMMED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static TOUCH_STATE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static TOUCH_VALUE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
const TOUCH_READING: u32 = 1;
const TOUCH_FAULTED: u32 = 2;
const TOUCH_STALE: u32 = 3;
const TOUCH_LATE: u32 = 4;
/// What the test writes to the word the toucher reads, before the trim.
const TOUCH_MARK: u64 = 0x7a1e_5eed_0000_0000;

/// The sibling of `a_trimmed_kernel_stack_is_gone_from_every_hart`, on a hart of its own: reads the word over and over (its hart caches the
/// translation), each read inside `expect_refused`, until a read faults (the translation is gone: right) or a read that began after the trim
/// had finished succeeds (a stale translation reached a frame that was given back: wrong).
fn trim_toucher(round: usize) {
    let va = TOUCH_VA.load(Ordering::SeqCst);
    let deadline = thread::ticks() + 2000;
    loop {
        let trimmed = TOUCH_TRIMMED.load(Ordering::SeqCst) == round;
        let mut v = 0u64;
        let refused = crate::trap::expect_refused(|| {
            // SAFETY: reads a word of a kernel stack the test allocated for this (mapped until the test trims it); after the trim the read
            // faults and the handler, told by `expect_refused`, records the refusal and steps over the load, so the read never returns a value then.
            v = unsafe { core::ptr::read_volatile(va as *const u64) };
        });
        if refused.is_some() {
            TOUCH_STATE.store(TOUCH_FAULTED, Ordering::SeqCst);
            return;
        }
        TOUCH_VALUE.store(v, Ordering::SeqCst);
        if trimmed {
            TOUCH_STATE.store(TOUCH_STALE, Ordering::SeqCst);
            return;
        }
        if v == TOUCH_MARK | round as u64 {
            TOUCH_STATE.store(TOUCH_READING, Ordering::SeqCst);
        }
        if thread::ticks() > deadline {
            TOUCH_STATE.store(TOUCH_LATE, Ordering::SeqCst);
            return;
        }
    }
}

/// T303 (OD210, TLB2, SCHED-SMP-SPEC 3.10 as amended on 2026-11-30): a kernel-stack slot that is trimmed is flushed from every hart before its
/// frames are freed. A thread pinned to another hart reads a word of a stack over and over, so its hart caches the translation; the test frees
/// the stack and trims its slot (`kstack::free_and_trim`, the trim's own path for one slot, which parks the slot until the sibling is joined);
/// a read the sibling begins after the trim has finished must fault. This checks the state after the trim (no hart translates the page); that
/// the frames are freed only after the flush is the order of `SlotSet::trim_batch`, held by the host model (`kcore/tests/kslots_model.rs`). Through a stale translation it would read a frame that was given back (the `fault-kstack-trim-no-shootdown` control).
/// Eight rounds. Needs two online harts (with one, nothing can hold a stale translation).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn a_trimmed_kernel_stack_is_gone_from_every_hart() -> Result<(), String> {
    let me = percpu::this().index.load(Ordering::Relaxed);
    let Some(other) =
        (0..smp::started()).find(|&h| h != me && percpu::hart(h).online.load(Ordering::Acquire))
    else {
        return Ok(());
    };
    for round in 1..=8usize {
        let mut stack = crate::kstack::alloc().ok_or("a kernel stack")?;
        let last = stack.len() - 1;
        stack[last] = TOUCH_MARK | round as u64;
        TOUCH_VA.store((stack.top() - 8) as u64, Ordering::SeqCst);
        TOUCH_STATE.store(0, Ordering::SeqCst);
        let t = thread::spawn_on(
            "trim_toucher",
            crate::sched_tests::MAIN_PRIO + 10,
            trim_toucher,
            round,
            other,
        );
        let deadline = thread::ticks() + 1000;
        while TOUCH_STATE.load(Ordering::SeqCst) == 0 && thread::ticks() < deadline {
            core::hint::spin_loop();
        }
        if TOUCH_STATE.load(Ordering::SeqCst) != TOUCH_READING {
            TOUCH_TRIMMED.store(round, Ordering::SeqCst);
            thread::join(t);
            return Err(format!(
                "round {round}: the sibling on hart {other} never read the stack (state {})",
                TOUCH_STATE.load(Ordering::SeqCst)
            ));
        }
        let slot = stack.slot();
        crate::kstack::free_and_trim(stack);
        TOUCH_TRIMMED.store(round, Ordering::SeqCst);
        thread::join(t);
        // (parked until the sibling is gone: a slot mapped again at the address would answer its reads)
        crate::kstack::unpark(slot);
        match TOUCH_STATE.load(Ordering::SeqCst) {
            TOUCH_FAULTED => {}
            TOUCH_STALE => {
                return Err(format!(
                    "round {round}: hart {other} read the trimmed stack page through a stale translation after its frames were freed (read {:#x})",
                    TOUCH_VALUE.load(Ordering::SeqCst)
                ))
            }
            st => return Err(format!("round {round}: the sibling ended in state {st}")),
        }
    }
    TOUCH_TRIMMED.store(0, Ordering::SeqCst);
    Ok(())
}

/// Processes with sibling threads running on other harts are ended from outside, over and over:
/// the kernel must tear them down (page tables and frames freed and reused) without any hart
/// still translating through a dead root, and nothing may leak.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn teardown_with_threads_on_other_harts() -> Result<(), String> {
    use crate::user;
    // (AB7: the first process of a boot makes the system library's shared VMOs, which stay: one round first, so that they are not counted as a leak)
    let (pid, tid) = user::start(user::CRASH_ELF, 41).map_err(|e| format!("{e:?}"))?;
    user::end_process(pid, -9);
    let _ = user::finish(pid, tid);
    let frames_before = crate::irq::off(crate::kmem::free_frames_accounted);
    for round in 0..120 {
        let (pid, tid) = user::start(user::CRASH_ELF, 41).map_err(|e| format!("{e:?}"))?;
        thread::sleep_ns((1 + (round % 3)) * MS);
        user::end_process(pid, -9);
        let code = user::finish(pid, tid);
        if code != -9 {
            return Err(format!("round {round}: exit code {code}, wanted -9"));
        }
    }
    if !wait_for(2000, || user::process_count() == 0) {
        return Err(String::from("processes are left"));
    }
    if user::job_ledger() != (1, 0, 0, 0, 0, 0) {
        return Err(format!(
            "the job ledger is not back to the root: {:?}",
            user::job_ledger()
        ));
    }
    let frames_after = crate::irq::off(crate::kmem::free_frames_accounted);
    if frames_after != frames_before {
        return Err(format!("frames {frames_before} -> {frames_after}"));
    }
    Ok(())
}

/// L13 (and L12b of SCHED-SMP-SPEC): a hart running a user thread that does nothing but spin takes no periodic timer interrupt.
fn user_mode_ticks_take_no_timer_ticks() -> Result<(), String> {
    no_timer_ticks_for(15, "a spinning user thread")
}

/// L12c, L13: the same for a user thread that does nothing but call `clock_get` (computed by the system library with no kernel entry since AB7; the
/// kernel answers its old number BAD_SYSCALL since T313), and for one that only calls `thread_yield`.
fn user_clock_get_and_yield_take_no_timer_ticks() -> Result<(), String> {
    no_timer_ticks_for(80, "a user thread calling clock_get")?;
    no_timer_ticks_for(81, "a user thread calling thread_yield")?;
    no_timer_ticks_for(82, "a user thread calling futex_wake")
}

#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn no_timer_ticks_for(program: u64, what: &str) -> Result<(), String> {
    use crate::user;
    let n = smp::started();
    if n < 2 {
        return Ok(());
    }
    let (pid, tid) = user::start(user::CRASH_ELF, program).map_err(|e| format!("{e:?}"))?;
    let mut host = None;
    let started_ns = thread::now_ns();
    for i in 0..5000 {
        // (the hart that is running the thread: `in_user` is no test for one that traps all the time; the test thread itself sleeps, so
        // hart 0 is as good a host as any other)
        host = (0..n).find(|&i| percpu::hart(i).running.load(Ordering::Relaxed) == tid);
        if host.is_some() {
            break;
        }
        if i == 300 {
            // T287 (T167): a fresh user thread not running after 300 ticks was seen (0.7 to 2.4 s at two harts on a loaded host): say
            // where it waits (its state, home and deadline, every hart's running thread, next event and armed timer, the pause record),
            // and in a debug build the scheduler's queues, so the next occurrence names its cause whether or not the test then fails
            use core::fmt::Write as _;
            let _ = writeln!(
                crate::console::Console,
                "##SLOW no_timer_ticks_for {what} (thread {tid}) not running after 300 ticks: state {};{} running {:?}; armed (us from now):{}; \
                 harts late now (us) {:?}; host paused since its start (us, summed) {}",
                thread::debug_state(tid),
                thread::timer_report(&[tid]),
                (0..n)
                    .map(|i| percpu::hart(i).running.load(Ordering::Relaxed))
                    .collect::<alloc::vec::Vec<_>>(),
                crate::pause::armed_report(),
                crate::pause::overdue_now(),
                crate::pause::paused_in(started_ns, thread::now_ns())
            );
            #[cfg(debug_assertions)]
            crate::irq::off(thread::dump_sched);
        }
        thread::sleep_ns(MS);
    }
    let result = (|| {
        let h = host.ok_or_else(|| {
            format!(
                "{what} (thread {tid}) never ran on any hart (state {}; running {:?})",
                thread::debug_state(tid),
                (0..n)
                    .map(|i| percpu::hart(i).running.load(Ordering::Relaxed))
                    .collect::<alloc::vec::Vec<_>>()
            )
        })?;
        thread::sleep_ns(20 * MS); // the start-up traps settle (the first tick's full path records the epoch)

        // (the quiet paths: the entries that saved a thread's state the slow way and the returns that took it, machine-wide,
        // `debug_stat` 343 and 344. It is a check for the programs that trap all the time, 81 and 82; 15 and 80 never enter the kernel. The test thread
        // only sleeps)
        let slow = || {
            crate::fp::SLOW_SAVES.load(Ordering::Relaxed)
                + user::SLOW_RETURNS.load(Ordering::Relaxed)
        };
        let ticks0 = percpu::hart(h).timer_ticks.load(Ordering::Relaxed);
        let slow0 = slow();
        thread::sleep_ns(80 * MS);
        let ticks = percpu::hart(h).timer_ticks.load(Ordering::Relaxed) - ticks0;
        let slow = slow() - slow0;
        // (a thread that traps all the time is often between `user_mode_left` and `user_mode_entered`: `in_user` is no test of it)
        // (still on the hart it was measured on: a thread that moved away leaves the hart idle and the count proves nothing)
        if percpu::hart(h).running.load(Ordering::Relaxed) != tid {
            return Err(format!("{what} left hart {h} during the measurement"));
        }
        // (L13: no periodic tick: a hart with one runnable thread and no deadline takes no timer interrupt at all)
        if ticks > 3 {
            return Err(format!(
                "hart {h}, running {what} alone, took {ticks} timer interrupts in 80 ms"
            ));
        }
        if slow > 8 {
            return Err(format!(
                "{what}: {slow} entries or returns went the slow way in 80 ms: a thread that only loops takes the quiet paths"
            ));
        }
        Ok(())
    })();
    user::end_process(pid, -3);
    user::finish(pid, tid);
    result
}

/// A spinner in user mode on another hart is ended promptly. The kill sends a reschedule IPI to the
/// other harts, in the same locked region that sets the victim's kill flag: the test counts the
/// IPIs the secondary harts handle between the call and the victim's end (the control build
/// without the kick sees none), and checks that the end came well within a timer tick (the
/// tick alone would also do it, so that bound is a sanity check, not the guard).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn kill_a_spinner_on_another_hart() -> Result<(), String> {
    use crate::user;
    let n = smp::started();
    if n < 2 {
        return Ok(());
    }
    let ipis = || -> u64 {
        (1..n)
            .map(|i| percpu::hart(i).resched_ipis.load(Ordering::SeqCst))
            .sum()
    };
    let mut kicked = 0;
    let mut cycles = alloc::vec::Vec::new();
    const TRIALS: usize = 15;
    for trial in 0..TRIALS {
        let (pid, tid) = user::start(user::CRASH_ELF, 15).map_err(|e| format!("{e:?}"))?;
        // wait until some secondary hart is running user code (the spinner was placed there)
        // (a hart's ticks are phase-locked with hart 0's, so one sample per tick can land every time in the window in which
        // the other hart is inside its own tick trap, `in_user` clear: look several times, a little apart)
        if !wait_for(1000, || {
            (0..50).any(|_| {
                let up = (1..n).any(|i| percpu::hart(i).in_user.load(Ordering::SeqCst));
                if !up {
                    for _ in 0..3000 {
                        core::hint::spin_loop();
                    }
                }
                up
            })
        }) {
            let why = format!(
                "the spinner never ran on a secondary hart (trial {trial}; spinner {}; in user mode {:?})",
                thread::debug_state(tid),
                (0..n)
                    .map(|i| percpu::hart(i).in_user.load(Ordering::SeqCst))
                    .collect::<alloc::vec::Vec<_>>()
            ) + &format!(
                " ipis {:?} ticks {:?}",
                (0..n).map(|i| percpu::hart(i).resched_ipis.load(Ordering::SeqCst)).collect::<alloc::vec::Vec<_>>(),
                (0..n).map(|i| percpu::hart(i).timer_ticks.load(Ordering::SeqCst)).collect::<alloc::vec::Vec<_>>()
            );
            user::end_process(pid, -3);
            user::finish(pid, tid);
            return Err(why);
        }
        thread::sleep_ns(2 * MS); // let the start-up IPIs settle
        let (t0, before) = (crate::timer::now(), ipis());
        user::end_process(pid, -3);
        let code = user::finish(pid, tid);
        let took = user::LAST_EXIT_CYCLES
            .load(Ordering::SeqCst)
            .saturating_sub(t0);
        if code != -3 {
            return Err(format!("exit code {code}, wanted -3"));
        }
        if ipis() > before {
            kicked += 1;
        }
        cycles.push(took);
    }
    if kicked < TRIALS - 1 {
        return Err(format!(
            "only {kicked} of {TRIALS} kills sent a reschedule IPI to the other harts"
        ));
    }
    cycles.sort_unstable();
    let median = cycles[cycles.len() / 2];
    if median > 10_000 {
        return Err(format!(
            "the median kill took {median} cycles (over one 1 ms tick)"
        ));
    }
    Ok(())
}

fn churn_thread(_: usize) {
    HI_DONE.fetch_add(1, Ordering::SeqCst);
}

/// Rounds of [`process_churn`].
const PROC_CHURN_WANT: u64 = 24;
/// Rounds [`process_churn`] has finished.
static PROC_CHURN_ROUNDS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// The first bad round of [`process_churn`]: `(round + 1) << 40 | mode << 32 | exit code`, 0 while all are good.
static PROC_CHURN_BAD: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// T265 (T40's missing process churn): start a `crash` process and end it one of four ways, round after round: it exits (mode 8: 42),
/// faults (mode 7: a null load), or is killed while it spins (15) or blocks (16), after zero to two ticks, so some kills land before the
/// process has run. Each round's exit code is checked; the first bad one is kept for the test.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: round < PROC_CHURN_WANT; the packed code fits its fields
fn process_churn(_: usize) {
    use crate::user;
    use abi::arch::fault::{exit_code, PAGE_FAULT};
    // (at one hart a spinner at a user priority keeps this thread from ever running to kill it: the boot hung there; it is killed while it
    // blocks instead, as `kill_a_spinner_on_another_hart` skips one hart)
    let spin = if crate::smp::started() < 2 { 16 } else { 15 };
    for round in 0..PROC_CHURN_WANT {
        let (mode, want) = match round % 4 {
            0 => (8u64, 42),
            1 => (7, exit_code(PAGE_FAULT)),
            2 => (spin, -3),
            _ => (16, -4),
        };
        let code = match user::start(user::CRASH_ELF, mode) {
            Ok((pid, tid)) => {
                if want < 0 && want > -100 {
                    thread::sleep_ns((round % 3) * MS);
                    user::end_process(pid, want);
                }
                user::finish(pid, tid)
            }
            Err(_) => i32::MIN,
        };
        if code != want {
            // (mode 0xff: the process could not be started at all)
            let m = if code == i32::MIN { 0xff } else { mode };
            let _ = PROC_CHURN_BAD.compare_exchange(
                0,
                ((round + 1) << 40) | (m << 32) | u64::from(code as u32),
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
        PROC_CHURN_ROUNDS.fetch_add(1, Ordering::SeqCst);
    }
}

/// Where [`smp_churn_stress`] is: 0 spawning kernel threads, 1 waiting for the process churn, 2 + i finishing churn process i.
static CHURN_PHASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static CHURN_WATCH_STOP: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// While [`smp_churn_stress`] runs: every 10 s of clock, a line saying where the test is. The test prints nothing else until it ends, and on a host with fewer
/// cores than harts it can slow from seconds to many minutes: without this line that was a silent stall the harness could not tell from a hang
/// (2026-11-28, the overnight checked boot and the chaos pieces). The line allocates nothing (the test counts frames afterwards).
fn churn_watch(_: usize) {
    let start = crate::timer::now_ns();
    let mut last = start;
    while !CHURN_WATCH_STOP.load(Ordering::SeqCst) {
        thread::sleep_ns(100 * MS);
        let now = crate::timer::now_ns();
        if now.saturating_sub(last) >= 10_000_000_000 {
            churn_watch_line(now.saturating_sub(start) / 1_000_000_000);
            last = now;
        }
    }
}

/// Size the tables of the boot tests for `harts` harts (OD279, `smp::size_for`).
pub fn size_for(harts: usize) {
    RT_HARTS.init(harts);
}

/// [`churn_watch`]'s line, in one write so no other output lands inside it (out of line, KT13).
#[cold]
#[inline(never)]
fn churn_watch_line(secs: u64) {
    use core::fmt::Write as _;
    let _ = writeln!(
        crate::console::Console,
        "smp_churn_stress: still running after {secs} s (phase {}: 0 kernel threads, 1 the process churn, 2 + i finishing churn process \
         i; process churn rounds {}/{PROC_CHURN_WANT}, kernel threads run {}/300)",
        CHURN_PHASE.load(Ordering::SeqCst),
        PROC_CHURN_ROUNDS.load(Ordering::SeqCst),
        HI_DONE.load(Ordering::SeqCst),
    );
}

/// Several processes churn objects, memory, mappings and threads at once on different harts,
/// while the boot hart spawns and joins free kernel threads; then every leak oracle must be clean.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn smp_churn_stress() -> Result<(), String> {
    use crate::user;
    thread::sleep_ns(10 * MS); // let earlier tests' exited threads be reaped before counting
    let frames_before = crate::irq::off(crate::kmem::free_frames_accounted);
    let threads_before = thread::thread_count();
    let vmos_before = crate::irq::off(|| crate::vmofam::vmo_count() as usize);
    let mut procs = alloc::vec::Vec::new();
    for seed in 1..=6u64 {
        // (AC1: the churn's job churn needs the root job: it is handed it, in a startup message, as `init` is)
        let (pid, tid, _end) = user::start_with_roots(user::CRASH_ELF, (seed << 8) | 42)
            .map_err(|e| format!("{e:?}"))?;
        procs.push((pid, tid));
    }
    // meanwhile: process churn from the kernel (T265: processes that exit, fault, or are killed running or before they ran, while the six
    // churn their own jobs and never-started processes), and kernel-thread churn on free threads
    PROC_CHURN_ROUNDS.store(0, Ordering::SeqCst);
    PROC_CHURN_BAD.store(0, Ordering::SeqCst);
    let churner = thread::spawn_free("proc churn", 5, process_churn, 0);
    HI_DONE.store(0, Ordering::SeqCst);
    CHURN_PHASE.store(0, Ordering::SeqCst);
    CHURN_WATCH_STOP.store(false, Ordering::SeqCst);
    let watch = thread::spawn_free("churn watch", 6, churn_watch, 0);
    let mut spawned = 0;
    for _ in 0..300 {
        let t = thread::spawn_free("churn", 5, churn_thread, 0);
        thread::join(t);
        spawned += 1;
    }
    CHURN_PHASE.store(1, Ordering::SeqCst);
    thread::join(churner);
    // (T251: every process is finished and every code reported, so one bad exit does not leave five processes behind to fail the checks after it)
    let mut bad = alloc::vec::Vec::new();
    for (i, (pid, tid)) in procs.into_iter().enumerate() {
        CHURN_PHASE.store(2 + i as u64, Ordering::SeqCst);
        let code = user::finish(pid, tid);
        if code != 0 {
            bad.push((i + 1, code));
        }
    }
    CHURN_WATCH_STOP.store(true, Ordering::SeqCst);
    thread::join(watch);
    let churn_bad = PROC_CHURN_BAD.load(Ordering::SeqCst);
    if !bad.is_empty() || churn_bad != 0 {
        return Err(format!(
            "churn processes (number, exit code) {bad:?} ended badly (0 is the only good code; 1100 + s: a map refused with status -s, \
             1700s: the job churn); the kernel's process churn: {}",
            if churn_bad == 0 {
                String::from("all good")
            } else {
                let (round, mode, code) = (churn_bad >> 40, (churn_bad >> 32) & 0xff, churn_bad as u32 as i32);
                format!("round {round} (counted from 1; mode {mode}, 255: the start was refused) ended with {code}")
            }
        ));
    }
    if PROC_CHURN_ROUNDS.load(Ordering::SeqCst) != PROC_CHURN_WANT {
        return Err(String::from("the kernel's process churn stopped early"));
    }
    if HI_DONE.load(Ordering::SeqCst) != spawned {
        return Err(String::from("a churn thread was lost"));
    }
    if !wait_for(3000, || user::process_count() == 0) {
        return Err(String::from("processes are left"));
    }
    thread::sleep_ns(5 * MS);
    if user::job_ledger() != (1, 0, 0, 0, 0, 0) {
        return Err(format!("job ledger {:?}", user::job_ledger()));
    }
    if thread::thread_count() > threads_before {
        return Err(format!(
            "threads {threads_before} -> {}",
            thread::thread_count()
        ));
    }
    let vmos_after = crate::irq::off(|| crate::vmofam::vmo_count() as usize);
    if vmos_after != vmos_before {
        return Err(format!("VMOs {vmos_before} -> {vmos_after}"));
    }
    let frames_after = crate::irq::off(crate::kmem::free_frames_accounted);
    if frames_after != frames_before {
        return Err(format!("frames {frames_before} -> {frames_after}"));
    }
    if crate::lockcheck::VIOLATIONS.load(Ordering::SeqCst) != 0 {
        return Err(String::from("lock-order violations during the stress"));
    }
    Ok(())
}

// ---- the latency trace's longest lock wait (LOCKWAIT, B2) ----

// (`relax` counts a hart's spins only with debug assertions, which is how the holder sees the taker waiting: every `latency-trace` build has them)
#[cfg(all(feature = "latency-trace", debug_assertions))]
mod lock_wait {
    use super::*;

    /// A lock of the self-test's alone (class `JOB`: under it nothing is taken, and the lock census does not cover it).
    static WAIT_LOCK: klock::Spin<(), crate::lockcheck::Machine> =
        klock::Spin::new(klock::Class::Job, u32::MAX, ());
    static WAIT_HELD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    /// The taker's hart plus one, said as it goes to take the lock (0: not yet).
    static WAIT_TAKER: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    static WAIT_GAVE_UP: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    /// The number of a class whose figure on the taker's hart the take changed, though it is not the lock's (0: none).
    static WAIT_OTHER: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

    /// Spin until `done`, for two seconds at the most (then the test fails).
    fn wait_until(done: impl Fn() -> bool) -> bool {
        let limit = crate::timer::now() + crate::timer::cycles_from_ns(2_000_000_000);
        while !done() {
            if crate::timer::now() > limit {
                WAIT_GAVE_UP.store(true, Ordering::SeqCst);
                return false;
            }
            core::hint::spin_loop();
        }
        true
    }

    fn wait_holder(known: usize) {
        let held = WAIT_LOCK.lock();
        WAIT_HELD.store(true, Ordering::SeqCst);
        // (the taker zeroed its spin count before it said who it is, and `relax` counts after the wait's first clock reading: from here the whole
        // of `known` is inside the taker's wait)
        let waiting = wait_until(|| {
            let t = WAIT_TAKER.load(Ordering::SeqCst);
            t != 0 && percpu::hart(t - 1).spins.load(Ordering::Relaxed) > 0
        });
        if waiting {
            let start = crate::timer::now();
            while crate::timer::now() < start + known as u64 {
                core::hint::spin_loop();
            }
        }
        drop(held);
    }

    /// The taker's hart's figures from before the take (kept off the stack, KT13).
    static WAIT_BEFORE: klock::stats::Longest = klock::stats::Longest::new();

    // (the taker's hart's figures, on both sides of the take: with interrupts off it takes nothing else in between, so another hart's waits
    // and a pause of the host elsewhere cannot show in them)
    #[inline(never)]
    fn keep_figures(hart: usize) {
        WAIT_BEFORE.reset();
        for class in klock::Class::ALL {
            WAIT_BEFORE.record(class, crate::latency::lock_wait_on(hart, class));
        }
    }

    #[inline(never)]
    fn compare_figures(hart: usize) {
        for class in klock::Class::ALL {
            let is = crate::latency::lock_wait_on(hart, class);
            if class != klock::Class::Job && is != WAIT_BEFORE.get(class) {
                WAIT_OTHER.store(class as usize, Ordering::SeqCst);
            }
        }
    }

    fn wait_taker(_: usize) {
        if !wait_until(|| WAIT_HELD.load(Ordering::SeqCst)) {
            return;
        }
        crate::irq::off(|| {
            let me = percpu::this();
            me.spins.store(0, Ordering::Relaxed);
            let hart = me.index.load(Ordering::Relaxed);
            keep_figures(hart);
            WAIT_TAKER.store(hart + 1, Ordering::SeqCst);
            drop(WAIT_LOCK.lock());
            compare_figures(hart);
        });
    }

    /// One hart holds a lock for 5 ms while another takes it: the longest wait read for that class is at least that, and the take changes no
    /// other class's figure. Run after the boot's report (it starts the figures again), on two harts or more (the caller's to see to).
    pub fn the_longest_lock_wait_is_recorded_per_class() -> Result<(), String> {
        let known = crate::timer::cycles_from_ns(5_000_000);
        WAIT_HELD.store(false, Ordering::SeqCst);
        WAIT_TAKER.store(0, Ordering::SeqCst);
        WAIT_GAVE_UP.store(false, Ordering::SeqCst);
        WAIT_OTHER.store(0, Ordering::SeqCst);
        crate::latency::reset_lock_waits();
        let prio = crate::sched_tests::MAIN_PRIO + 10;
        // (both in one critical section: the first may preempt this thread at once and it waits for the second)
        let (holder, taker) = crate::irq::off(|| {
            (
                thread::spawn_on("wait_holder", prio, wait_holder, known as usize, 0),
                thread::spawn_on("wait_taker", prio, wait_taker, 0, 1),
            )
        });
        thread::join(holder);
        thread::join(taker);
        if WAIT_GAVE_UP.load(Ordering::SeqCst) {
            return Err("the holder or the taker waited two seconds for the other".into());
        }
        let got = crate::latency::lock_wait_max(klock::Class::Job);
        if got < known {
            return Err(format!(
                "a lock held {known} cycles under a waiter: the longest wait reads {got} cycles"
            ));
        }
        let other = WAIT_OTHER.load(Ordering::SeqCst);
        if other != 0 {
            return Err(format!(
                "the take of a JOB lock changed the figure of class number {other}"
            ));
        }
        Ok(())
    }
}
#[cfg(all(feature = "latency-trace", debug_assertions))]
pub use lock_wait::the_longest_lock_wait_is_recorded_per_class;
