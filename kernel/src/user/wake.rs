//! Waking the waiters (the answer of a section's end, made after the lock), the cleanup of dead objects, the user-mode counters and the kill request.

use super::*;

/// An interrupt source fired (trap context, interrupts off): hand it to the interrupt object that owns it. OSP5 item 4 (OD316, SCHED-SMP-SPEC amendment
/// 2026-12-06 (e)): **no `OBJ0` and no user state**. The owner is read from the source's word with no lock (`kcore::irqown`), and the claim, the flag and
/// the settle are one take of the interrupt object's own `OBJ` (its bindings' ports under their `PORTQ`), through a view over the registry's shared part in
/// an epoch read section, collecting into this hart's interrupt answer (made at boot with a fixed room: nothing is allocated, X8). The wakes are made
/// after the locks: at once when the caller holds no object lock, else at the end of its section (`deliver_wakes`, K4). (The trap paths call it with no
/// object lock: `aia::deliver` looks at its route table under the table's own lock, OSP7.)
pub fn irq_fired(irq: u32) -> bool {
    let (Some(owners), Some(shared), Some(timers)) =
        (irq_owners(), obj_shared(), super::hot::hot_timers())
    else {
        return false; // (no user state yet: no source has an owner)
    };
    if !owners.has(irq) {
        return false;
    }
    let me = crate::percpu::this();
    let Some(mut ans) = me.irq_ans.take() else {
        // (boot made one for every hart, and nothing re-enters while it is out: interrupts are off from the take to the put)
        debug_assert!(false, "this hart's interrupt answer is missing");
        return false;
    };
    let fired = {
        let _pin = klock::kdomain::pin();
        let mut v = kcore::observe::View::new(shared, timers, &mut ans);
        ipc::interrupt_fire_owner(&mut v, owners, irq)
    };
    drop(me.irq_ans.put(ans));
    if !crate::bkl::holds() {
        deliver_irq_wakes();
    }
    fired
}

