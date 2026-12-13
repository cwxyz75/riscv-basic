//! The lock-order checker (K5) and what the kernel's locks report to it. The big kernel lock that lived here (`OBJ0`) is gone (ODL1): no kernel path takes
//! it; its class stays in the order until the class is removed.

use crate::percpu;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// The lock classes (`klock`, SCHED-SMP-SPEC 3.3).
pub use klock::Class;

/// Violations of the lock order seen in the real run (each one also panics; the order test's own probes are counted per hart
/// instead, `PerHart::order_probe_hits`).
pub static VIOLATIONS: AtomicU32 = AtomicU32::new(0);

// ---- the lock-order checker ----

/// Does this hart hold thread `tid`'s own lock (`THREAD`, instance the thread id)? For the assertions of what only that lock guards.
pub fn thread_held(tid: u64) -> bool {
    percpu::this()
        .held
        .with(|h| h.holds_instance(Class::Thread, tid as u32))
}

/// Check that using `class` now would not break the order, for a path that takes no lock but is part of the order all the same (the heap's
/// magazine fast path, MM4): a violation is counted, or a panic, exactly as `note_acquire` does it, so the checker sees every allocation and not
/// just the ones that reach the lock.
pub fn check_use(class: Class) {
    if let Err(v) = percpu::this().held.with(|h| h.check(class, 0)) {
        violation(v);
    }
}

/// A violation the checker found on this hart: counted for the order test while it probes this hart (`order_check`), else counted and
/// a panic.
#[track_caller]
fn violation(v: klock::Violation) {
    let me = percpu::this();
    if me.order_probing.load(Ordering::Relaxed) {
        me.order_probe_hits.fetch_add(1, Ordering::Relaxed);
        return;
    }
    VIOLATIONS.fetch_add(1, Ordering::SeqCst);
    panic!(
        "lock order violation: taking {:?} while holding {:?}",
        v.taking, v.held
    );
}

#[track_caller]
fn note_acquire(class: Class, instance: u32) {
    let bad = percpu::this().held.with(|h| {
        let bad = h.check(class, instance);
        h.push(class, instance);
        bad
    });
    if let Err(v) = bad {
        violation(v);
    }
}

fn note_release(class: Class, instance: u32) {
    percpu::this().held.with(|h| h.pop(class, instance));
}

/// The heap and UART locks tell the checker when they are held.
pub fn lock_taken(class: Class) {
    note_acquire(class, 0);
}
/// The console's take, counted once it is the hart's (`waited`: the time from its first look at the held lock, 0 when it was free).
pub fn lock_counted(class: Class, contended: bool, waited: u64) {
    count_take(class, contended, waited);
}
pub fn lock_released(class: Class) {
    note_release(class, 0);
}

/// Test support: pretend the calling hart holds `held` (instance 0), then really take `probe` (at `instance`; HEAP and UART
/// have only instance 0) through the code the kernel uses, with the checker counting instead of panicking, and report whether it
/// flagged the order. (So a lock site that forgot to call the checker, or a checker that never fires, fails the test; the real
/// heap/UART take paths are exercised, not just a predicate.) The pretence starts from an empty stack, whatever the hart holds,
/// and the hart's own stack is put back afterwards; only this hart counts instead of panicking meanwhile.
#[inline(never)] // (its saved copy of the held stack stays out of the caller's frame, KT13)
pub fn order_check(held: Class, probe: Class, instance: u32) -> bool {
    let was = crate::irq::save_and_disable();
    let me = percpu::this();
    let saved = me.held.with(|h| *h);
    me.held.with(|h| {
        *h = klock::Held::new();
        h.push(held, 0);
    });
    me.order_probe_hits.store(0, Ordering::Relaxed);
    me.order_probing.store(true, Ordering::Relaxed);
    match probe {
        Class::Heap => {
            // the heap's own path: `alloc` notes the class around the allocator (a small block is served from the hart's magazine with
            // no lock, and `check_use` tells the checker all the same: MM4)
            let b = alloc::vec![0u8; 64];
            core::hint::black_box(&b);
            drop(b);
        }
        Class::Uart => {
            use core::fmt::Write;
            let _ = write!(crate::console::Console, "");
            crate::console::with_uart_for_test();
        }
        // (the other classes are probed by pretending to hold them; the pure pair table is in `klock/tests/order.rs`)
        other => note_acquire(other, instance),
    }
    me.order_probing.store(false, Ordering::Relaxed);
    let flagged = me.order_probe_hits.load(Ordering::Relaxed) > 0;
    me.held.with(|h| *h = saved);
    crate::irq::restore(was);
    flagged
}

