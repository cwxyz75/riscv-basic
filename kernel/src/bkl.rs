//! The big kernel lock (S5b, spec section 2) and the lock-order checker (K5).
//!
//! One lock protects all shared kernel state. It is taken by `bkl::section` (disable interrupts,
//! lock, run, unlock, restore), explicitly by the traps that take the full path (not the quiet ticks, inter-hart interrupts and ecalls of
//! INVARIANTS K6's quiet-trap row, nor a page fault the `AS` lock resolves; a syscall since L20 only for its sections and its tail), and released on every path
//! that leaves kernel code (the trap exit, `enter_user`, the idle loop's `wfi`). It is
//! **not reentrant** (a hart that holds it and asks again is a bug: `lock` asserts; the few entry points reached both ways use `ensure`) and **released at a context switch** (K3, SCHED-SMP-SPEC
//! G4): the switching thread releases it completely (`release_all`, keeping its depth on its own
//! stack) and the thread that resumes, on whatever hart, takes it back to that depth (`reacquire`).
//!
//! Until the kernel has finished booting (`enforce`), there is one hart and no concurrency, and
//! `held()` is true; after it, kernel entry points assert that the calling hart holds the lock.

use crate::percpu;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

/// The lock classes (`klock`, SCHED-SMP-SPEC 3.3): the big kernel lock is `Obj` (L20).
pub use klock::Class;

/// Owner of the BKL: hart index + 1, or 0 when free.
static OWNER: AtomicUsize = AtomicUsize::new(0);
/// Where the current owner took the lock (debug builds: the spin detector names it, T212).
static OWNER_SITE: core::sync::atomic::AtomicPtr<core::panic::Location<'static>> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
static ENFORCED: AtomicBool = AtomicBool::new(false);
/// Violations of the lock order seen in the real run (each one also panics; the order test's own probes are counted per hart
/// instead, `PerHart::order_probe_hits`).
pub static VIOLATIONS: AtomicU32 = AtomicU32::new(0);

fn me() -> usize {
    percpu::this().index.load(Ordering::Relaxed) + 1
}

/// From now on the BKL is real: entry points assert it is held.
pub fn enforce() {
    ENFORCED.store(true, Ordering::SeqCst);
}

/// Does the calling hart hold the BKL (always true before `enforce`)?
pub fn held() -> bool {
    !ENFORCED.load(Ordering::Relaxed) || OWNER.load(Ordering::Relaxed) == me()
}

// ---- the lock-order checker ----