/// `f` over a view of the object slots with this hart's interrupt answer, in an epoch read section, with no object lock (OSP7: the timer tick's raise, as
/// `irq_fired`'s claim). Interrupts off (a trap's context: nothing re-enters while the answer is out). The wakes `f` collected are made after it, at once
/// when the caller holds no object lock, else at the end of its section. `None` (and `f` not run) before the user state exists.
pub(crate) fn with_irq_view<R>(
    f: impl FnOnce(&mut kcore::observe::View<'_, ipc::KObj>) -> R,
) -> Option<R> {
    let (Some(shared), Some(timers)) = (obj_shared(), super::hot::hot_timers()) else {
        return None;
    };
    let me = crate::percpu::this();
    let Some(mut ans) = me.irq_ans.take() else {
        debug_assert!(false, "this hart's interrupt answer is missing");
        return None;
    };
    let r = {
        let _pin = klock::kdomain::pin();
        let mut v = kcore::observe::View::new(shared, timers, &mut ans);
        f(&mut v)
    };
    drop(me.irq_ans.put(ans));
    if !crate::bkl::holds() {
        deliver_irq_wakes();
    }
    Some(r)
}

/// Has this hart's interrupt answer wakes to make (interrupts off)?
fn irq_wakes_pending() -> bool {
    let me = crate::percpu::this();
    match me.irq_ans.take() {
        Some(a) => {
            let pending = !a.is_empty();
            drop(me.irq_ans.put(a));
            pending
        }
        None => false,
    }
}

/// Make the wakes this hart's interrupt answer collected (interrupts off, no object lock held, K4), and empty it: the threads as one batch, then the
/// records a wake past its room flagged owed. Allocates nothing (the answer keeps its room).
fn deliver_irq_wakes() {
    let me = crate::percpu::this();
    let Some(mut ans) = me.irq_ans.take() else {
        return;
    };
    if !ans.is_empty() {
        crate::heap::nofail(|| {
            ans.threads().slices().for_each(thread::wake_many);
            if ans.owed() {
                if let Some(shared) = obj_shared() {
                    shared.take_owed(&mut |t| thread::wake_many(&[t]));
                }
            }
        });
        ans.clear();
    }
    drop(me.irq_ans.put(ans));
}

/// The end of the outermost critical section (called by `bkl::unlock` with the object lock still held; W-SPEC amendment of 2026-12-04, items 2 and 5; WOB2):
/// what the section's mutations left for the waiters is **taken**, to be woken after the lock is let go (`deliver_wakes`).
/// * the room of the answer this hart's last section took goes back to the registry;
/// * a memory-pressure level that moved wakes the collector, which brings the pressure objects to it (T320, ORG3: the collector's unit, not this section);
/// * the bindings made through the handles the section removed end (L21c: each port that lost one is settled);
/// * the registry's answer (the thread ids whose observers' predicate a mutation made true, in the section that did it) is taken into this hart's cell.
///
/// Returns whether threads are to be woken. Interrupts are off; allocates nothing (KT9). No wake is decided here and none is looked for: the log that was
/// committed at this point is gone.
pub(crate) fn call_end() -> bool {
    if !super::USER_READY.load(Ordering::Acquire) {
        return false;
    }
    let me = crate::percpu::this();
    let mut owed = false;
    let mut kick = false;
    with_state(|s| {
        let UserState { shared, sec, .. } = s;
        let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, sec);
        if let Some(spent) = me.wakes.with(|c| c.take()) {
            // (the answer a hart held while threads were admitted elsewhere is short of their room: its top-up is an ordinary allocation (class R: more than a
            // frame at a thousand threads, which class N may not ask for) and may be refused, in which case the spare is kept short and the audit counts it)
            objs.recycle_notify(spent);
        }
        // (T320, ORG3) the pressure objects follow the level in the collector's own unit: a call's end that sees the level move only kicks it. No lock of the
        // ledger or the frames is taken: the level is one atomic word.
        let cell = &crate::ledger::PRESSURE;
        if cell.level() != cell.shown() {
            kick = true;
        }
        // bindings made through a handle that was just removed end (L21c); the ports they leave are settled, so their pollers are in the answer
        if objs.gone_pending() {
            let gone = objs.take_gone();
            // (the ledger lazily: the bindings' objects are taken between their credits, and OBJ comes before the ledger's gate)
            let mut jobs = kmem::lazy_jobs();
            crate::heap::nofail(|| ipc::end_bindings_made_through(objs, &mut jobs, &gone));
            objs.put_gone(gone);
        }
        if objs.notify_pending() {
            let n = objs.take_notify();
            if n.threads.is_empty() {
                objs.recycle_notify(n);
            } else {
                me.wakes.with(|c| *c = Some(n));
                owed = true;
            }
        }
        // (a wake that found no room in this section's answer flagged its record owed: taken here, so that no waiter is left asleep)
        if objs.answer().owed() {
            objs.answer().clear_owed();
            if let Some(shared) = obj_shared() {
                crate::heap::nofail(|| shared.take_owed(&mut |t| thread::wake_many(&[t])));
            }
        }
        #[cfg(feature = "wait-audit")]
        #[allow(clippy::panic)]
        // INVARIANT: a debug feature (wait-audit): a wait with no observer is a defect
        if let Err(e) = objs.obs_audit_waiting() {
            panic!("wait-audit: {e}");
        }
    });
    if kick {
        me.wake_kick.store(true, Ordering::Relaxed);
    }
    if !owed {
        me.wake_sync.store(false, Ordering::Relaxed); // (a hand-off asked for by a section that woke nobody)
    }
    // (OSP5 item 4: what this hart's external interrupts fired inside the section, collected into its interrupt answer, is woken with the rest)
    owed || kick || irq_wakes_pending()
}

/// Are wakes owed by the section this hart is in (`bkl::flush_wakes`)? Called with the lock held.
pub(crate) fn wakes_owed() -> bool {
    if !super::USER_READY.load(Ordering::Acquire) {
        return false;
    }
    with_state(|s| s.objs().notify_pending() || s.objs().gone_pending())
        || pressure_moved()
        || irq_wakes_pending()
}

/// Has the machine's memory-pressure level moved since the objects were last brought up to date (two loads, no lock)? (T320)
fn pressure_moved() -> bool {
    crate::ledger::PRESSURE.moved()
}

