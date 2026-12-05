//! Waking the waiters: the signal commit after every syscall, the cleanup of dead objects, the user-mode counters and the kill request.

use super::*;

/// An interrupt source fired (trap context, BKL held): hand it to the interrupt object that owns it.
pub fn irq_fired(irq: u32) -> bool {
    with_state(|s| {
        let Some(&Some(obj)) = s.irq_objs.get(irq as usize) else {
            return false;
        };
        ipc::interrupt_fire(&mut s.objs, obj, irq)
    })
}

/// Wake the waiters whose condition the interrupt path changed, without the cleanup `notify` does.
pub fn wake_signal_waiters() {
    commit_wake();
}

/// Wake exactly the threads whose wait the objects touched since the last call can have ended (slice W,
/// W-SPEC section 3): drain the registry's dirty log (and the handles removed without it), let the wait
/// table decide, and wake those threads by id. Called after every syscall and wherever a signal can have
/// changed outside one.
pub fn commit_wake() {
    commit_wake_with(false);
}

/// The object lock's commit-on-drop (W1', SCHED-SMP-SPEC 3.8, L20): called by `irq::without` at the end of every **outermost** critical section, with the
/// lock still held: if the section touched anything a waiter can see, the wait table decides and the waiters are woken before the lock is let go. Then
/// the trap's tail has nothing to commit and can run without the lock.
pub fn commit_if_dirty() {
    if !super::USER_READY.load(Ordering::Acquire) {
        return;
    }
    if with_state(|s| s.objs.has_pending()) || pressure_moved() {
        commit_wake_with(false);
    }
}

/// `commit_wake`, with the wakes placed on this hart as a direct hand-off when `sync` is true (a `channel_call` about to block, L24).
fn commit_wake_with(sync: bool) {
    crate::bkl::ensure(|| commit_wake_held(sync));
}

/// Has the machine's memory-pressure level moved since the objects were last brought up to date (two loads, no lock)? (T320)
fn pressure_moved() -> bool {
    crate::ledger::PRESSURE.moved()
}

pub(super) fn commit_wake_held(sync: bool) {
    // (SFU7: the collector is woken after this closure, when the pressure level moved to one that asks for a pass; the commit runs with the object lock still held by
    // the enclosing section, as its own wakes do)
    let mut wake_collector = false;
    // (the wakes are made in the same critical section as the commit, and as one batch: every woken thread
    // is runnable before any of them runs, T62)
    with_state(|s| {
        let UserState { objs, waits, .. } = s;
        // (T320) the pressure objects follow the level the ledger and the leaf noted: the update logs the objects whose level changed as touched, so the
        // commit below wakes their waiters, once per change. No lock of the ledger or the frames is taken: the level is one atomic word.
        let cell = &crate::ledger::PRESSURE;
        let level = cell.level();
        if level != cell.shown() {
            ipc::sync_pressure_signals(objs, level);
            cell.set_shown(level);
            // (SFU7, OD306: the level is a trigger of the collector, in the section that sees it move: LOW asks, CRITICAL asks and lifts)
            wake_collector = super::collector::level_moved_objs(objs, level);
        }
        // bindings made through a handle that was just removed end (L21c); the ports they leave are touched, so the commit below looks at them
        let gone = objs.take_gone();
        if !gone.is_empty() {
            let mut j_g = kmem::jobs();
            let j = j_g.parts();
            crate::heap::nofail(|| ipc::end_bindings_made_through(objs, j.jobs, &gone));
        }
        // (OF3) the ports' ready lists follow the bound objects touched in this section: brought up to date before a waiter is evaluated, so a port's signal is its
        // list's length (no allocation, and no cost when nothing bound was touched)
        ipc::sync_ports(objs);
        let dirty = objs.take_dirty();
        if dirty.items.is_empty() && !dirty.overflow {
            return;
        }
        let woken = waits.commit(
            |id| ipc::signals_of_object(objs, id),
            |id, f| objs.for_each_binder(id, f),
            |ch, txid| ipc::channel_has_txid(objs, ch, txid),
            &dirty,
        );
        objs.recycle_dirty(dirty);
        // (the scheduler's queues: class N, a wake cannot be refused)
        crate::heap::nofail(|| {
            if sync {
                woken.slices().for_each(thread::wake_many_sync);
            } else {
                woken.slices().for_each(thread::wake_many);
            }
        });
        waits.recycle(woken);
    });
    if wake_collector {
        super::collector::kick();
    }
}

/// Clean up what the syscall destroyed and wake exactly the threads whose wait it ended (slice W: the
/// global wait queue that used to be woken here, OD43, is gone).
pub fn notify() {
    notify_with(false);
}

/// `notify` for a `channel_call` that has queued its request and is about to block: the wake of the server is a direct hand-off (L24).
pub fn notify_sync() {
    notify_with(true);
}

fn notify_with(sync: bool) {
    crate::bkl::ensure(|| notify_held(sync));
}

fn notify_held(sync: bool) {
    cleanup_dead();
    // (MM9) a pager whose request channel lost its reader is dead: the waits for its pages fail
    with_state(|s| {
        // (T324: a swap pager's death undoes its I/O under the memory locks, as a pager's supply takes them)
        let mut mem = crate::vmofam::Session::call();
        ksys::pager::reap_closed_channels(s, &mut mem)
    });
    super::waits::wake_pager_waiters();
    commit_wake_with(sync);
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
    crate::bkl::ensure(cleanup_dead_held);
}

