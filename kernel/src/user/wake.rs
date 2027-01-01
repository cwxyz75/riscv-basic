//! Waking the waiters (the answer of a section's end, made after the lock), the cleanup of dead objects, the user-mode counters and the kill request.

use super::*;
use kcore::fbox::FBox;
use kcore::observe::Section;

/// An interrupt source fired (trap context, interrupts off): hand it to the interrupt object that owns it. OSP5 item 4 (OD316, SCHED-SMP-SPEC amendment
/// 2026-12-06 (e)): **no `OBJ0` and no user state**. The owner is read from the source's word with no lock (`kcore::irqown`), and the claim, the flag and
/// the settle are one take of the interrupt object's own `OBJ` (its bindings' ports under their `PORTQ`), through a view over the registry's shared part in
/// an epoch read section, collecting into this hart's interrupt answer (made at boot with a fixed room: nothing is allocated, X8). The wakes are made
/// after the locks, here (K4; `aia::deliver` looks at its route table under the table's own lock, OSP7).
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
    deliver_irq_wakes();
    fired
}

/// IPF2: what this hart's port hooks owe (`kcore::portwait::PortHooks`), done with no lock held (the caller's duty; interrupts off): each marked
/// port's rule under its `PORTQ`, each waiting thread whose priority changed refiled, then the wakes.
pub(crate) fn drain_port_work(hooks: &kcore::portwait::PortHooks, hart: usize) {
    let _ = with_irq_view(|v| {
        while let Some(index) = hooks.take_marked(hart) {
            v.port_drain(index);
        }
        while v.port_refile_next(hooks, hart, thread::waiter_priority) {}
    });
}

/// IPF2: the effective priority of record `rec`'s thread changed; a waiter at a port is listed for a refile on `hart` (interrupts off, any lock held).
/// Whether it was listed.
pub(crate) fn port_priority_changed(
    hooks: &kcore::portwait::PortHooks,
    hart: usize,
    rec: u32,
) -> bool {
    obj_shared().is_some_and(|shared| shared.port_priority_changed(hooks, hart, rec))
}

/// `f` over a view of the object slots with this hart's interrupt answer, in an epoch read section, with no object lock (OSP7: the timer tick's raise, as
/// `irq_fired`'s claim). Interrupts off (a trap's context: nothing re-enters while the answer is out). The wakes `f` collected are made after it. `None` (and `f` not run) before the user state exists.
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
    deliver_irq_wakes();
    Some(r)
}

/// Make the wakes this hart's interrupt answer collected (interrupts off, no object lock held, K4), and empty it: the answer's chain as one batch.
/// Allocates nothing.
fn deliver_irq_wakes() {
    let me = crate::percpu::this();
    let Some(mut ans) = me.irq_ans.take() else {
        return;
    };
    if !ans.is_empty() {
        if let Some(shared) = obj_shared() {
            crate::heap::nofail(|| thread::wake_chain(&mut ans, shared.recs()));
        }
        ans.clear();
    }
    drop(me.irq_ans.put(ans));
}

/// The next wakes this hart's section makes are a direct hand-off to this hart (L24: a `channel_call` that queued its request and blocks next). Set by the
/// call that decided it, read and cleared where its wakes are made (`call::wake_answer`).
pub(super) fn ask_sync_wake() {
    crate::percpu::this()
        .wake_sync
        .store(true, Ordering::Relaxed);
}

/// Wake the threads `tids`, with no lock held. One batch, then the reschedule the wakes asked for, made after the class-N scope of the wakes (T324: a woken
/// thread that preempts this one does so after the wakes, not inside them).
pub(super) fn wake_ids(tids: &[Tid]) {
    irq::off(|| crate::heap::nofail(|| thread::wake_many_quiet(tids)))
}

/// `thread::wake(tid)` with no lock held (see `wake_ids`).
pub(super) fn wake_id(tid: Tid) {
    wake_ids(&[tid]);
}