/// Make the wakes `call_end` took, with the object lock let go (interrupts still off): the ids are woken as one batch (every woken thread is runnable before
/// any of them runs, T62), then the reschedule the wakes asked for is the caller's next preemption point. A `channel_call` that queued its request and blocks next
/// asked for a direct hand-off (L24): the threads are placed on this hart.
pub(crate) fn deliver_wakes() {
    let me = crate::percpu::this();
    let sync = me.wake_sync.swap(false, Ordering::Relaxed);
    // (the answer is out of the cell while it is acted on: nothing a wake does can reach it)
    if let Some(n) = me.wakes.with(|c| c.take()) {
        // (the scheduler's queues: class N, a wake cannot be refused)
        crate::heap::nofail(|| {
            if sync {
                n.threads.slices().for_each(thread::wake_many_sync);
            } else {
                n.threads.slices().for_each(thread::wake_many);
            }
        });
        me.wakes.with(|c| *c = Some(n)); // (its room goes back to the registry at this hart's next section)
    }
    if me.wake_kick.swap(false, Ordering::Relaxed) {
        super::collector::kick();
    }
    deliver_irq_wakes();
}

/// The next wake made at the end of this hart's section is a direct hand-off to this hart (L24: a `channel_call` that queued its request and blocks next).
/// Set under the lock by the section that decided it.
pub(super) fn ask_sync_wake() {
    crate::percpu::this()
        .wake_sync
        .store(true, Ordering::Relaxed);
}

/// Wake the threads `tids`, with no object lock held: a caller that holds it (a page fault's handling) lets it go for the wakes and takes it again
/// (`bkl::released`; its sections' ends made their own wakes already). One batch, then the reschedule the wakes asked for, made after the class-N scope of the wakes
/// (T324: a woken thread that preempts this one does so after the wakes, not inside them).
pub(super) fn wake_ids(tids: &[Tid]) {
    let wake = || {
        debug_assert!(
            !crate::bkl::holds(),
            "a thread was woken with the object lock held (K4)"
        );
        irq::off(|| crate::heap::nofail(|| thread::wake_many_quiet(tids)))
    };
    if crate::bkl::holds() {
        crate::bkl::released(wake);
    } else {
        wake();
    }
}

/// `thread::wake(tid)` with no object lock held (see `wake_ids`).
pub(super) fn wake_id(tid: Tid) {
    wake_ids(&[tid]);
}

/// The end of a call (ORG1): pay what the call's own sections left on its **dying list** (the references of the objects it destroyed, the cleanups those
/// objects need, `pay_dying`), then the reaps of the deaths of watched peers (a counter each, one load when none died) and the teardowns kills left
/// (`run_deferred_teardowns`), then the heap's safe point. No call does cleanup another call left (WOB2: the wakes of a section are made at its end).
pub fn notify() {
    notify_with();
}

fn notify_with() {
    // (nearly every call destroyed nothing that needs cleaning: no object lock; the loads below are this thread's own list, two counters and the teardown count)
    if !crate::bkl::holds() {
        pay_dying();
        reap_dead_peers();
        if DEFERRED_PENDING.load(Ordering::SeqCst) != 0 {
            run_deferred_teardowns();
        }
        crate::heap::service();
        return;
    }
    // (a caller that holds the lock at the trap's depth (a call that goes on in the kernel, a teardown a thread makes on its way out, which never returns to a
    // call's end): the lock is let go for the payment, as for the wakes (`wake_ids`), and taken again. Nothing here holds a borrow of the state)
    if !thread::dying_get().is_empty() {
        crate::bkl::released(|| {
            pay_dying();
            reap_dead_peers();
            if DEFERRED_PENDING.load(Ordering::SeqCst) != 0 {
                run_deferred_teardowns();
            }
        });
    }
    crate::heap::service();
}

/// The teardowns a kill left (`request_kill_deferred`), as a count read with no lock.
pub(super) static DEFERRED_PENDING: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// Reap what the deaths of watched peers asked for: a job's exception channel whose user end closed (JBO2). One load of the counter when none died
/// (`Shared::dead_peers_pending`); the swap and the look at what the owner keeps are the reaper's, under the object lock. (A pager whose request channel
/// lost its reader is not reaped here since OMM1: the payer that destroyed the reader queues the memory worker's `PAGER_DEATHS`, and nothing runs on another
/// call's tail.)
pub(super) fn reap_dead_peers() {
    let Some(shared) = obj_shared() else { return };
    if shared.dead_peers_pending(kcore::object::CLOSE_JOB_EXC) == 0 {
        return;
    }
    let was = crate::census::enter_off(crate::census::path::OBJECT_CLEANUP);
    reap_dead_peers_in(shared);
    crate::census::set_path_off(was);
}