#[allow(clippy::indexing_slicing)] // INVARIANT: as above
fn cleanup_dead_held() {
    let me = thread::current();
    if !with_state(|s| s.begin_cleaning(me)) {
        return; // a cleanup is already running further up this thread's stack; it will see our work
    }
    loop {
        let mut dead = with_state(|s| s.objs.drain_dead());
        if dead.is_empty() {
            // (the empty vector goes back too: a drain leaves the twin without capacity until it does, and the next burial would allocate: KT9)
            with_state(|s| {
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
        with_state(|s| s.objs.recycle(dead)); // (the emptied vector goes back, so the next destruction does not allocate: KT9)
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
        ipc::KObj::Job(j) => kmem::jobs().jobs().release(j.id),
        // the last handle of a device domain (IOMMU-SPEC 4.5): its destruction begins (6.3 step 1, under `IOMMU`) and is completed
        // with no lock held at the tail of this call or fault (`iommu::drain`); the object's use of its job goes
        ipc::KObj::IoDomain(d) => {
            crate::iommu::closed(d.domain);
            kmem::jobs().jobs().release(d.job);
        }
        // the last handle to an exception was closed without a decision: it is NEXT (EX2). The next level's delivery allocates nothing (the
        // thread's room, OD155 (4)); its room is made whole again best effort (T257)
        ipc::KObj::Exception(e) => act_on_resolution(with_state(|s| {
            ksys::exception::exception_gone(s, kmem::jobs().jobs(), &e)
        })),
        // the last handle to a pager: every wait for its pages fails, and the kernel's end of its channel goes (MM9)
        ipc::KObj::Pager(id) => {
            with_state(|s| {
                let mut mem = crate::vmofam::Session::call();
                ksys::pager::pager_destroyed(s, &mut mem, id)
            });
            super::waits::wake_pager_waiters();
        }
        // (IOMMU7: a vector's revoke begins under the object lock, and `drain` completes it with none; it owns no wired source)
        ipc::KObj::Interrupt(i) if i.vector.is_some() => with_state(|_| {
            if let Some(v) = i.vector {
                crate::iommu::vector_closed(v);
            }
        }),
        ipc::KObj::Interrupt(i) => with_state(|s| {
            // mask the source and end its route (its identity is retired by its hart) unless a newer object already owns it
            let owned = matches!(s.irq_objs.get(i.irq as usize), Some(Some(o))
                if matches!(s.objs.get(*o), Some(ipc::KObj::Interrupt(n)) if n.irq == i.irq));
            if !owned {
                if let Some(slot) = s.irq_objs.get_mut(i.irq as usize) {
                    *slot = None;
                }
                crate::aia::release(i.irq);
            }
        }),
        _ => {}
    }
}

/// The teardowns `request_kill` left to the cleaner (T308). A frame of its own, not the cleanup's (KT13). Each teardown ends in a cleanup of its
/// own, which comes back here: a thread already running the list further up its stack returns at once and leaves what it added to the outer
/// loop, which takes the list whole until it is empty. So a teardown run from here nests at most one level, whatever the chain of processes
/// whose objects kill the next (a thousand never-started processes of one dying parent, popped one at a time, overflowed the kernel stack; a
/// chain of processes each holding the last handle to the next, through an exception channel's queue, nested one level per link). The price:
/// a process killed by the cleanup of a teardown run from here is torn down after that teardown's TERMINATED (J8 says so). If the thread's
/// mark cannot be made (no memory), the list is run here, nested, as a kill did before T308.
#[inline(never)]
fn run_deferred_teardowns() {
    let me = thread::current();
    if !with_state(|s| {
        !s.deferred_runners.contains(&me) && s.deferred_runners.try_insert(me).unwrap_or(true)
    }) {
        return; // (this thread runs the list further up; its loop takes what was added)
    }
    loop {
        let pids = with_state(|s| core::mem::take(&mut s.deferred_teardowns));
        if pids.is_empty() {
            break;
        }
        for &pid in &pids {
            teardown(pid);
        }
    }
    with_state(|s| s.deferred_runners.remove(&me));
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
        let (batch, n) = crate::bkl::ensure(|| {
            with_state(|s| {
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
            })
        });
        if n == 0 {
            return;
        }
        let woken: &[Tid] = batch.get(..n).unwrap_or(&[]);
        after = woken.last().copied().unwrap_or(after);
        crate::bkl::ensure(|| crate::heap::nofail(|| thread::wake_many(woken)));
        if sliced && n == BATCH {
            irq::window();
        }
    }
}

pub(super) fn request_kill(pid: u64, code: i32) {
    // (the mark and the teardown in a section; the wakes of a running process's threads after it, sliced when the caller holds no lock: KW1)
    if crate::bkl::ensure(|| request_kill_held(pid, code)) {
        wake_threads_of(pid);
    }
}

/// The kill's section: the mark, and the teardown of a process that never started. True when the threads of a running process are to be woken.
fn request_kill_held(pid: u64, code: i32) -> bool {
    let direct = with_state(|s| {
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
        && with_state(|s| {
            s.is_cleaning(thread::current()) && s.deferred_teardowns.try_reserve(1).is_ok() && {
                s.deferred_teardowns.push(pid);
                true
            }
        });
    if deferred {
        return false;
    }
    if direct {
        teardown(pid);
        return false;
    }
    true
}