/// The end of a call (ORG1): pay what the call's own sections left on its **dying list** (the references of the objects it destroyed, the cleanups those
/// objects need, `pay_dying`), then the reaps of the deaths of watched peers (a counter each, one load when none died), then the heap's safe point. No call does cleanup another call left (WOB2: the wakes of a section are made at its end).
pub fn notify() {
    // (nearly every call destroyed nothing that needs cleaning: the loads below are this thread's own list and a counter)
    pay_dying();
    reap_dead_peers();
    crate::heap::service();
}

/// Reap what the deaths of watched peers asked for: a job's exception channel whose user end closed (JBO2). One load of the counter when none died
/// (`Shared::dead_peers_pending`); the swap and the look at what the owner keeps are the reaper's. (A pager whose request channel
/// lost its reader is reaped by its payer's `pay_dying`, AVR1.)
pub(super) fn reap_dead_peers() {
    reap_dead_peers_with(None);
}

/// [`reap_dead_peers`] by a thread that holds a section: what the reaps leave to pay is paid on it.
fn reap_dead_peers_with(held: Option<&mut FBox<Section>>) {
    let Some(shared) = obj_shared() else { return };
    if shared.dead_peers_pending(kcore::object::CLOSE_JOB_EXC) == 0 {
        return;
    }
    // (`debug_stat` 456, a `fault-alloc` kernel's test: the reap is left for a later call of the armed thread's)
    #[cfg(feature = "fault-alloc")]
    if crate::heap::faultalloc::reap_left() {
        return;
    }
    let was = crate::census::enter_off(crate::census::path::OBJECT_CLEANUP);
    reap_dead_peers_in(shared, held);
    crate::census::set_path_off(was);
}

#[inline(never)]
fn reap_dead_peers_in(shared: &kcore::object::Shared<ipc::KObj>, held: Option<&mut FBox<Section>>) {
    if shared.dead_peers_pending(kcore::object::CLOSE_JOB_EXC) != 0 {
        // (KLIM10: the stack of closed channels is taken once, and one step is one job's look, in a section and a pin of its own, a preemption point between two:
        // none is held there. The work is the number of closes, not the number of jobs)
        let mut cursor = super::call::with_section(|s| {
            let _pin = klock::kdomain::pin();
            ksys::exception::reap_job_channels_begin(s, &kmem::lazy_jobs())
        });
        while cursor != 0 {
            let more = super::call::with_section(|s| {
                let _pin = klock::kdomain::pin();
                ksys::exception::reap_job_channels_step(s, &mut kmem::lazy_jobs(), &mut cursor)
            });
            if !more {
                break;
            }
            crate::irq::window();
        }
    }
    // (the reaps close kernel ends: what they freed is on this thread's list)
    match held {
        Some(sec) => pay_on(sec),
        None => {
            pay_dying();
        }
    }
}

/// [`notify`] for a thread that holds a section of a call's (HR2): it takes no second one.
pub(super) fn notify_on(sec: &mut FBox<Section>) {
    pay_on(sec);
    reap_dead_peers_with(Some(sec));
    crate::heap::service();
}

/// [`pay_dying`] on the section the thread holds, whose own list is paid.
pub(super) fn pay_on(sec: &mut FBox<Section>) {
    if thread::dying_get().is_quiet() {
        return;
    }
    debug_assert!(sec.dying().is_quiet(), "a list would be written over");
    sec.put_dying(thread::dying_get());
    thread::dying_put(kcore::dying::Dying::new());
    let _ = super::call::pay(sec, false);
}