#[inline(never)]
fn reap_dead_peers_in(shared: &kcore::object::Shared<ipc::KObj>) {
    if shared.dead_peers_pending(kcore::object::CLOSE_JOB_EXC) != 0 {
        any_state(|s| ksys::exception::reap_closed_job_channels(s, &mut kmem::lazy_jobs()));
    }
    // (the reaps close kernel ends: what they freed is on this thread's list)
    pay_dying();
}

/// Pay the calling thread's dying list to the end (ORG1; no object lock held): each slice is a section of its own (`Registry::dying_step`: up to `RELEASE_UNITS`
/// references given back, the bodies finished, or one object's cleanup taken out), the cleanup it handed out is done here with **no lock held**
/// (`destroyed`), and a preemption point (KW1) passes between slices. The call returns with its list empty. A payer called from a cleanup is a no-op: the
/// outer loop pays what the cleanup added (the stack stays one level deep whatever chain of objects holds the next).
#[inline(never)]
pub(crate) fn pay_dying() -> u64 {
    pay_dying_in(false)
}

/// `pay_dying` that takes its section even when the list is empty (the census check of the wrapper's path, `smp_tests`).
pub(crate) fn pay_dying_for_test() {
    let _ = pay_dying_in(true);
}

/// One slice paid, counted on this hart as it is paid.
pub(crate) fn publish_slice() {
    irq::off(|| {
        crate::percpu::this()
            .slices_paid
            .fetch_add(1, Ordering::Relaxed)
    });
}

/// The slices paid (each a section of its own), counted on this hart (`PerHart::slices_paid`).
fn pay_dying_in(force: bool) -> u64 {
    debug_assert!(
        !crate::bkl::holds(),
        "a dying list is paid with no object lock held (ORG1)"
    );
    // (OMM1: the deaths of watched peers the list's destructions told, reported even when nothing is left to pay: see `call::pay`)
    let mut d = thread::dying_get();
    let dead = d.take_dead_peers();
    if dead != 0 {
        thread::dying_put(d);
        note_dead_peers(dead);
    }
    if !force && thread::dying_get().is_empty() {
        return 0;
    }
    if !thread::paying_enter() {
        return 0;
    }
    let mut slices = 0u64;
    // (ORG5: the payment is the work of the destructions, not of the call that is current: the census's `object_cleanup`)
    let was = crate::census::enter_off(crate::census::path::OBJECT_CLEANUP);
    loop {
        let mut obj: Option<ipc::KObj> = None;
        let out = locked_state(|s| s.objs().dying_step(kcore::object::RELEASE_UNITS, &mut obj));
        note_dead_peers(out.dead_peers);
        if out.units > 0 {
            slices = slices.wrapping_add(1);
            // (published as paid, not at the end: a payer that is preempted between slices is seen by `debug_stat` 333 as having paid them)
            publish_slice();
        }
        if let Some(o) = obj {
            destroyed(o);
        }
        // (the step's `more` was decided before the cleanup ran, and a cleanup puts what it releases on this list: the list itself says whether it is paid)
        if !out.more && thread::dying_get().is_empty() {
            break;
        }
        // (KW1: a preemption point between two slices)
        irq::window();
    }
    thread::paying_leave();
    crate::census::set_path_off(was);
    // (T308: the teardowns kills made from the cleanups ask for, run now that the list is paid: each is its own call's worth of work)
    if DEFERRED_PENDING.load(Ordering::SeqCst) != 0 {
        run_deferred_teardowns();
    }
    slices
}

/// The payer of a dying list was told (`StepOut::dead_peers`) that a destruction destroyed a watched peer: for a pager's request channel the memory worker's
/// `PAGER_DEATHS` is queued (OMM1: legal under any lock, no allocation; the worker walks the pagers once the counter says so).
pub(super) fn note_dead_peers(bits: u8) {
    if bits & (1u8 << kcore::object::CLOSE_PAGER) != 0 {
        crate::deferred::queue_pager_deaths();
    }
}