/// A debug-build deadlock detector: a hart that has spun this long for one lock is stuck, not waiting (a lock is held for
/// microseconds). It panics with what it spun for and the last lock class it asked for.
fn spin_watchdog(spins: &mut u64, what: &str) {
    if cfg!(debug_assertions) {
        *spins += 1;
        if *spins == 30_000_000 {
            *spins = 0;
            spin_report(what);
        }
    }
}

/// The deadlock detector for a wait that is no lock's (LGS3: the job ledger's gate and its audit, `kmem::ledger_gate`, `audit_gate`): every
/// 30 million turns the hart reports `what` as a spin lock's wait does, so a gate that never opens is a line on the console, not a silent hang.
pub(crate) fn gate_watchdog(spins: &mut u64, what: &str) {
    spin_watchdog(spins, what);
}

/// The deadlock detector's report (`spin_watchdog`): out of line, so the spin loop's frame stays small.
#[cold]
#[inline(never)]
fn spin_report(what: &str) -> ! {
    panic!(
        "hart {} has spun for {what} (last class asked for: {}) for 30 million iterations",
        percpu::this().index.load(Ordering::Relaxed),
        percpu::this().last_class.load(Ordering::Relaxed),
    );
}

/// The machine `klock`'s locks run on: this kernel's interrupt control, hart identity and order checker.
pub struct Machine;

/// Count a take of a lock of `class` on this hart (KSC1: `debug_stat` 310 to 315). Every lock that reaches the order checker comes through here
/// (the `klock` spin locks by `Machine::counted`, the console's by its own take).
#[inline(always)]
fn count_take(class: Class, contended: bool, waited: u64) {
    let me = percpu::this();
    me.lock_stats.record(class, contended, waited);
    // (LA1: the census, one load and a branch when it is off)
    if let Some(census) = me.census.mine() {
        crate::census::note_take(me, census, class);
    }
    // (the class first: at a call site with a constant class the test folds away, and only `OBJ0`, `COLLECTOR` and `AS` pay the load)
    if matches!(class, Class::Obj0 | Class::Collector | Class::As)
        && WATCHING.load(Ordering::Relaxed)
    {
        charge_watched(me, class);
    }
}

/// The threads whose own takes of `OBJ0`, `COLLECTOR` and `AS` are counted (`debug_stat` 347 to 350, the OSP7 follow-up; `AS` since the red epic
/// gate 47895947248, where `lock_takes_are_counted_per_class` read the hart's counter and so counted another thread's take): up to four kernel thread ids, 0 for
/// a free place. A take is charged to the thread the hart runs as it is made, wherever that is, so the takes of other threads and other harts are not
/// in the count by construction; the work of no thread is left out too (`uncharged`: a kernel-owned device's handler, an MSI vector's notice, the
/// CPU-clock alarm), and nothing else.
static WATCHED: [core::sync::atomic::AtomicU64; 4] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 4];
/// Some thread is watched (the one load every take pays when none is).
static WATCHING: AtomicBool = AtomicBool::new(false);
/// The takes charged to the watched threads since the watch was set: `OBJ0`, `COLLECTOR`, `AS` (in `Watched`'s order).
static WATCHED_TAKES: [core::sync::atomic::AtomicU64; 3] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 3];

