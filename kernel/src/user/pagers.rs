//! The pagers' waits and deaths with **no `OBJ0`** (OMM1): the kernel's half of `ksys::pager` (its [`ksys::pager::Env`]: the registry, the waiters' intrusive
//! list, the kernel's own channel writes, the wakes), a thread's wait for a page of a pager's VMO ([`pager_wait`]) and the memory worker's walk for the
//! pagers whose request channel lost its reader ([`pager_deaths_unit`]).
//!
//! **A wait** is a node on the waiter's own stack, linked into its pager's list under the pager object's `OBJ` in the same hold as the look at the page
//! (P7). The sleep is the prepare-first one (`thread::wait_prepared`): it looks at the node's result word, the process's end word and (in a call) the
//! thread's interrupt flag, atomics all, with no lock; every wait has a 10 ms deadline, whose tick tries the requests not written again and looks for the
//! pager's death (review M3: a dead pager's waiter is answered within the tick, whatever the memory worker's priority). The node never outlives the frame:
//! the wait's exit finds it ended (its result stored by its ender, the last touch) or takes it off the list itself; a node whose pager's object is gone
//! (its body on its way to its destruction, which ends every node) waits for its result first.

use super::*;
use kcore::object::{ObjId, Registry};
use kcore::pager::{WaitHead, WaitNode};
use klock::waitlist::WaitList;

/// The kernel's half of the pagers' steps (see `ksys::pager::Env`).
pub(crate) struct KernelEnv {
    reg: &'static Registry<ipc::KObj>,
    jobs: kmem::LazyJobs,
}

impl KernelEnv {
    /// `None` before the registry is made (boot).
    pub(crate) fn new() -> Option<KernelEnv> {
        Some(KernelEnv {
            reg: registry()?,
            jobs: kmem::lazy_jobs(),
        })
    }
}

impl ksys::pager::Env for KernelEnv {
    fn reg(&self) -> &Registry<ipc::KObj> {
        self.reg
    }