/// What the destruction of one object calls for, **with no lock held** (the kernel's half of destroying: the registry cannot reach the frame database, the
/// process table or the controllers). A frame of its own: the object is by value, and a registry object is large (KT13).
#[inline(never)]
pub(super) fn destroyed(obj: ipc::KObj) {
    // the last handle to a pager: every wait for its pages fails, and the kernel's end of its channel goes (MM9; OMM1, M45: no `OBJ0`; the body is the
    // caller's, its waiters ended and woken, a swap area's I/O undone, the kernel's end closed under the kernel table's `HT`)
    if matches!(obj, ipc::KObj::Pager(_)) {
        super::pagers::pager_destroyed(obj);
        return;
    }
    destroyed_other(obj);
}

/// `destroyed` for every kind but a pager. A frame of its own (KT13).
#[inline(never)]
fn destroyed_other(obj: ipc::KObj) {
    match obj {
        // the object's reference on its VMO goes; a region that still maps it keeps it alive (L15)
        ipc::KObj::Vmo(id) => crate::vmofam::release_vmo(id),
        // (a kill cannot be refused, and allocates nothing: an unstarted process's teardown has its sweep's room from `process_create`, T257)
        ipc::KObj::Process(p) if p.kill_on_close && !p.terminated => {
            request_kill_deferred(p.pid, -2000)
        }
        // the last handle of a device domain (IOMMU-SPEC 4.5): its destruction begins (6.3 step 1, under `IOMMU`) and is completed
        // with no lock held at the tail of this call or fault (the device worker, ODV1); the object's use of its job goes
        ipc::KObj::IoDomain(d) => {
            crate::iommu::closed(d.domain);
            kmem::jobs().jobs().release(d.job);
        }
        // (ODV3: an interrupt's destruction takes no `OBJ0`: a vector's revoke begins under `AIA` and `IOMMU`, and a wired source's word and route are atomics and `AIA`)
        ipc::KObj::Interrupt(ref i) => interrupt_destroyed(i),
        o @ (ipc::KObj::Job(_) | ipc::KObj::Exception(_)) => {
            act_on_resolution(destroyed_in_state(o))
        }
        _ => {}
    }
}

/// The last handle of an interrupt object went: a vector's revoke begins (IOMMU7: under `AIA` and `IOMMU`; the device worker completes it), a wired source's route
/// ends unless a newer object or a creator holds the source (OSP5 item 4, ODV3: the source's word, taken for the burial by a compare-and-swap, so a creator that
/// claims it meanwhile waits and never has its route ended by this burial). With no lock held.
#[inline(never)]
fn interrupt_destroyed(i: &kcore::ipc::IrqObj) {
    if let Some(v) = i.vector {
        crate::iommu::vector_closed(v);
        return;
    }
    bury_wired(i.irq);
}

/// A wired source's route ends unless a live object or a creator holds the source (the burial of an interrupt object, and a creator's own look after it named its object: its
/// handle was closed in between, ODV3 review M2).
pub(super) fn bury_wired(irq: u32) {
    let (Some(owners), Some(reg)) = (irq_owners(), registry()) else {
        return;
    };
    // (interrupts off from the word's `BURY` to `buried`: a creator waits for it, so this thread is not switched out in between, ODV3 review M3)
    crate::irq::off(|| {
        if owners.release_unless_owned(reg.shared().cells(), irq, |o| {
            ipc::interrupt_owns(reg, o, irq)
        }) {
            crate::aia::release(irq);
            owners.buried(irq);
        }
    });
}

/// The destructions that need the state, each in its one section of the object lock (a frame of its own: KT13). An exception's resolution is acted on by the
/// caller, after the section. What a section releases (a job's structure reference, a pager's kernel end) is on the thread's list, which `pay_dying`'s loop pays.
#[inline(never)]
fn destroyed_in_state(obj: ipc::KObj) -> Option<ksys::exception::Resolved> {
    locked_state(|s| match obj {
        // (JBO1: its head names nothing and its use of the record goes, then its parent's count; a parent's object that loses its structure reference
        // is destroyed in turn, by this payer's next round. JBO2: its exception channel end goes with it, closed last)
        ipc::KObj::Job(ref j) => {
            ksys::job_object_destroyed(s, &mut kmem::lazy_jobs(), j);
            None
        }
        // the last handle to an exception was closed without a decision: it is NEXT (EX2). The next level's delivery allocates nothing (the
        // thread's room, OD155 (4)); its room is made whole again best effort (T257)
        ipc::KObj::Exception(ref e) => {
            ksys::exception::exception_gone(s, &mut kmem::lazy_jobs(), e)
        }
        _ => None,
    })
}