/// Would taking `class` now break the order (the hart holds a class with a higher number)?
pub fn violates(class: Class) -> bool {
    percpu::this().held.with(|h| h.check(class, 0).is_err())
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

/// Test support: pretend the calling hart holds `held` (instance 0), then really take `probe` (at `instance`; OBJ, HEAP and UART
/// have only instance 0) through the code the kernel uses, with the checker counting instead of panicking, and report whether it
/// flagged the order. (So a lock site that forgot to call the checker, or a checker that never fires, fails the test; the real
/// BKL/heap/UART take paths are exercised, not just a predicate.) The pretence starts from an empty stack, whatever the hart holds,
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
        Class::Obj0 => {
            lock();
            unlock();
        }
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

// ---- the lock ----
//
// The protocol (ticket order, reentrancy, the depth hand-over) is `kcore::ticket`, explored under
// loom and shuttle on the host (T38); this wraps it with the hart identity and the order checker.

static LOCK: kcore::ticket::Ticket = kcore::ticket::Ticket::new();

fn who() -> u32 {
    percpu::this().index.load(Ordering::Relaxed) as u32
}

#[track_caller]
/// Take the BKL. Interrupts must already be off (a handler taking it while the interrupted code
/// spun for it with interrupts on would deadlock the hart). The hart must not hold it already (L20).
pub fn lock() {
    debug_assert!(!crate::irq::enabled(), "BKL taken with interrupts on");
    let me = who();
    assert!(
        !LOCK.held_by(me),
        "the object lock taken by a hart that holds it (L20)"
    );
    // (LGS3: never a fresh take inside the job ledger's gate: the frame ledger's audit holds this lock while it shuts the gate and waits for the
    // harts inside it to leave, so a hart inside that waits here waits for the audit forever)
    debug_assert!(
        !crate::kmem::in_ledger(),
        "the object lock taken inside the job ledger's gate (LGS3, OD342)"
    );
    // the order check: a path that holds a later lock (HEAP, UART, ...) and then takes this one is taking it in the wrong order
    note_acquire(Class::Obj0, 0);
    #[cfg(feature = "latency-trace")]
    let asked = crate::timer::now();
    let spins = core::cell::Cell::new(0u64);
    // (KSC1: the take is contended when it had to look twice, and its wait is timed from the first look)
    let first_wait = core::cell::Cell::new(0u64);
    LOCK.lock(me, &percpu::this().bkl_depth, || {
        if first_wait.get() == 0 {
            first_wait.set(crate::timer::now().max(1));
        }
        core::hint::spin_loop();
        let mut n = spins.get();
        spin_watchdog(&mut n, "the big kernel lock", true);
        spins.set(n);
    });
    match first_wait.get() {
        0 => count_take(Class::Obj0, false, 0),
        t0 => count_take(Class::Obj0, true, crate::timer::now().saturating_sub(t0)),
    }
    {
        // TEMP-DIAG-ORG4
        use abi::syscall as sc;
        let pth = percpu::this().path.load(Ordering::Relaxed) as usize;
        if [
            sc::HANDLE_CLOSE,
            sc::CHANNEL_CREATE,
            sc::EVENT_CREATE,
            sc::PORT_CREATE,
            sc::TIMER_CREATE,
        ]
        .contains(&pth)
        {
            use core::fmt::Write as _;
            let l = core::panic::Location::caller();
            let _ = writeln!(
                crate::console::Console,
                "TEMPDIAG5 path {} {}:{} {}",
                pth,
                l.file(),
                l.line(),
                crate::Trace
            );
        }
    }
    OWNER.store(me as usize + 1, Ordering::Relaxed);
    percpu::this().bkl_takes.fetch_add(1, Ordering::Relaxed);
    #[cfg(debug_assertions)]
    OWNER_SITE.store(
        core::panic::Location::caller() as *const _ as *mut _,
        Ordering::Relaxed,
    );
    #[cfg(feature = "latency-trace")]
    crate::latency::bkl_acquired(crate::timer::now().saturating_sub(asked));
}

/// Does this hart hold the lock now (for real: unlike `held`, false before `enforce` too)?
pub fn holds() -> bool {
    // (the lock is held with interrupts off alone: with them on, the caller is a thread that may be moved to another hart between `who()` and the look, and
    // would be told that the hart it lands on holds the lock, so `ensure` would run its closure unlocked)
    if crate::irq::enabled() {
        return false;
    }
    LOCK.held_by(who())
}

/// Run `f` with interrupts disabled and the object lock held (`OBJ0`), restoring the previous interrupt state after: the kernel's locked critical section (OD326:
/// this was `irq::without`, whose name hid the lock). The outermost one ends in the wakes the section collected and a defined preemption point.
#[track_caller]
pub fn section<R>(f: impl FnOnce() -> R) -> R {
    let site = core::panic::Location::caller();
    let was = crate::irq::save_and_disable();
    let started = crate::latency::off_begin(was);
    lock();
    let r = f();
    // the outermost critical section ends here: what it collected for the waiters is taken under the lock and the waiters are woken after it is let go (W-SPEC
    // item 5, `unlock`), and the end is a defined point for a switch a wake asked for (SCHED-SMP-SPEC X7)
    let outermost = percpu::this().bkl_depth.get() == 1;
    unlock();
    if outermost {
        crate::thread::preempt_point();
    }
    crate::latency::off_end(started, site);
    crate::irq::restore(was);
    r
}

/// Run `f` under the lock: as it is if this hart holds it, else in a critical section of its own. For the few entry points that are reached both ways (from
/// a syscall's locked section and from the unlocked tail of a trap or a kernel thread); everything below them assumes the lock.
#[track_caller]
pub fn ensure<R>(f: impl FnOnce() -> R) -> R {
    if holds() {
        f()
    } else {
        section(f)
    }
}

/// Run `f` under the lock in a trap's context (interrupts off): taken and let go by hand when this hart does not hold it, so the end is **not** a
/// preemption point (the end of an outermost `bkl::section` is one, and a trap must reach its own return before it switches). For the trap paths' rare
/// ways that still read the user state (OSP7: a device interrupt's kernel-owned and vector sources, the FP bookkeeping's slow save, the return's slow
/// way). The wakes the section collected are made as the lock is let go (`unlock`).
#[track_caller]
pub fn in_trap<R>(f: impl FnOnce() -> R) -> R {
    let held = holds();
    if !held {
        lock();
    }
    let r = f();
    if !held {
        unlock();
    }
    r
}

/// Take the BKL only if it is free.
pub fn try_lock() -> bool {
    debug_assert!(!crate::irq::enabled());
    let me = who();
    let reentrant = LOCK.held_by(me);
    if LOCK.try_lock(me, &percpu::this().bkl_depth) {
        if !reentrant {
            // (LGS3: as `lock`: a fresh take is never made inside the ledger's gate)
            debug_assert!(
                !crate::kmem::in_ledger(),
                "the object lock taken inside the job ledger's gate (LGS3, OD342)"
            );
            note_acquire(Class::Obj0, 0);
        }
        OWNER.store(me as usize + 1, Ordering::Relaxed);
        if !reentrant {
            percpu::this().bkl_takes.fetch_add(1, Ordering::Relaxed); // (an outermost take, as `lock` counts it: the spin report reads it)
            count_take(Class::Obj0, false, 0);
        }
        true
    } else {
        false
    }
}

/// Release one level. The outermost release is the end of a critical section: what the section collected for the waiters (`user::call_end`: the answer of
/// the registry's observers, the ends of bindings, the pressure level) is taken **under the lock**, and the threads it names are woken **after** it is let go
/// (W-SPEC amendment of 2026-12-04, item 5; K4): no thread is woken while the object lock is held (`thread::wake` asserts it), and the switch the wakes asked for is the
/// caller's next preemption point.
pub fn unlock() {
    let outermost = percpu::this().bkl_depth.get() == 1;
    let owed = outermost && crate::user::call_end();
    unlock_quiet();
    if owed {
        crate::user::deliver_wakes();
    }
    // (ODV1: a deferred-work worker kicked inside the section has its wake owed until now, when no lock is held)
    if outermost {
        crate::deferred::kick_owed();
    }
}

/// `unlock` with no wakes (a switch's release, `release_all_quiet`: what was collected stays for the next section's end, and `reschedule` made sure none was owed;
/// and the lock probe of `smp::WORK_BKL_PROBE`, whose sections touch no object, so nothing is owed and the cost of a release that looks for it is not what the probe measures).
pub(crate) fn unlock_quiet() {
    let me = who();
    debug_assert!(
        LOCK.held_by(me),
        "BKL released by a hart that does not hold it"
    );
    // clear the mirror before the release: another hart may take the lock the moment it is out
    let outermost = percpu::this().bkl_depth.get() == 1;
    if outermost {
        note_release(Class::Obj0, 0);
        OWNER.store(0, Ordering::Relaxed);
        crate::latency::bkl_released();
    }
    LOCK.unlock(me, &percpu::this().bkl_depth);
}

/// Release the lock completely, however deeply this hart holds it, and return the depth (SCHED-SMP-SPEC G4: the lock does not
/// follow a thread across a context switch; the switching thread keeps its depth and takes it back with `reacquire` when it
/// resumes). Interrupts stay off throughout.
pub fn release_all() -> u32 {
    switch_point("bkl::release_all");
    let depth = percpu::this().bkl_depth.get();
    for _ in 0..depth {
        unlock();
    }
    depth
}

/// `release_all` for the switch itself (`thread::reschedule`, which called `flush_wakes` first): the wakes the section owed are not made here, inside a switch.
pub fn release_all_quiet() -> u32 {
    let depth = percpu::this().bkl_depth.get();
    for _ in 0..depth {
        unlock_quiet();
    }
    depth
}

/// Make the wakes this hart's section owes now, if the lock is held: it is let go to the end of the outermost level (the wakes are made after it) and taken
/// again. For a thread that is about to block or switch with the lock held at the end of a section's work (a page fault's wait, `reschedule`): the thread it
/// woke must be runnable before this one sleeps (the request in a pager's channel must be seen).
pub fn flush_wakes() {
    if holds() && crate::user::wakes_owed() {
        let depth = release_all();
        reacquire(depth);
    }
}

/// Run `f` with the lock released however deeply this hart holds it (none at all in a call, which runs without it; one in a page fault, which holds it for the whole
/// of its handling), and take it again to the same depth after. For the reclaim and swap passes and the waits for a page or a frame: they take their own sections
/// (`locked_state` is `bkl::section`, which asserts that the hart does not hold the lock already, L20) and may switch threads, so they are entered with nothing held
/// whichever way the caller was reached. Interrupts stay off throughout.
pub fn released<R>(f: impl FnOnce() -> R) -> R {
    let depth = release_all();
    let r = f();
    reacquire(depth);
    r
}

/// Take the lock again to `depth` levels (the counterpart of `release_all`, run by the thread that resumed).
pub fn reacquire(depth: u32) {
    for _ in 0..depth {
        lock();
    }
}

/// A debug-build deadlock detector: a hart that has spun this long for one lock is stuck, not waiting (a lock is held for
/// microseconds). It panics with who owns the big lock, where the owner took it and (T266, T212) whether the owner held it the whole
/// wait: at the first spin of a wait for the big lock (`big`) the owner, the owner hart's outermost takes and the clock are recorded, and
/// the report gives the takes since, the time waited and the reading (`kcore::watchdog::spin_verdict`). A wait for a `klock` spin lock
/// (`big` false) reports the big lock's owner as before, without a verdict: the owner of the lock waited on is not recorded.
fn spin_watchdog(spins: &mut u64, what: &str, big: bool) {
    if cfg!(debug_assertions) {
        *spins += 1;
        if *spins == 1 && big {
            let me = percpu::this();
            let owner = OWNER.load(Ordering::Relaxed) as u64;
            me.spin_owner.store(owner, Ordering::Relaxed);
            me.spin_owner_takes
                .store(takes_of(owner), Ordering::Relaxed);
            me.spin_at.store(crate::timer::now_ns(), Ordering::Relaxed);
        }
        if *spins == 30_000_000 {
            *spins = 0;
            spin_report(what, big);
        }
    }
}

/// The deadlock detector for a wait that is no lock's (LGS3: the job ledger's gate and its audit, `kmem::ledger_gate`, `audit_gate`): every
/// 30 million turns the hart reports `what` as a spin lock's wait does, so a gate that never opens is a line on the console, not a silent hang.
pub(crate) fn gate_watchdog(spins: &mut u64, what: &str) {
    spin_watchdog(spins, what, false);
}

/// Hart `owner - 1`'s outermost takes of the big lock (`owner` as `OWNER` holds it: hart + 1, 0 none; 0 for none or a hart not started).
fn takes_of(owner: u64) -> u64 {
    owner
        .checked_sub(1)
        .and_then(|h| usize::try_from(h).ok())
        .filter(|&h| h < crate::smp::started())
        .map_or(0, |h| percpu::hart(h).bkl_takes.load(Ordering::Relaxed))
}

/// The deadlock detector's report (`spin_watchdog`): out of line, so the spin loop's frame stays small.
#[cold]
#[inline(never)]
fn spin_report(what: &str, big: bool) -> ! {
    let me = percpu::this();
    let start = kcore::watchdog::SpinStart {
        owner: me.spin_owner.load(Ordering::Relaxed),
        owner_takes: me.spin_owner_takes.load(Ordering::Relaxed),
        at_ns: me.spin_at.load(Ordering::Relaxed),
    };
    let owner = OWNER.load(Ordering::Relaxed) as u64;
    let verdict = if big {
        alloc::format!(
            "; owner at the start: hart+1 = {}, {}",
            start.owner,
            kcore::watchdog::spin_verdict(
                start,
                owner,
                takes_of(start.owner),
                crate::timer::now_ns()
            )
        )
    } else {
        alloc::string::String::new()
    };
    panic!(
        "hart {} has spun for {what} (last class asked for: {}) for 30 million iterations; the big kernel lock is owned by hart+1 = {}, taken at {}{verdict}",
        who(),
        me.last_class.load(Ordering::Relaxed),
        owner,
        // SAFETY: the pointer is null or a `&'static Location` stored by `lock`.
        unsafe { OWNER_SITE.load(Ordering::Relaxed).as_ref() }
            .map_or("?".into(), |l| alloc::format!("{}:{}", l.file(), l.line())),
    );
}

/// Is the BKL free (nobody holds it)? For tests, from any hart.
pub fn is_free() -> bool {
    LOCK.is_free()
}

/// The machine `klock`'s locks run on: this kernel's interrupt control, hart identity and order checker.
pub struct Machine;

/// Count a take of a lock of `class` on this hart (KSC1: `debug_stat` 310 to 315). Every lock that reaches the order checker comes through here
/// (the `klock` spin locks by `Machine::counted`, the object lock and the console's by their own take).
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

/// Run `f`, the work of no thread (a kernel-owned device's handler, an MSI vector's notice, the CPU-clock alarm), taking the object lock by hand as
/// `in_trap` does: what it takes is not charged to the thread the hart happens to run (`debug_stat` 348).
pub fn in_trap_uncharged<R>(f: impl FnOnce() -> R) -> R {
    let me = percpu::this();
    me.uncharged.store(
        me.uncharged.load(Ordering::Relaxed).saturating_add(1),
        Ordering::Relaxed,
    );
    let r = in_trap(f);
    let me = percpu::this();
    me.uncharged.store(
        me.uncharged.load(Ordering::Relaxed).saturating_sub(1),
        Ordering::Relaxed,
    );
    r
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
        spin_watchdog(&mut n, "a spin lock", false);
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

/// A switch point is reached: `irq::window`, `schedule` (`thread::reschedule`) and `release_all`. The hart must not be inside an epoch read section
/// (OSP2, SCHED-SMP-SPEC 3.3 as amended 2026-12-04 (b)): it panics, in every build, as the order checker does. Interrupts are off when it can matter (see below).
#[track_caller]
pub fn switch_point(what: &'static str) {
    // (a pin is entered only with preemption disabled, which here is interrupts off: a hart that reaches a switch point with them on, as a call that
    // runs without the big lock does when it asks `released`, is not inside one, and its record may not be read from a thread that can move)
    if !crate::irq::enabled() {
        percpu::this().held.with(|h| h.switch_point(what));
        // (MLK1: a frame operation or guard is no lock the held set sees: a switch inside it would leave this hart's slot marked for the next operation, so none is made;
        // `irq::window` reaches it through here)
        debug_assert!(
            !crate::kmem::frame_ops_held(),
            "a switch point inside a frame operation"
        );
    }
}