/// Pay the calling thread's dying list to the end (ORG1; no object lock held): each slice is a section of its own (`Registry::dying_step`: up to `RELEASE_UNITS`
/// references given back, the bodies finished, or one object's cleanup taken out), the cleanup it handed out is done here with **no lock held**
/// (`destroyed`), and a preemption point (KW1) passes between slices. The call returns with its list empty. A payer called from a cleanup is a no-op: the
/// outer loop pays what the cleanup added (the stack stays one level deep whatever chain of objects holds the next).
#[inline(never)]
pub(crate) fn pay_dying() -> u64 {
    // (AVR1: a pager's death found in what was paid is carried out by `call::pay`, at its end)
    let slices = pay_dying_in(false);
    // (KLIM1: the early returns of `pay_dying_in` reach no `pay`, whose end kicks the collector for the job slots waiting for the unlink)
    if super::collector::unlinks_pending() {
        super::collector::kick();
    }
    slices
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
    if !force && thread::dying_get().is_quiet() {
        return 0;
    }
    // (a thread that pays further up leaves its list to that loop; `call::pay` takes the mark for the payment itself)
    if !thread::paying_enter() {
        return 0;
    }
    thread::paying_leave();
    // (a section of its own, with no `OBJ0` (OLF3): the thread's list is the section's for the payment, which gives it back if the thread pays further up)
    let mut sec = super::call::ending_section();
    sec.put_dying(thread::dying_get());
    thread::dying_put(kcore::dying::Dying::new());
    let slices = super::call::pay(&mut sec, force);
    super::call::give_section(sec);
    slices
}

/// What the destruction of one object calls for, **with no lock held** (the kernel's half of destroying: the registry cannot reach the frame database, the
/// process table or the controllers). A frame of its own: the object is by value, and a registry object is large (KT13).
#[inline(never)]
pub(super) fn destroyed(obj: ipc::KObj, sec: &mut kcore::fbox::FBox<kcore::observe::Section>) {
    // the last handle to a pager: every wait for its pages fails, and the kernel's end of its channel goes (MM9; OMM1, M45: no `OBJ0`; the body is the
    // caller's, its waiters ended and woken, a swap area's I/O undone, the kernel's end closed under the kernel table's `HT`)
    if matches!(obj, ipc::KObj::Pager(_)) {
        super::pagers::pager_destroyed(obj, sec);
        return;
    }
    destroyed_other(obj);
}