/// The teardowns kills left to the payer (T308). A frame of its own, not the cleanup's (KT13). Each teardown pays its own list, which comes back here: a thread
/// already running the list further up its stack returns at once and leaves what it added to the outer loop, which takes the list whole until it is
/// empty. So a teardown run from here nests at most one level, whatever the chain of processes whose objects kill the next. The price: a process killed by
/// the cleanup of a teardown run from here is torn down after that teardown's TERMINATED (J8 says so).
#[inline(never)]
pub(crate) fn run_deferred_teardowns() {
    // (ORG5: a teardown a kill made is the end of a process, not the work of the call that was current: `thread_end`)
    let was = crate::census::enter_off(crate::census::path::THREAD_END);
    run_deferred_teardowns_in();
    crate::census::set_path_off(was);
}

#[inline(never)]
fn run_deferred_teardowns_in() {
    let me = thread::current();
    if !any_state(|s| {
        !s.deferred_runners.contains(&me) && s.deferred_runners.try_insert(me).unwrap_or(true)
    }) {
        return; // (this thread runs the list further up; its loop takes what was added)
    }
    loop {
        // (at most sixteen a section, popped off the stack: the work is the number deferred, not the number of processes)
        let pids = any_state(|s| {
            let mut pids = [0u64; 16];
            let mut n = 0usize;
            while let (Some(slot), Some(pid)) = (pids.get_mut(n), s.deferred_head) {
                let next = s.procs.get(&pid).and_then(|p| {
                    let mut g = p.lock();
                    g.teardown_deferred = false;
                    g.teardown_next.take()
                });
                s.deferred_head = next;
                *slot = pid;
                n = n.saturating_add(1);
            }
            DEFERRED_PENDING.fetch_sub(n, Ordering::SeqCst);
            (pids, n)
        });
        let (pids, n) = pids;
        if n == 0 {
            break;
        }
        for &pid in pids.iter().take(n) {
            teardown(pid);
        }
    }
    any_state(|s| s.deferred_runners.remove(&me));
}

/// End process `pid` with `code`, from any other thread: a process with no thread yet is
/// torn down at once; a running one is told to die and woken (its thread exits at its next
/// return to user mode).
/// How many harts are in (or just entering) user mode now, and the most there have been at once.
pub(super) static USER_NOW: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
pub(super) static USER_MAX: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// A hart is about to return to user mode.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: USER_NOW counts events, far below u64::MAX
pub fn user_mode_entered() {
    crate::latency::interrupts_on(); // (the return to user mode turns interrupts on: the span ends)
    crate::percpu::this().in_user.store(true, Ordering::SeqCst);
    let now = USER_NOW.fetch_add(1, Ordering::SeqCst) + 1;
    USER_MAX.fetch_max(now, Ordering::SeqCst);
}

/// A hart took a trap from user mode.
pub fn user_mode_left() {
    crate::percpu::this().in_user.store(false, Ordering::SeqCst);
    USER_NOW.fetch_sub(1, Ordering::SeqCst);
}

/// The most harts that were in user mode at the same moment since the last reset.
pub fn max_harts_in_user_mode() -> usize {
    USER_MAX.load(Ordering::SeqCst)
}

pub fn reset_user_mode_high_water() {
    USER_MAX.store(USER_NOW.load(Ordering::SeqCst), Ordering::SeqCst);
}

/// The `time` counter when a whole process last began to end (the kill-latency test).
pub static LAST_EXIT_CYCLES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// End process `pid` with `code` from kernel code (the tests).
pub fn end_process(pid: u64, code: i32) {
    request_kill(pid, code);
}