    fn list(&self, head: &mut WaitHead, f: &mut dyn FnMut(&mut WaitList<'_>)) {
        // SAFETY: `head` is a pager's: reached through `ipc::with_pager`, which hands it out only inside the hold of the pager object's `OBJ`, or the body of a
        // destroyed pager that its destroyer owns (no lock reaches it any more). Every node linked through a pager's head is a `pager_wait` frame's (or a host
        // test's), which leaves only after its node was unlinked under that lock (by an ender, whose result store is its last touch, or by its own
        // `pager_wait_leave`), or, when the object is gone, after the destroyer stored its result (`Leave::Gone`).
        let mut l = unsafe { WaitList::new(head) };
        f(&mut l)
    }

    fn write(&mut self, end: ObjId, msg: &[u8]) -> Result<(), Status> {
        kernel_write(end, msg)
    }

    fn close_kernel_end(&mut self, h: Handle) {
        close_kernel_end(h);
    }

    fn wake(&mut self, tids: &[Tid]) {
        super::wake::wake_ids(tids);
    }

    fn jobs(&mut self) -> &mut dyn kcore::job::JobsAt {
        &mut self.jobs
    }
}

/// The kernel's own write of `msg` on the peer of channel end `end` (`ipc::hot::kernel_write`): the bytes staged and an answer fitted before any lock, the
/// write in an epoch read section, the wakes it collected (the reader's) made after it. A queue full to its room is `SHOULD_WAIT` (a pager's queue keeps
/// its room, `channel_reserve_queue`).
#[inline(never)]
fn kernel_write(end: ObjId, msg: &[u8]) -> Result<(), Status> {
    let (Some(shared), Some(timers)) = (obj_shared(), super::hot::hot_timers()) else {
        return Err(Status::BadState);
    };
    let mut data: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    data.try_reserve_exact(msg.len())
        .map_err(|_| Status::NoMemory)?;
    data.extend_from_slice(msg);
    let mut ans = kcore::fbox::FBox::try_new_with(kcore::observe::Answer::new)
        .map_err(|_| Status::NoMemory)?;
    ans.fit(shared).map_err(|_| Status::NoMemory)?;
    let r = {
        let _pin = klock::kdomain::pin();
        let mut v = kcore::observe::View::new(shared, timers, &mut ans);
        ipc::hot::kernel_write(&mut v, end, data, &mut kmem::lazy_jobs())
    };
    if !ans.is_empty() {
        crate::heap::nofail(|| {
            ans.threads().slices().for_each(super::wake::wake_ids);
            if ans.owed() {
                shared.take_owed(&mut |t| super::wake::wake_ids(&[t]));
            }
        });
        ans.clear();
    }
    r.map_err(|e| match e {
        ipc::HotError::Status(s) => s,
        ipc::HotError::Full(_) | ipc::HotError::TooSmall { .. } => Status::ShouldWait,
    })
}

/// Close the kernel's handle `h` in its own table (`HT` of the last instance, then the end's `OBJ`), in a kernel context of its own (its wakes and the
/// destructions it begins paid at its end). Tried again until the context's section can be had: a handle of the kernel's must not leak.
#[inline(never)]
fn close_kernel_end(h: Handle) {
    let mut tries = 0u32;
    let mut cx = loop {
        match super::call::CallCx::kernel() {
            Ok(cx) => break cx,
            Err(_) if tries < 256 => {
                tries = tries.saturating_add(1);
                super::collector::kick();
                // (a pager wait's tick may run this on a page fault's path: a switch point there, X7)
                super::calls::slice_point();
            }
            Err(_) => thread::sleep_ns(1_000_000),
        }
    };
    {
        let mut objs = cx.objs();
        let mut t = ktable().lock();
        let _ = t.close(&mut objs, h);
    }
    super::call::call_end(cx);
}

/// The 10 ms tick of a pager wait.
const TICK_NS: u64 = 10_000_000;

/// Wait for a page of a pager's VMO (MM9, KERNEL-V1-SPEC 4.5, PG1): link a node on this stack into the pager's list (the request goes to the pager once per
/// page), flush, and sleep until the pager supplies the page, fails it, dies, or this thread is killed or interrupted. `Ok` when the page was supplied
/// (the caller tries again) or the wait was cut short by a kill or an interrupt (the return to user mode ends the process, or the access is tried again);
/// `Err` with the pager's status when the page cannot be had. The wait holds no lock.
#[inline(never)]
pub(super) fn pager_wait_page(need: kcore::aspace::PagerNeed, in_call: bool) -> Result<(), Status> {
    let Some(mut env) = KernelEnv::new() else {
        return Err(Status::BadState);
    };
    let mut mem = crate::vmofam::Session::local();
    let Some(obj) = ksys::pager::need_object(&mut mem, &need) else {
        return Err(Status::PeerClosed);
    };
    let node = WaitNode::new(thread::current(), need.vmo, need.page);
    match ksys::pager::pager_wait_begin(&env, &mut mem, &node, need, obj) {
        ksys::pager::Begin::Linked => {}
        ksys::pager::Begin::Present => return Ok(()),
        ksys::pager::Begin::Failed(s) => return Err(s),
    }
    // (the request goes on the channel before the thread sleeps: its reader must see it)
    ksys::pager::pager_flush(&mut env, &mut mem, obj);
    mem.end();
    let aspace = own_pid().and_then(proc_space);
    let swap_page = kcore::swap::on()
        && need.vmo != kcore::swap::ROOM_VMO
        && kcore::swap::area_obj(need.pager).is_some();
    loop {
        thread::wait_prepared(
            || {
                node.result_word() != 0
                    || aspace.as_ref().is_some_and(|a| a.ending() & 1 != 0)
                    || (in_call && thread::interrupt_pending_own())
            },
            || thread::Registered::Yes,
            thread::now_ns().saturating_add(TICK_NS),
        );
        if node.result_word() != 0
            || super::lifecycle::killed_now().is_some()
            || (in_call && super::lifecycle::interrupted_now())
        {
            break;
        }
        // (the tick: the requests not written are tried again, and the pager's channel is looked at: a reader that went is its death, carried out here)
        let unsent = ksys::pager::pager_wait_tick(&mut env, &mut mem, obj);
        mem.end();
        // (KLIM7: the tick may have carried out a swap pager's death, which retires the area's place for the collector's reap; a fault's wait has no call end after it)
        if super::collector::unlinks_pending() {
            super::collector::kick();
        }
        // (T324: a read of a page out on swap that still waits for a frame or a window page: pages are written out, so that one comes free)
        if swap_page && unsent {
            super::calls::swap_pass(
                kcore::reclaim::IDLE_BATCH,
                kcore::reclaim::IDLE_STEPS,
                if in_call {
                    super::calls::Between::Window
                } else {
                    super::calls::Between::Switch
                },
            );
            // (the room the pass made: the read that waited for it begins now, not at the next tick)
            ksys::pager::pager_flush(&mut env, &mut mem, obj);
            mem.end();
        }
    }
    pager_wait_leave(&env, obj, &node, in_call)
}

/// The exit of a pager wait: the node's result, or the node taken off its list; one whose pager's object is gone waits (with no lock) for the destroyer to
/// store its result, which it does for every node of the body (the node must not leave this frame while it may be linked there).
#[inline(never)]
fn pager_wait_leave(
    env: &KernelEnv,
    obj: ObjId,
    node: &WaitNode,
    in_call: bool,
) -> Result<(), Status> {
    loop {
        match ksys::pager::pager_wait_leave(env, obj, node) {
            ksys::pager::Leave::Ended(o) => return o,
            // a fault ignores `thread_interrupt` (the flag stays for the next blocking call); a call whose wait was abandoned because it was interrupted or
            // killed reports INTERRUPTED and takes the flag (a wait an ender answered first keeps it)
            ksys::pager::Leave::Cancelled => {
                let stopped = in_call
                    && (super::lifecycle::killed_now().is_some()
                        || super::lifecycle::take_interrupt());
                return if stopped {
                    Err(Status::Interrupted)
                } else {
                    Ok(())
                };
            }
            ksys::pager::Leave::Gone => {
                thread::wait_prepared(
                    || node.result_word() != 0,
                    || thread::Registered::Yes,
                    thread::now_ns().saturating_add(TICK_NS),
                );
            }
        }
    }
}

/// The memory worker's unit `PAGER_DEATHS` (OMM1, `deferred::queue_pager_deaths`): the walk for the pagers whose request channel lost its reader
/// (`ksys::pager::pager_deaths_run`), with no `OBJ0`.
pub(crate) fn pager_deaths_unit() -> bool {
    // (no call's end pays another's cleanup: the walk is the memory worker's alone, INVARIANTS and the suite's `pager_death_runs_off_the_call_tail`)
    debug_assert!(
        crate::deferred::on_memory_worker(),
        "the walk for dead pagers ran off the memory worker"
    );
    let Some(mut env) = KernelEnv::new() else {
        return false;
    };
    let mut mem = crate::vmofam::Session::local();
    let found = ksys::pager::pager_deaths_run(&mut env, &mut mem);
    mem.end();
    found
}

/// The pagers' leftovers for the leak checks: `(waiters linked, live pagers listed under their jobs)`, with no `OBJ0`.
pub(crate) fn pager_leftovers() -> (usize, usize) {
    KernelEnv::new().map_or((0, 0), |mut env| ksys::pager::pager_leftovers(&mut env))
}

/// Every live pager's waits as text (the stall report).
pub(crate) fn pager_describe() -> alloc::string::String {
    KernelEnv::new().map_or_else(alloc::string::String::new, |mut env| {
        ksys::pager::describe(&mut env)
    })
}

/// `swap_flush_all` with no `OBJ0` (the swap pass's step that queued writes), with interrupts off for the whole step: the pass is run by an idle hart
/// with them on (`thread::idle_main`); the channel write's epoch read section asserts them off, and `ksys::pager::flush_once` ends the family section it
/// opened under a pager's `OBJ` after that take is let go, whose guard would turn them back on with the family's lock held (the old global lock's section had
/// them off before OMM1: the panic of smoke 48891454581). A frame of its own (KT13).
#[inline(never)]
pub(super) fn swap_flush_all() {
    irq::off(|| {
        if let Some(mut env) = KernelEnv::new() {
            let mut mem = crate::vmofam::Session::local();
            ksys::swap::swap_flush_all(&mut env, &mut mem);
            mem.end();
        }
    });
}

/// `swap_done`'s answer with no `OBJ0` (`ksys::swap::swap_answer`). A frame of its own (KT13).
#[inline(never)]
pub(super) fn swap_answer(
    pager: ksys::pager::PagerRef,
    idx: usize,
    status: Result<Status, Status>,
) -> Result<(), Status> {
    let Some(mut env) = KernelEnv::new() else {
        return Err(Status::BadState);
    };
    let mut mem = crate::vmofam::Session::call();
    let r = ksys::swap::swap_answer(&mut env, &mut mem, pager, idx, status);
    mem.end();
    r
}

/// The last handle to a pager went (`wake::destroyed`'s arm, M45): `ksys::pager::pager_destroyed` with no `OBJ0`. A frame of its own (KT13: the body is
/// large).
#[inline(never)]
pub(super) fn pager_destroyed(o: ipc::KObj) {
    let ipc::KObj::Pager(p) = o else { return };
    if let Some(mut env) = KernelEnv::new() {
        let mut mem = crate::vmofam::Session::local();
        ksys::pager::pager_destroyed(&mut env, &mut mem, p);
        mem.end();
    }
}

/// `swap_attach`'s last part with no `OBJ0` (`ksys::swap::swap_attach_finish`), the area's map `held` put in its place on success. A frame of its own (KT13).
#[inline(never)]
pub(super) fn swap_attach_finish(
    at: ksys::swap::Attach,
    held: &mut Option<kcore::swapmap::Held>,
) -> Result<(), Status> {
    let Some(mut env) = KernelEnv::new() else {
        return Err(Status::BadState);
    };
    let mut mem = crate::vmofam::Session::call();
    let r = ksys::swap::swap_attach_finish(&mut env, &mut mem, at, held);
    mem.end();
    r
}

/// `swap_attach`'s map, made and charged to `job` with no section, no lock and no gate held between blocks (`ksys::swap::swap_attach_map`). A frame of its own
/// (KT13).
#[inline(never)]
pub(super) fn swap_attach_map(
    job: kcore::job::JobId,
    slots: u64,
) -> Result<kcore::swapmap::Held, Status> {
    let Some(mut env) = KernelEnv::new() else {
        return Err(Status::BadState);
    };
    ksys::swap::swap_attach_map(&mut env, job, slots)
}

/// A map the attach did not take, dropped (`ksys::swap::swap_attach_unmade`). A frame of its own (KT13).
#[inline(never)]
pub(super) fn swap_attach_unmade(held: Option<kcore::swapmap::Held>) {
    if held.is_none() {
        return;
    }
    // (the registry exists once a call that made a map ran: `swap_attach_map` took it)
    let Some(mut env) = KernelEnv::new() else {
        // (unreachable: the registry exists; a debug kernel stops here rather than leak the map's charge)
        debug_assert!(false, "swap_attach_unmade: no job registry");
        return;
    };
    ksys::swap::swap_attach_unmade(&mut env, held);
}
