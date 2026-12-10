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
/// * the memory-pressure objects follow the level the ledger noted (settled, so their observers are in the answer; SFU7: the collector is asked when the level calls for a pass);
/// * the bindings made through the handles the section removed end (L21c: each port that lost one is settled);
/// * the registry's answer (the thread ids whose observers' predicate a mutation made true, in the section that did it) is taken into this hart's cell.
///
/// Returns whether threads are to be woken. Interrupts are off; allocates nothing (KT9). No wake is decided here and none is looked for: the log that was
/// committed at this point is gone.
pub(crate) fn collect_wakes() -> bool {
    if !super::USER_READY.load(Ordering::Acquire) {
        return false;
    }
    let me = crate::percpu::this();
    let mut owed = false;
    let mut kick = false;
    with_state(|s| {
        let UserState { objs, .. } = s;
        if let Some(spent) = me.wakes.with(|c| c.take()) {
            // (class N: the answer a hart held while threads were admitted elsewhere is short of their room, and its top-up cannot be refused)
            crate::heap::nofail(|| objs.recycle_notify(spent));
        }
        // (T320) the pressure objects follow the level the ledger and the leaf noted: settled, so their observers are in the answer once per change. No lock of
        // the ledger or the frames is taken: the level is one atomic word.
        let cell = &crate::ledger::PRESSURE;
        let level = cell.level();
        if level != cell.shown() {
            ipc::sync_pressure_signals(objs, level);
            cell.set_shown(level);
            // (SFU7, OD306: the level is a trigger of the collector, in the section that sees it move: LOW asks, CRITICAL asks and lifts)
            kick = super::collector::level_moved_objs(objs, level);
        }
        // bindings made through a handle that was just removed end (L21c); the ports they leave are settled, so their pollers are in the answer
        if objs.gone_pending() {
            let gone = objs.take_gone();
            // (the ledger lazily: the bindings' objects are taken between their credits, and OBJ comes before the ledger's gate)
            let mut jobs = kmem::lazy_jobs();
            crate::heap::nofail(|| ipc::end_bindings_made_through(objs, &mut jobs, &gone));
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
        #[cfg(feature = "wait-audit")]
        #[allow(clippy::panic)]
        // INVARIANT: a debug feature (wait-audit): a wait with no observer is a defect
        if let Err(e) = objs.obs_audit_waiting() {
            panic!("wait-audit: {e}");
        }
        // (OSP7: what a call's `notify` would find to clean, stored at the end of every outermost section of the object lock, after this end's own
        // changes; a section a switch interrupts (`bkl::release_all_quiet`) stores it at its own end, after the thread resumes, and its thread's
        // `notify` comes after that)
        CLEANUP_HINT.store(cleanup_due(s), Ordering::SeqCst);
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
    with_state(|s| s.objs.notify_pending() || s.objs.gone_pending())
        || pressure_moved()
        || irq_wakes_pending()
}

/// Has the machine's memory-pressure level moved since the objects were last brought up to date (two loads, no lock)? (T320)
fn pressure_moved() -> bool {
    crate::ledger::PRESSURE.moved()
}

/// Make the wakes `collect_wakes` took, with the object lock let go (interrupts still off): the ids are woken as one batch (every woken thread is runnable before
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

/// Clean up what the syscall destroyed (slice W: the global wait queue that used to be woken here, OD43, is gone; WOB2: the wakes of a section are made at its end,
/// so nothing is committed here).
pub fn notify() {
    notify_with();
}

/// `notify` for a `channel_call` that has queued its request and is about to block: the wake of the server was made as a direct hand-off at the end of the send's
/// section (`ask_sync_wake`, L24); what is left to do is the cleanup.
pub fn notify_sync() {
    notify_with();
}

fn notify_with() {
    // (OSP7: nearly every call destroyed nothing that needs the cleaning, and left no pager dead and no pager waiter to wake: one load, no object lock)
    if !crate::bkl::holds() && !CLEANUP_HINT.load(Ordering::SeqCst) {
        QUIET_NOTIFIES.fetch_add(1, Ordering::Relaxed);
        crate::heap::service();
        return;
    }
    notify_cleaning();
}

/// The cleaning and the reaps of other calls' destructions (`notify_held`), under the object lock: the work of those destructions, not of the call that is current, so
/// it and the lock's acquisition for it are counted on the path `object_cleanup` (ORG5, (j)); the tag it found is put back.
pub(crate) fn notify_cleaning() {
    let was = crate::census::enter_off(crate::census::path::OBJECT_CLEANUP);
    crate::bkl::ensure(|| notify_held(was));
    crate::census::set_path_off(was);
}

/// Is there anything for `notify` and `cleanup_dead` to do, as the end of the last section of the object lock saw it (OSP7)? The graveyard, a deferred
/// teardown, a destroyed pager channel (its log or its overflow) and a pager waiter to wake all change only under the object lock, and every outermost
/// section's end stores what it left here (`collect_wakes`, after the end's own changes), so a call that finds it false has nothing of its own to clean: its own sections ended before its
/// `notify`. True until the first section (conservative).
static CLEANUP_HINT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// The calls' `notify`s that found nothing to clean and took no object lock, since boot (`debug_stat` 345).
pub static QUIET_NOTIFIES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// What `CLEANUP_HINT` stores: is there anything for the cleaning to do in `s`? Under the object lock.
fn cleanup_due(s: &UserState) -> bool {
    s.objs.has_dead()
        || !s.deferred_teardowns.is_empty()
        || !s.objs.closed_pending(kcore::object::CLOSE_PAGER).is_empty()
        || s.objs.closed_overflow(kcore::object::CLOSE_PAGER)
        || s.pagers.has_woken()
}

/// `call` is the tag of the call whose tail this is: the heap's safe point at the end stays on it.
fn notify_held(call: u16) {
    // (LA1, smoke run 48301462377: the cleaning is other calls' deferred work, run on whichever call is current: a process's teardown or kill (`PI` among its takes), a pager's reaping, the wakes of its waiters. It is counted under its own path, as the other tails' drains are, not under the call's:
    // a call of `syscall_special`'s list that made no donation took `PI` on `PORT_BIND` and on `CHANNEL_CREATE`, each a row of its own. The heap's safe point
    // below stays on the call's path)
    // (ORG5: this ran on `call_tail_drain`; it is `object_cleanup` now, entered by `notify_cleaning`, which runs this)
    cleanup_dead();
    // (MM9) a pager whose request channel lost its reader is dead: the waits for its pages fail
    any_state(|s| {
        // (T324: a swap pager's death undoes its I/O under the memory locks, as a pager's supply takes them)
        let mut mem = crate::vmofam::Session::call();
        ksys::pager::reap_closed_channels(s, &mut mem)
    });
    super::waits::wake_pager_waiters();
    crate::census::set_path_off(call);
    // the safe point where the kernel heap may grow (heap.rs)
    crate::heap::service();
}

/// Do the kernel work that destroying objects calls for: free the pages of a VMO that has
/// no handle left, and kill a process whose last handle was closed. (The registry cannot
/// reach the frame database or the process table, so it hands the dead objects back.)
///
/// Every thread may clean (each drain takes its objects out of the registry atomically and every step
/// below is its own locked section); what a thread must not do is recurse into itself, so a thread
/// already cleaning skips, and its loop sees the work the nested call would have done (T63: the guard used
/// to be one global flag, so while a cleaner was preempted every other hart skipped the cleanup).
#[allow(clippy::indexing_slicing)] // INVARIANT: the irq slot comes from an interrupt object the kernel made, below the table size; the time counter is far below u64::MAX
pub(super) fn cleanup_dead() {
    // (OSP7: nothing to clean, as the last section's end saw it: no object lock, `notify_with`)
    if !crate::bkl::holds() && !CLEANUP_HINT.load(Ordering::SeqCst) {
        return;
    }
    // (one section when the caller holds none: the steps below take `any_state`, which is this section, and a wake they make lets the lock go for it, `wake_ids`)
    let was = crate::census::enter_off(crate::census::path::OBJECT_CLEANUP);
    crate::bkl::ensure(cleanup_dead_held);
    crate::census::set_path_off(was);
}

#[allow(clippy::indexing_slicing)] // INVARIANT: as above
fn cleanup_dead_held() {
    let me = thread::current();
    // (OD322: nearly every call that notifies destroyed nothing and left no teardown: one look, not the cleaning's five sections and their table
    // lookups. A cleanup further up this thread's stack would return here too; what it has left to do it sees in its own loop)
    if any_state(|s| !s.objs.has_dead() && s.deferred_teardowns.is_empty()) {
        return;
    }
    if !any_state(|s| s.begin_cleaning(me)) {
        return; // a cleanup is already running further up this thread's stack; it will see our work
    }
    loop {
        let mut dead = any_state(|s| s.objs.drain_dead());
        if dead.is_empty() {
            // (the empty vector goes back too: a drain leaves the twin without capacity until it does, and the next burial would allocate: KT9)
            any_state(|s| {
                s.objs.recycle(dead);
                s.end_cleaning(me)
            });
            // (T308: the teardowns a kill from this cleanup asked for, now that it is over: each runs its own cleanup, which a teardown inside
            // this one would have skipped as a recursion, leaving the process's objects to be released after its job was credited and it was
            // TERMINATED)
            run_deferred_teardowns();
            return;
        }
        for obj in dead.drain_all() {
            bury(obj);
        }
        any_state(|s| s.objs.recycle(dead)); // (the emptied vector goes back, so the next destruction does not allocate: KT9)
    }
}

/// What the destruction of one object calls for (see `cleanup_dead_held`; a frame of its own: the object is by value, and a registry object is large, KT13).
#[inline(never)]
fn bury(obj: ipc::KObj) {
    match obj {
        // the object's reference on its VMO goes; a region that still maps it keeps it alive (L15)
        ipc::KObj::Vmo(id) => crate::vmofam::release_vmo(id),
        // (a kill cannot be refused, and allocates nothing: an unstarted process's teardown has its sweep's room from `process_create`, T257)
        ipc::KObj::Process(p) if p.kill_on_close && !p.terminated => request_kill(p.pid, -2000),
        // the last handle of a device domain (IOMMU-SPEC 4.5): its destruction begins (6.3 step 1, under `IOMMU`) and is completed
        // with no lock held at the tail of this call or fault (the device worker, ODV1); the object's use of its job goes
        ipc::KObj::IoDomain(d) => {
            crate::iommu::closed(d.domain);
            kmem::jobs().jobs().release(d.job);
        }
        // the last handle to a pager: every wait for its pages fails, and the kernel's end of its channel goes (MM9)
        ipc::KObj::Pager(p) => {
            any_state(|s| {
                let mut mem = crate::vmofam::Session::call();
                ksys::pager::pager_destroyed(s, &mut mem, p)
            });
            super::waits::wake_pager_waiters();
        }
        o @ (ipc::KObj::Job(_) | ipc::KObj::Exception(_) | ipc::KObj::Interrupt(_)) => {
            act_on_resolution(bury_in_state(o))
        }
        _ => {}
    }
}

/// The burials that need the state, each in its one section of the object lock (a frame of its own: KT13). An exception's resolution is acted on by the
/// caller, after the section.
#[inline(never)]
fn bury_in_state(obj: ipc::KObj) -> Option<ksys::exception::Resolved> {
    let mut owed = false;
    let r = any_state(|s| match obj {
        // (JBO1: its head names nothing and its use of the record goes, then its parent's count; a parent's object that loses its structure reference
        // is buried in turn, for this cleanup's next round. JBO2: its exception channel end goes with it, closed last. What the bounded releases leave
        // owed (a channel with many queued handles, a released structure reference) has no close loop here to pay it: the collector is asked, after
        // the section, and pays it in slices (KW1))
        ipc::KObj::Job(ref j) => {
            ksys::job_object_destroyed(s, &mut kmem::lazy_jobs(), j);
            owed = s.objs.owed() > 0;
            None
        }
        // the last handle to an exception was closed without a decision: it is NEXT (EX2). The next level's delivery allocates nothing (the
        // thread's room, OD155 (4)); its room is made whole again best effort (T257)
        ipc::KObj::Exception(ref e) => {
            ksys::exception::exception_gone(s, &mut kmem::lazy_jobs(), e)
        }
        // (IOMMU7: a vector's revoke begins under the object lock, and `drain` completes it with none; it owns no wired source)
        ipc::KObj::Interrupt(ref i) if i.vector.is_some() => {
            if let Some(v) = i.vector {
                crate::iommu::vector_closed(v);
            }
            None
        }
        ipc::KObj::Interrupt(ref i) => {
            // mask the source and end its route (its identity is retired by its hart) unless a newer object already owns it (OSP5 item 4: the source's
            // word, cleared by a compare-and-swap; the newer owner is a live interrupt object of the source, checked under its own lock)
            let objs = &s.objs;
            if s.irq_owners
                .release_unless_owned(objs.shared().cells(), i.irq, |o| {
                    ipc::interrupt_owns(objs, o, i.irq)
                })
            {
                crate::aia::release(i.irq);
            }
            None
        }
        _ => None,
    });
    if owed {
        super::collector::kick();
    }
    r
}

/// The teardowns `request_kill` left to the cleaner (T308). A frame of its own, not the cleanup's (KT13). Each teardown ends in a cleanup of its
/// own, which comes back here: a thread already running the list further up its stack returns at once and leaves what it added to the outer
/// loop, which takes the list whole until it is empty. So a teardown run from here nests at most one level, whatever the chain of processes
/// whose objects kill the next (a thousand never-started processes of one dying parent, popped one at a time, overflowed the kernel stack; a
/// chain of processes each holding the last handle to the next, through an exception channel's queue, nested one level per link). The price:
/// a process killed by the cleanup of a teardown run from here is torn down after that teardown's TERMINATED (J8 says so). If the thread's
/// mark cannot be made (no memory), the list is run here, nested, as a kill did before T308.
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
        let pids = any_state(|s| core::mem::take(&mut s.deferred_teardowns));
        if pids.is_empty() {
            break;
        }
        for &pid in &pids {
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
        let (batch, n) = any_state(|s| {
            let mut batch = [0; BATCH];
            let mut n: usize = 0;
            if let Some(p) = s.procs.get(&pid) {
                for (slot, &t) in batch.iter_mut().zip(p.live_tids.range((
                    core::ops::Bound::Excluded(after),
                    core::ops::Bound::Unbounded,
                ))) {
                    *slot = t;
                    n = n.saturating_add(1);
                }
            }
            (batch, n)
        });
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

pub(super) fn request_kill(pid: u64, code: i32) {
    // (the mark, or the exit code of a process that never started, in one section; that process's teardown after it, in sections of its own; the wakes of a running
    // process's threads last, after every lock is let go and sliced when the caller holds none: KW1)
    if request_kill_held(pid, code) {
        wake_threads_of(pid);
    }
}

/// The kill's section: the mark, and the teardown of a process that never started. True when the threads of a running process are to be woken.
fn request_kill_held(pid: u64, code: i32) -> bool {
    let direct = any_state(|s| {
        let r = match s.procs.get_mut(&pid) {
            Some(p) if p.state == ProcState::Created => {
                p.exit_code = Some(code);
                super::dying::note(pid, super::dying::Stage::Ending);
                true
            }
            Some(p) => {
                // A victim running user code on another hart sees the kill at its next trap: the flag is set first, then the process's attention word
                // moves, and the kick (to the harts that run a thread of this process, KSC2) comes in the same locked region, so a hart that handles
                // the IPI always finds the flag (the next timer tick would do it within a millisecond; this makes it prompt).
                // (the cell's own reference: the mark below borrows the process whole)
                let cell = p.aspace.clone();
                crate::smp::raise_attention(
                    cell.attention(),
                    pid,
                    !cfg!(feature = "fault-skip-kill-ipi"),
                    || {
                        p.killed.get_or_insert(code);
                        super::dying::note(pid, super::dying::Stage::Ending);
                    },
                );
                false
            }
            None => false,
        };
        r
    });
    // (T308: a kill made from inside `cleanup_dead` (a process whose last handle went, an exception dropped) leaves the teardown to the cleaner,
    // which runs it when its loop is over; with no room to note it, it is done here, as before, and its objects may then be released after it
    // is TERMINATED)
    let deferred = direct
        && any_state(|s| {
            s.is_cleaning(thread::current()) && s.deferred_teardowns.try_reserve(1).is_ok() && {
                s.deferred_teardowns.push(pid);
                true
            }
        });
    if deferred {
        return false;
    }
    if direct {
        // (ORG5: the end of a process that never started is `thread_end`'s work, not the kill call's)
        let was = crate::census::enter_off(crate::census::path::THREAD_END);
        teardown(pid);
        crate::census::set_path_off(was);
        return false;
    }
    true
}