/// Wake every blocked thread of process `pid` by id (a kill must reach sleepers that are on no
/// queue: futex sleepers).
pub(super) fn wake_threads_of(pid: u64) {
    // (the process's own set of live threads: not a walk of every thread in the system, T191). Sixteen at a time into an array, from the thread
    // after the last one woken (found by a search of the set, not a walk from its start: KW1): no list is made, so a kill cannot be refused for want of
    // memory (T248); what is left in class N is the wake. A caller that holds no lock has each batch in a section of its own, with a preemption point
    // between them (KW1, AC7: a kill of a process of thousands of threads is not one hold); a thread made meanwhile sees the kill's mark, set before.
    const BATCH: usize = 16;
    let sliced = !crate::bkl::holds();
    let mut after = 0;
    loop {
        // (OLF1: the record found with no lock, the set read under its `PROC`; a batch copied out, and nothing is woken with a lock held)
        let (batch, n) = super::with_process(pid, |p| {
            let mut batch = [0; BATCH];
            let mut n: usize = 0;
            for (slot, &t) in batch.iter_mut().zip(p.lock().live_tids.range((
                core::ops::Bound::Excluded(after),
                core::ops::Bound::Unbounded,
            ))) {
                *slot = t;
                n = n.saturating_add(1);
            }
            (batch, n)
        })
        .unwrap_or(([0; BATCH], 0));
        if n == 0 {
            return;
        }
        let woken: &[Tid] = batch.get(..n).unwrap_or(&[]);
        after = woken.last().copied().unwrap_or(after);
        wake_ids(woken); // (after the section: no thread is woken with the object lock held)
        if sliced && n == BATCH {
            irq::window();
        }
    }
}

/// `request_kill` for a process whose last handle went (a destruction's cleanup, ORG1): the mark is set, and the teardown **always** waits on
/// `deferred_teardowns` for the outermost payer (`pay_dying`, `notify`): the note is a link in the process itself, so nothing is allocated.
pub(super) fn request_kill_deferred(pid: u64, code: i32) {
    if request_kill_marked(pid, code, true) {
        wake_threads_of(pid);
    }
}

pub(super) fn request_kill(pid: u64, code: i32) {
    // (the mark, or the exit code of a process that never started, in one section; that process's teardown after it, in sections of its own; the wakes of a running
    // process's threads last, after every lock is let go and sliced when the caller holds none: KW1)
    if request_kill_marked(pid, code, false) {
        wake_threads_of(pid);
    }
}

/// The teardown of a process that never ran, which the caller owes (a start that lost to a kill: OLF1). ORG5: its work is `thread_end`'s, not the call's.
pub(super) fn teardown_unstarted(pid: u64) {
    let was = crate::census::enter_off(crate::census::path::THREAD_END);
    teardown(pid);
    crate::census::set_path_off(was);
}

/// The kill's section: the mark, and the teardown of a process that never started (`defer`: left to the payer). True when the threads of a running process are to be woken.
fn request_kill_marked(pid: u64, code: i32, defer: bool) -> bool {
    let direct = any_state(|s| match s.procs.get(&pid) {
        Some(p) => {
            // A victim running user code on another hart sees the kill at its next trap: the mark is set first, then the process's attention word
            // moves, and the kick (to the harts that run a thread of this process, KSC2) comes in the same locked region, so a hart that handles
            // the IPI always finds the mark (the next timer tick would do it within a millisecond; this makes it prompt).
            // (OLF1: the mark is one compare-and-swap of the process's words, with no lock: a process never started goes `Created -> Dead`, which a
            // start's `Created -> Starting` loses to; a started one is marked, and a spawn or a start's commit under `PROC` refuses a marked one)
            let mut never = false;
            crate::smp::raise_attention(
                p.aspace.attention(),
                pid,
                !cfg!(feature = "fault-skip-kill-ipi"),
                || {
                    never = p.aspace.life().kill(code) == kcore::procstate::Killed::NeverStarted;
                    super::dying::note(pid, super::dying::Stage::Ending);
                },
            );
            never
        }
        None => false,
    });
    // (T308, ORG1: a kill made by a destruction's cleanup leaves the teardown to the outermost payer, which runs it when its list is paid. The note is a flag in the
    // process, set in the section that marked it, so the destruction allocates nothing and cannot be refused room; the runner finds it by a scan)
    if direct && defer {
        any_state(|s| {
            let head = s.deferred_head;
            if let Some(p) = s.shared.procs.get(&pid) {
                let mut g = p.lock();
                if !g.teardown_deferred {
                    g.teardown_deferred = true;
                    g.teardown_next = head;
                    s.deferred_head = Some(pid);
                    // (counted in the section that lists it: the runner pops in a section too, so the count never runs behind)
                    DEFERRED_PENDING.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        return false;
    }
    if direct {
        // (ORG5: the end of a process that never started is `thread_end`'s work, not the kill call's)
        teardown_unstarted(pid);
        return false;
    }
    true
}