/// The classes whose takes are charged to the watched threads (`debug_stat` 348, 349 and 350).
#[derive(Clone, Copy)]
pub enum Watched {
    Obj0 = 0,
    Collector = 1,
    As = 2,
}

#[inline(never)]
fn charge_watched(me: &percpu::PerHart, class: Class) {
    if me.uncharged.load(Ordering::Relaxed) != 0 {
        return;
    }
    let tid = me.running.load(Ordering::Relaxed);
    if tid != 0 && WATCHED.iter().any(|w| w.load(Ordering::Relaxed) == tid) {
        let i = match class {
            Class::Collector => Watched::Collector,
            Class::As => Watched::As,
            _ => Watched::Obj0,
        } as usize;
        if let Some(c) = WATCHED_TAKES.get(i) {
            c.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// `debug_stat` 347: `add` puts thread `tid` in the watched set (false: the set is full), else the set is emptied and the counts start from 0.
pub fn watch(add: bool, tid: u64) -> bool {
    if !add {
        WATCHING.store(false, Ordering::SeqCst);
        for w in &WATCHED {
            w.store(0, Ordering::SeqCst);
        }
        for c in &WATCHED_TAKES {
            c.store(0, Ordering::SeqCst);
        }
        return true;
    }
    let placed = WATCHED.iter().any(|w| {
        w.load(Ordering::SeqCst) == tid
            || w.compare_exchange(0, tid, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
    });
    if placed {
        WATCHING.store(true, Ordering::SeqCst);
    }
    placed
}

/// `debug_stat` 348, 349 and 350: the takes of `OBJ0` (348), `COLLECTOR` (349) and `AS` (350) charged to the watched threads since the watch was set.
pub fn watched_takes(class: Watched) -> u64 {
    WATCHED_TAKES
        .get(class as usize)
        .map_or(0, |c| c.load(Ordering::SeqCst))
}

/// An object lock (`OBJ`) was taken on this hart: the outermost of a nested pair starts the hold's clock (OSP4 part 3, `debug_stat` 318). Interrupts are
/// off (a spin lock's take), so the hart's record is its own.
#[inline(always)]
fn obj_hold_begin() {
    let me = percpu::this();
    let d = me.obj_hold_depth.load(Ordering::Relaxed);
    if d == 0 {
        me.obj_hold_at.store(crate::timer::now(), Ordering::Relaxed);
    }
    me.obj_hold_depth
        .store(d.saturating_add(1), Ordering::Relaxed);
}

/// An object lock was let go: the outermost ends the hold, and the longest is kept.
#[inline(always)]
fn obj_hold_end() {
    let me = percpu::this();
    let d = me.obj_hold_depth.load(Ordering::Relaxed).saturating_sub(1);
    me.obj_hold_depth.store(d, Ordering::Relaxed);
    if d == 0 {
        let held = crate::timer::now().saturating_sub(me.obj_hold_at.load(Ordering::Relaxed));
        if held > me.obj_hold_max.load(Ordering::Relaxed) {
            me.obj_hold_max.store(held, Ordering::Relaxed);
        }
    }
}

/// Count a take of one of the memory locks on this hart (T304, `PerHart::mem_takes`): what the suite's lock-narrowing tests read. The middle
/// column, `JOBS`'s until LGS3, counts the outermost entries of the job ledger's gate (`kmem::ledger_gate`, [`count_ledger_entry`]): where the
/// ledger is reached as `JOBS` was taken. A per-job lock (`JOB`) is not a memory lock and is not counted here (KSC1's counters count it).
#[inline(always)]
fn count_mem_take(class: Class) {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        let i = match class {
            Class::Vmo | Class::VmoStore => 0,
            Class::Frame => 2,
            _ => return,
        };
        if let Some(c) = percpu::this().mem_takes.get(i) {
            c.fetch_add(1, Ordering::Relaxed);
        }
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    let _ = class;
}

/// Count an outermost entry of the job ledger's gate on this hart (`debug_stat` 242, LGS3; [`count_mem_take`]).
#[inline(always)]
pub fn count_ledger_entry() {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    if let Some(c) = percpu::this().mem_takes.get(1) {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

impl klock::Machine for Machine {
    fn irq_save() -> bool {
        crate::irq::save_and_disable()
    }
    fn irq_restore(was: bool) {
        crate::irq::restore(was);
    }
    fn hart() -> usize {
        percpu::this().index.load(Ordering::Relaxed)
    }
    fn relax() {
        core::hint::spin_loop();
        let mut n = percpu::this().spins.load(Ordering::Relaxed);
        spin_watchdog(&mut n, "a spin lock");
        percpu::this().spins.store(n, Ordering::Relaxed);
    }
    #[track_caller]
    fn acquired(class: Class, instance: u32) {
        percpu::this()
            .last_class
            .store(class as u32, Ordering::Relaxed);
        // (a new wait: the detector counts one wait, not everything since boot)
        percpu::this().spins.store(0, Ordering::Relaxed);
        note_acquire(class, instance);
        count_mem_take(class);
        // (LGS3, OD342: the job ledger's gate stands where `JOBS` stood in the order, so nothing before it is taken inside it: the frame ledger's
        // audit holds `VMOSTORE` while it waits for the gate to empty)
        #[cfg(debug_assertions)]
        if class < Class::Job && class != Class::Obj0 && crate::kmem::in_ledger() {
            panic!("{class:?} {instance} taken inside the job ledger's gate (it stands where JOBS stood: after VMOSTORE)");
        }
        if class == Class::Obj {
            obj_hold_begin();
        }
        crate::chaos::point(crate::chaos::Point::Acquired);
    }
    fn cycles() -> u64 {
        crate::timer::now()
    }
    fn counted(class: Class, contended: bool, waited: u64) {
        count_take(class, contended, waited);
    }
    fn refill_begin() {
        crate::census::refill_begin();
    }
    fn refill_end() {
        crate::census::refill_end();
    }
    fn released(class: Class, instance: u32) {
        if class == Class::Obj {
            obj_hold_end();
        }
        note_release(class, instance);
        crate::chaos::point(crate::chaos::Point::Released);
    }
    /// A thread that is interrupted with interrupts on may resume on another hart (`irq::window`): a hart's own records are safe to touch only with
    /// them off (OSP2: the epoch read section's precondition).
    fn preemption_disabled() -> bool {
        !crate::irq::enabled()
    }
    fn pinned() {
        percpu::this().held.with(|h| h.pin());
    }
    fn unpinned() {
        percpu::this().held.with(|h| h.unpin());
    }
    /// (preemption disabled is interrupts off here: `preemption_disabled` above)
    fn preemption_disabled_masks_irqs() -> bool {
        true
    }
}

/// A switch point is reached: `irq::window` and `schedule` (`thread::reschedule`). The hart must not be inside an epoch read section
/// (OSP2, SCHED-SMP-SPEC 3.3 as amended 2026-12-04 (b)): it panics, in every build, as the order checker does. Interrupts are off when it can matter (see below).
#[track_caller]
pub fn switch_point(what: &'static str) {
    // (a pin is entered only with preemption disabled, which here is interrupts off: a hart that reaches a switch point with them on is not inside one, and its
    // record may not be read from a thread that can move)
    if !crate::irq::enabled() {
        percpu::this().held.with(|h| h.switch_point(what));
        // (ODL1: nothing carries a lock over a switch any more, so a hart that reaches a switch point holds none)
        debug_assert!(
            percpu::this().held.with(|h| h.is_empty()),
            "{what} reached with a lock held"
        );
        // (MLK1: a frame operation or guard is no lock the held set sees: a switch inside it would leave this hart's slot marked for the next operation, so none is made;
        // `irq::window` reaches it through here)
        debug_assert!(
            !crate::kmem::frame_ops_held(),
            "a switch point inside a frame operation"
        );
    }
}