/// `destroyed` for every kind but a pager. A frame of its own (KT13).
#[inline(never)]
fn destroyed_other(obj: ipc::KObj) {
    match obj {
        // the object's reference on its VMO goes; a region that still maps it keeps it alive (L15)
        ipc::KObj::Vmo(id, flags) | ipc::KObj::File(id, flags) => {
            crate::vmofam::release_vmo_object(id, flags, None)
        }
        // (a kill cannot be refused, and allocates nothing: an unstarted process's teardown has its sweep's room from `process_create`, T257)
        ipc::KObj::Process(p) if p.kill_on_close && !p.terminated => request_kill(p.pid, -2000),
        // the last handle of a device domain (IOMMU-SPEC 4.5): its destruction begins (6.3 step 1, under `IOMMU`) and is completed
        // with no lock held at the tail of this call or fault (the device worker, ODV1); the object's use of its job goes
        ipc::KObj::IoDomain(d) => {
            crate::iommu::closed(d.domain);
            kmem::jobs().jobs().release(d.job);
        }
        // (ODV3: an interrupt's destruction takes no `OBJ0`: a vector's revoke begins under `AIA` and `IOMMU`, and a wired source's word and route are atomics and `AIA`)
        ipc::KObj::Interrupt(ref i) => interrupt_destroyed(i),
        ipc::KObj::Job(ref j) => job_destroyed(j),
        ipc::KObj::Exception(ref e) => act_on_resolution(exception_gone(e)),
        // (AVR2, AR1: the close of a read request: its record is freed by whoever its word names, which may be a step that is running)
        ipc::KObj::ReadRequest(ref r) => super::pagers::read_request_closed(r.addr),
        // (STR1: the stream's waiters for its seek hold are told it is gone, its record leaves the file, and its reference on the VMO goes)
        ipc::KObj::Stream(s) => super::stream::stream_destroyed(s),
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

/// The last handle of a job's object went (JBO1: its head names nothing and its use of the record goes, then its parent's count; a parent's object
/// that loses its structure reference is destroyed in turn, by this payer's next round. JBO2: its exception channel end goes with it, closed last).
/// A section of its own with no `OBJ0` (OLF3); what it releases is on the thread's list, which the payer's loop pays. A frame of its own (KT13).
#[inline(never)]
fn job_destroyed(j: &ipc::JobObj) {
    super::call::with_section(|s| ksys::job_object_destroyed(s, &mut kmem::lazy_jobs(), j));
}

/// The last handle to an exception was closed without a decision: it is NEXT (EX2). The next level's delivery allocates nothing (the thread's room,
/// OD155 (4)); its room is made whole again best effort (T257). A section of its own with no `OBJ0` (OLF4); the resolution is acted on by the
/// caller, after it. A frame of its own (KT13).
#[inline(never)]
fn exception_gone(e: &ipc::ExceptionObj) -> Option<ksys::exception::Resolved> {
    super::call::with_section(|s| {
        let _pin = klock::kdomain::pin();
        ksys::exception::exception_gone(s, &mut kmem::lazy_jobs(), e)
    })
}

/// How many harts are in (or just entering) user mode now, and the most there have been at once.
pub(super) static USER_NOW: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
pub(super) static USER_MAX: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// A hart is about to return to user mode.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: USER_NOW counts events, far below u64::MAX
pub fn user_mode_entered() {
    // (interrupts are off: every return to user mode is a defined point, X7)
    #[cfg(debug_assertions)]
    crate::thread::assert_no_switch_owed("the return to user mode");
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
    // (cleared first, then raised: a hart that enters between a load of `USER_NOW` and a plain store of it would have its count overwritten)
    USER_MAX.store(0, Ordering::SeqCst);
    USER_MAX.fetch_max(USER_NOW.load(Ordering::SeqCst), Ordering::SeqCst);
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
    // memory (T248); what is left in class N is the wake. Each batch is a section of its own, with a preemption point
    // between them (KW1, AC7: a kill of a process of thousands of threads is not one hold); a thread made meanwhile sees the kill's mark, set before.
    const BATCH: usize = 16;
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
        wake_ids(woken); // (after the section: no thread is woken with a lock held)
        if n == BATCH {
            irq::window();
        }
    }
}

/// End process `pid` with `code`: the mark, and for a process that never ran its teardown, pushed to the teardown worker (OLF3: the caller does not
/// run it, so a kill nests no teardown and costs what the mark costs); a running process's threads are woken, after every lock is let go and sliced
/// (KW1).
pub(super) fn request_kill(pid: u64, code: i32) {
    if mark_killed(pid, code) {
        wake_threads_of(pid);
    }
}

/// The teardown of a process that never ran, which the caller owes (a start that lost to a kill: OLF1): pushed to the teardown worker.
pub(super) fn teardown_unstarted(pid: u64) {
    with_process(pid, |p| crate::deferred::queue_teardown(pid, p));
}

/// The kill's mark. True when the threads of a running process are to be woken. Inside an epoch read section, so the record stays for the look and
/// for the push of its teardown item.
#[inline(never)]
fn mark_killed(pid: u64, code: i32) -> bool {
    // A victim running user code on another hart sees the kill at its next trap: the mark is set first, then the process's attention word moves, and
    // the kick (to the harts that run a thread of this process, KSC2) comes with interrupts off, so a hart that handles the IPI always finds the
    // mark (the next timer tick would do it within a millisecond; this makes it prompt).
    // (OLF1: the mark is one compare-and-swap of the process's words, with no lock: a process never started goes `Created -> Dead`, which a start's
    // `Created -> Starting` loses to; a started one is marked, and a spawn or a start's commit under `PROC` refuses a marked one)
    with_process(pid, |p| {
        let mut never = false;
        crate::smp::raise_attention(
            p.aspace.attention(),
            pid,
            !cfg!(feature = "fault-skip-kill-ipi"),
            || {
                never = p.aspace.life().kill(code) == kcore::procstate::Killed::NeverStarted;
                super::dying::note(p.aspace.index(), pid, super::dying::Stage::Ending);
            },
        );
        if never {
            crate::deferred::queue_teardown(pid, p);
        }
        !never
    })
    .unwrap_or(false)
}
