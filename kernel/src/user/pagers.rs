//! The pagers' waits and deaths with **no `OBJ0`** (OMM1): the kernel's half of `ksys::pager` (its [`ksys::pager::Env`]: the registry, the waiters' intrusive
//! index, the kernel's own channel writes, the wakes), a thread's wait for a page of a pager's VMO ([`pager_wait_page`]), the flush a read of the request channel
//! makes ([`flush_marked`]) and the deaths the closes of the request channels' readers listed ([`pagers_reap`]).
//!
//! **A wait** is a node on the waiter's own stack, linked into its pager's list under the pager object's `OBJ` in the same hold as the look at the page
//! (P7). The sleep is the prepare-first one (`thread::wait_prepared`): it looks at the node's result word, the process's end word and (in a call) the
//! thread's interrupt flag, atomics all, with no lock. **A wait for a page of a pager's VMO has no deadline** (AVR1, OD417): the requests the full channel refused
//! are written by the pager's own read of that channel (`flush_marked`), the pager's death is the close's own act (`pagers_reap`), and a swap read that cannot
//! begin is an event too (AVR6: its window page comes free with an answer, its frame with a write's answer, a page nothing can free a frame for is NO_MEMORY at
//! once, a page whose slot a call took ends with that call; `ksys::swap`). The node never outlives the frame:
//! the wait's exit finds it ended (its result stored by its ender, the last touch) or takes it off the list itself; a node whose pager's object is gone
//! (its body on its way to its destruction, which ends every node) waits for its result first.

use super::*;
use kcore::object::{ObjId, Registry};
use kcore::pager::{PagerIndex, WaitNode};
use klock::waitlist::{req_at, WaitIndex};

/// The kernel's half of the pagers' steps (see `ksys::pager::Env`).
pub(crate) struct KernelEnv {
    reg: &'static Registry<ipc::KObj>,
    jobs: kmem::LazyJobs,
    /// A read request's step is running in this env (AVR2): the requests a nested ender hands over wait in `queue` until it ends, so that steps do not nest.
    stepping: bool,
    /// The queue's first and last request (addresses of records, 0: none), linked through the records' own `qnext` (each belongs to this thread's step: AR1), so the queue has no
    /// room to run out of and the env stays small (KT13).
    first: usize,
    last: usize,
}

impl KernelEnv {
    /// `None` before the registry is made (boot).
    pub(crate) fn new() -> Option<KernelEnv> {
        Some(KernelEnv {
            reg: registry()?,
            jobs: kmem::lazy_jobs(),
            stepping: false,
            first: 0,
            last: 0,
        })
    }

    /// Queue the request `addr` (this thread owns its step) after the others.
    fn push(&mut self, addr: usize) {
        let rq = req_at(addr);
        rq.set_qnext(0);
        if self.last == 0 {
            self.first = addr;
        } else {
            req_at(self.last).set_qnext(addr);
        }
        self.last = addr;
    }

    /// The next queued request, if any.
    fn pop(&mut self) -> Option<usize> {
        let addr = self.first;
        if addr == 0 {
            return None;
        }
        self.first = req_at(addr).qnext();
        if self.first == 0 {
            self.last = 0;
        }
        Some(addr)
    }

    /// Run the step of the read request `addr` (owned by this thread: its word says STEPPING), then the ones the step's enders queued. A frame of its own (KT13).
    #[inline(never)]
    fn run_step(&mut self, addr: usize) {
        let mut mem = crate::vmofam::Session::local();
        ksys::aread::step(self, &mut mem, addr, ksys::pager::Finder::Flush);
        mem.end();
    }
}

impl ksys::pager::Env for KernelEnv {
    fn reg(&self) -> &Registry<ipc::KObj> {
        self.reg
    }

    fn list(&self, head: &mut PagerIndex, f: &mut dyn FnMut(&mut WaitIndex<'_>)) {
        // SAFETY: `head` is a pager's: reached through `ipc::with_pager`, which hands it out only inside the hold of the pager object's `OBJ`, or the body of a
        // destroyed pager that its destroyer owns (no lock reaches it any more). Every node linked through a pager's head is a `pager_wait` frame's (or a host
        // test's), which leaves only after its node was unlinked under that lock (by an ender, whose result store is its last touch, or by its own
        // `pager_wait_leave`), or, when the object is gone, after the destroyer stored its result (`Leave::Gone`).
        let mut l = unsafe { WaitIndex::new(head) };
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

    fn step_requests(&mut self, reqs: &[usize]) {
        for &addr in reqs {
            if self.stepping {
                // (inside a step: left for the loop of the step that is running; steps never nest)
                self.push(addr);
                continue;
            }
            self.stepping = true;
            self.run_step(addr);
            while let Some(next) = self.pop() {
                self.run_step(next);
            }
            self.stepping = false;
            // (a preemption point between two requests of a batch, KW1)
            super::calls::slice_point();
        }
    }

    fn raise_readable(&mut self, obj: ObjId) {
        read_request_done(obj);
    }

    fn settle_flags(&mut self, obj: ObjId, f: &mut dyn FnMut(&mut u8) -> bool) {
        vmo_flags_settled(obj, f);
    }

    fn fence_wait(&mut self, need: kcore::aspace::PagerNeed) {
        super::fence::wait_for_the_walk(need)
    }

    // (X7: a preemption point, but a switch point on a page fault's path: a fault's own flush may meet a closed peer and end a batch of waiters)
    fn between(&mut self) {
        super::calls::slice_point();
    }

    fn swap_pass(&mut self, in_call: bool) -> u64 {
        // (the thread's own pass, its pages are written out so that a frame comes free; a call's pass has a preemption point between steps, a
        // fault's a switch point)
        super::calls::swap_pass(
            kcore::reclaim::IDLE_BATCH,
            kcore::reclaim::IDLE_STEPS,
            if in_call {
                super::calls::Between::Window
            } else {
                super::calls::Between::Switch
            },
        )
    }

    fn starved_unit(&mut self, prio: u8) {
        crate::deferred::queue_starved(prio);
    }
}

/// A read request is complete: READABLE raised under its `OBJ` and the wakes that made collected and made after it (the request's handle may be closed already: its id then names
/// nothing). No lock held. A frame of its own (KT13).
#[inline(never)]
fn read_request_done(obj: ObjId) {
    with_answer(|v| ipc::read_request_done(v, obj));
}

/// The flags of the VMO object `obj` changed by `f` under its `OBJ`, its word settled and the wakes that made collected and made after the lock (STR7: the level NO_HOLDERS of a file's
/// maker; `f` opens a section of the file's family inside the take, `OBJ` before `VMO`). The object may be gone already: its id then names nothing. No lock held. A frame of its own (KT13).
#[inline(never)]
fn vmo_flags_settled(obj: ObjId, f: &mut dyn FnMut(&mut u8) -> bool) {
    with_answer(|v| {
        ipc::vmo_flags_settled(v, obj, |fl| f(fl));
    });
}

/// A change of an object's word made in a view of the kernel's own answer, and the wakes it collected made after its lock (`read_request_done`'s and `vmo_flags_settled`'s common part). No
/// lock held.
fn with_answer(f: impl FnOnce(&mut kcore::observe::View<'_, ipc::KObj>)) {
    let (Some(shared), Some(timers)) = (obj_shared(), super::hot::hot_timers()) else {
        return;
    };
    // (the answer's room is the kernel's own, as `kernel_write`'s: a wake past it is owed on its record and made by `take_owed` below)
    let Ok(mut ans) = crate::heap::nofail(|| {
        kcore::fbox::FBox::try_new_with(kcore::observe::Answer::new).map_err(|_| Status::NoMemory)
    }) else {
        return;
    };
    let _ = ans.fit(shared);
    {
        let _pin = klock::kdomain::pin();
        let mut v = kcore::observe::View::new(shared, timers, &mut ans);
        f(&mut v);
    }
    if !ans.is_empty() {
        crate::heap::nofail(|| {
            ans.threads().slices().for_each(super::wake::wake_ids);
            if ans.owed() {
                shared.take_owed(&mut |t| super::wake::wake_ids(&[t]));
            }
        });
        ans.clear();
    }
}

/// The first step of a read request just made, in the creating call, with no lock held (AVR2). A frame of its own (KT13).
#[inline(never)]
pub(crate) fn read_request_first_step(addr: usize) {
    let Some(mut env) = KernelEnv::new() else {
        return;
    };
    let mut mem = crate::vmofam::Session::local();
    // (steps never nest: the enders the first step meets queue their requests, which run after it)
    env.stepping = true;
    ksys::aread::first_step(&mut env, &mut mem, addr, true);
    mem.end();
    drop(mem);
    while let Some(next) = env.pop() {
        env.run_step(next);
    }
    env.stepping = false;
    // (KLIM7: a flush may have carried out a swap pager's death, which retires the area's place for the collector's reap)
    if super::collector::unlinks_pending() {
        super::collector::kick();
    }
}

/// The last handle of a read request went and its object is destroyed: the close of AR1, and the end of what a request made from a view counted in the file's `outside` (STR7: read
/// **before** the close, while the record is alive: after it a step may free it). No lock held. A frame of its own (KT13).
#[inline(never)]
pub(crate) fn read_request_closed(addr: usize) {
    let held = {
        let rq = klock::waitlist::req_at(addr);
        rq.view.then_some(rq.vmo)
    };
    if let Some(mut env) = KernelEnv::new() {
        ksys::aread::close(&mut env, addr);
    }
    if let Some(vmo) = held {
        crate::vmofam::end_hold(vmo, kcore::aspace::Hold::NONE);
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
    // (AVR1: the request's staging is the kernel's own, from the class-N reserve (KT9): a refusal of the write is for a full queue or a closed peer only, so a
    // request is never left unsent for want of 40 bytes of heap, with no tick to try it again. The answer's room for wakes is best effort: a wake past it
    // is owed on its record and made by `take_owed` below, none is lost)
    let (data, mut ans) = crate::heap::nofail(|| -> Result<_, Status> {
        let mut data: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        data.try_reserve_exact(msg.len())
            .map_err(|_| Status::NoMemory)?;
        data.extend_from_slice(msg);
        let ans = kcore::fbox::FBox::try_new_with(kcore::observe::Answer::new)
            .map_err(|_| Status::NoMemory)?;
        Ok((data, ans))
    })?;
    let _ = ans.fit(shared);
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
                // (a close on a page fault's path (a pager's death found there): a switch point, X7)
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

/// A thread's wait for a page out on swap, counted while it lasts (`kcore::swap::waiting`: the call that takes a page's slot away asks, after it did, whether any
/// thread waits before it takes a pager's lock): entered **before** the wait's look at the page, left on every way out.
struct SwapWait(bool);

impl SwapWait {
    fn enter(on: bool) -> SwapWait {
        if on {
            kcore::swap::waiting_enter();
        }
        SwapWait(on)
    }
}

impl Drop for SwapWait {
    fn drop(&mut self) {
        if self.0 {
            kcore::swap::waiting_leave();
        }
    }
}

/// Wait for a page of a pager's VMO (MM9, KERNEL-V1-SPEC 4.5, PG1): link a node on this stack into the pager's list (the request goes to the pager once per
/// page), flush, and sleep until the pager supplies the page, fails it, dies, or this thread is killed or interrupted. **There is no deadline** (AVR1, AVR6, OD417):
/// a request the full channel refused is written by the pager's own read, a death is the close's, and a read of a page out on swap that cannot begin ends by an
/// event of its own (`ksys::pager::starved_entry`: its window page, a write's answer that frees a frame, NO_MEMORY at once, the call that took its slot, the
/// area's death). `Ok` when the page was supplied (the caller tries again) or the wait was cut short by a kill, or by an interrupt of a wait that is not `in_call` (the return to user mode ends the
/// process, or the access is tried again); `Err` with the pager's status when the page cannot be had, or INTERRUPTED for an interrupt of a wait `in_call` (the flag is taken). The wait holds no lock.
#[inline(never)]
pub(super) fn pager_wait_page(need: kcore::aspace::PagerNeed, in_call: bool) -> Result<(), Status> {
    pager_wait_page_as(need, in_call, true)
}

/// [`pager_wait_page`]; `stops`: a suspension of the thread stops it in the wait (false for a thread that holds a stream or file hold: the stop would keep the hold, STR1).
/// **A need whose page is `GRANT_KEY` plus a page (STR4)** is a store to a page of a trapped VMO that has no grant: the wait is for the server's grant, in the same index and ended as a stream write's.
pub(super) fn pager_wait_page_as(
    need: kcore::aspace::PagerNeed,
    in_call: bool,
    stops: bool,
) -> Result<(), Status> {
    if need.page >= kcore::pager::GRANT_KEY {
        let from = need
            .page
            .saturating_sub(kcore::pager::GRANT_KEY)
            .saturating_mul(4096);
        let to = from.saturating_add(u64::from(need.pages).saturating_mul(4096));
        return pager_wait_grant_as(need.vmo, (from, to), in_call, stops);
    }
    pager_wait_content_as(need, in_call, stops)
}

/// The wait for a page's contents of [`pager_wait_page_as`]. A frame of its own (KT13).
#[inline(never)]
fn pager_wait_content_as(
    need: kcore::aspace::PagerNeed,
    in_call: bool,
    stops: bool,
) -> Result<(), Status> {
    let Some(mut env) = KernelEnv::new() else {
        return Err(Status::BadState);
    };
    let mut mem = crate::vmofam::Session::local();
    let Some(obj) = ksys::pager::need_object(&mut mem, &need) else {
        return Err(Status::PeerClosed);
    };
    let swap_page = kcore::swap::on()
        && need.vmo != kcore::swap::ROOM_VMO
        && kcore::swap::area_obj(u64::from(need.pager)).is_some();
    // (S8: counted before the look at the page, which is made under the area's lock: a call that frees the slot after the look finds the count)
    let _counted = SwapWait::enter(swap_page);
    // (the priority before the link: the scheduler's lock is not taken under the pager's)
    let wprio = thread::effective_priority_of(thread::current()).unwrap_or(0);
    let mut node = WaitNode::with_prio(thread::current(), need.vmo, need.page, wprio);
    node.set_run(need.pages);
    match ksys::pager::pager_wait_begin(&env, &mut mem, &node, need, obj) {
        ksys::pager::Begin::Linked => {}
        ksys::pager::Begin::Present => return Ok(()),
        ksys::pager::Begin::Failed(s) => return Err(s),
        ksys::pager::Begin::Closed => return Err(Status::BadState),
    }
    // (the request goes on the channel before the thread sleeps: its reader must see it. This thread is the finder of a read that finds no frame: its own
    // pass writes pages out, at its own priority)
    let prio = wprio;
    ksys::pager::pager_flush_as(
        &mut env,
        &mut mem,
        obj,
        ksys::pager::Finder::Waiter { prio, in_call },
    );
    mem.end();
    // (KLIM7: the flush may have carried out a swap pager's death, which retires the area's place for the collector's reap; a fault's wait has no call end after it)
    if super::collector::unlinks_pending() {
        super::collector::kick();
    }
    let aspace = own_pid().and_then(proc_space);
    loop {
        let ready = || {
            node.result_word() != 0
                || aspace.as_ref().is_some_and(|a| a.ending() & 1 != 0)
                || (in_call && thread::interrupt_pending_own())
        };
        sleep_until(&ready, stops);
        // (a return with nothing of these (a stop for a suspended thread, which `wait_prepared` rests after) sleeps again: nothing is polled)
        if node.result_word() != 0
            || super::lifecycle::killed_now().is_some()
            || (in_call && super::lifecycle::interrupted_now())
        {
            break;
        }
    }
    pager_wait_leave(&env, obj, &node, in_call)
}

/// Wait for the pager of file VMO `vmo` to allow growth over bytes `[from, to)` (STR2): the caller's stream write is past the file's limit. A node on this stack is linked into the pager's index,
/// under the key `GRANT_KEY + page` so that it is never a wait for a page, in the same hold of the pager's `OBJ` as the look at the limit (P7); the request (`GRANT`, once per key, for the whole
/// range) is flushed, and the thread sleeps with no lock until a `pager_grant` covers the page at `from`, `pager_fail_grant` ends it with a status, the pager dies (PEER_CLOSED) or its
/// VMO goes (BAD_HANDLE), or it is killed or interrupted (INTERRUPTED). `Ok` when the limit moved (the caller looks again; a kill also ends it `Ok`). **No deadline**, and no stop for a
/// suspension: the caller holds the file's append hold, and nothing a caller controls may keep it. The wait holds no lock. A frame of its own (KT13).
#[inline(never)]
pub(super) fn pager_wait_grant(
    vmo: kcore::aspace::VmoRef,
    (from, to): (u64, u64),
) -> Result<(), Status> {
    pager_wait_grant_as(vmo, (from, to), true, false)
}

/// [`pager_wait_grant`] for a caller that may be a **fault** or a copy (STR4): `in_call` says an interrupt ends the wait INTERRUPTED (a fault's wait is ended by a kill only), `stops` that a suspension of the
/// thread stops it in the wait (false for a thread that holds a stream's holds). A frame of its own (KT13).
#[inline(never)]
pub(super) fn pager_wait_grant_as(
    vmo: kcore::aspace::VmoRef,
    (from, to): (u64, u64),
    in_call: bool,
    stops: bool,
) -> Result<(), Status> {
    let Some(mut env) = KernelEnv::new() else {
        return Err(Status::BadState);
    };
    let mut mem = crate::vmofam::Session::local();
    let Some((pager, obj)) = ksys::pager::grant_object(&mut mem, vmo) else {
        return Err(Status::PeerClosed);
    };
    let page = from / 4096;
    let pages = u32::try_from(to.saturating_sub(from).div_ceil(4096).max(1)).unwrap_or(u32::MAX);
    let need = kcore::aspace::PagerNeed {
        pager,
        vmo,
        page,
        pages,
    };
    // (the priority before the link: the scheduler's lock is not taken under the pager's)
    let wprio = thread::effective_priority_of(thread::current()).unwrap_or(0);
    let mut node = WaitNode::with_prio(
        thread::current(),
        vmo,
        kcore::pager::GRANT_KEY.saturating_add(page),
        wprio,
    );
    node.set_run(pages);
    match ksys::pager::grant_wait_begin(&env, &mut mem, &node, need, obj) {
        ksys::pager::Begin::Linked => {}
        ksys::pager::Begin::Present => return Ok(()),
        ksys::pager::Begin::Failed(s) => return Err(s),
        ksys::pager::Begin::Closed => return Err(Status::BadState),
    }
    // (the request goes on the channel before the thread sleeps: its reader must see it)
    ksys::pager::pager_flush_as(
        &mut env,
        &mut mem,
        obj,
        ksys::pager::Finder::Waiter {
            prio: wprio,
            in_call,
        },
    );
    mem.end();
    sleep_for_grant(&node, in_call, stops);
    pager_wait_leave(&env, obj, &node, in_call)
}

/// Sleep until the node has a result, the process is ending, or (`in_call`) the thread is interrupted, or it is killed (`pager_wait_grant_as`); with no stop point unless `stops`. A frame of its own (KT13).
#[inline(never)]
fn sleep_for_grant(node: &WaitNode, in_call: bool, stops: bool) {
    let aspace = own_pid().and_then(proc_space);
    loop {
        let ready = || {
            node.result_word() != 0
                || aspace.as_ref().is_some_and(|a| a.ending() & 1 != 0)
                || (in_call && thread::interrupt_pending_own())
        };
        sleep_until(&ready, stops);
        if node.result_word() != 0
            || super::lifecycle::killed_now().is_some()
            || (in_call && super::lifecycle::interrupted_now())
        {
            break;
        }
    }
}

/// How a writer's sleep for write-back ended (STR6, [`pager_wait_writeback`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WbEnd {
    /// A wake took the writer's node off its job's list: pages came back.
    Woken,
    /// The wait ended with no wake and no failure (the write is tried again, the node still linked).
    Again,
    /// The VMO has nothing dirty or in transit: a write-back has nothing to give back.
    Nothing,
    /// The pager's wait ended with this status (its death, or a permanent failure of the write-back).
    Pager(Status),
    /// A kill or an interrupt ended the wait.
    Stopped,
}

/// A writer refused at its job's limit waits for pages of its own to be written back (STR6): with a VMO to ask, the writer's node `mine` (linked on its job's list by the caller) and a node of the
/// pager's index under the thread's own key `writeback_key` (a request of its own, which a full channel does not lose) are both on this stack; the request is flushed, and the thread sleeps with no
/// lock until `mine` is woken (the credits of the pages written back: `kcore::dirty`), the pager's node ends (its death PEER_CLOSED, a permanent failure `pager_fail` with kind WRITEBACK, the
/// VMO's end BAD_HANDLE), or the thread is killed or interrupted. With `None` (the count is above 0 but nothing is listed yet: a page is being recorded or credited) it sleeps for `mine` alone. **No
/// deadline**, no stop for a suspension (the caller holds nothing, but a stopped thread would keep its place in the line). The wait holds no lock. A frame of its own (KT13).
#[inline(never)]
pub(super) fn pager_wait_writeback(
    vmo: Option<kcore::aspace::VmoRef>,
    mine: &kcore::dirty::DirtyWaiter,
) -> WbEnd {
    let r = wait_writeback(vmo, mine);
    // (a wake that came before any step above ended the wait another way is the wake: the pages the picked VMO had were what it was for, and the writer's room is there)
    // (not a stop: the interrupt flag is taken by the stop's own call, and the caller passes the wake on)
    if matches!(r, WbEnd::Nothing | WbEnd::Pager(_) | WbEnd::Again) && mine.is_woken() {
        WbEnd::Woken
    } else {
        r
    }
}

/// [`pager_wait_writeback`] without the last word on a wake. A frame of its own (KT13).
#[inline(never)]
fn wait_writeback(vmo: Option<kcore::aspace::VmoRef>, mine: &kcore::dirty::DirtyWaiter) -> WbEnd {
    let Some(vmo) = vmo else {
        sleep_for_writeback(None, mine);
        return stop_or_wake(mine);
    };
    let Some(mut env) = KernelEnv::new() else {
        return WbEnd::Pager(Status::NoMemory);
    };
    let mut mem = crate::vmofam::Session::local();
    let Some((pager, obj)) = ksys::pager::writeback_object(&mut mem, vmo) else {
        return WbEnd::Pager(Status::PeerClosed);
    };
    let need = kcore::aspace::PagerNeed {
        pager,
        vmo,
        page: kcore::pager::writeback_key(thread::current()),
        pages: 1,
    };
    let wprio = thread::effective_priority_of(thread::current()).unwrap_or(0);
    let mut node = WaitNode::with_prio(
        thread::current(),
        vmo,
        kcore::pager::writeback_key(thread::current()),
        wprio,
    );
    node.set_run(1);
    match ksys::pager::writeback_wait_begin(&env, &mut mem, &node, need, obj) {
        ksys::pager::Begin::Linked => {}
        ksys::pager::Begin::Present => return WbEnd::Nothing,
        ksys::pager::Begin::Failed(s) => return WbEnd::Pager(s),
        ksys::pager::Begin::Closed => return WbEnd::Pager(Status::BadState),
    }
    // (the request goes on the channel before the thread sleeps: its reader must see it)
    ksys::pager::pager_flush_as(
        &mut env,
        &mut mem,
        obj,
        ksys::pager::Finder::Waiter {
            prio: wprio,
            in_call: true,
        },
    );
    mem.end();
    sleep_for_writeback(Some(&node), mine);
    let woken = mine.is_woken();
    // (a woken writer leaves the pager's node without taking the thread's interrupt flag: the call that is interrupted takes it)
    let left = pager_wait_leave(&env, obj, &node, !woken);
    if woken {
        return WbEnd::Woken;
    }
    match left {
        Err(Status::Interrupted) => WbEnd::Stopped,
        Err(s) => WbEnd::Pager(s),
        Ok(()) if super::lifecycle::killed_now().is_some() => WbEnd::Stopped,
        Ok(()) => WbEnd::Again,
    }
}

/// The end of a sleep for the writer's node alone: woken, else stopped.
fn stop_or_wake(mine: &kcore::dirty::DirtyWaiter) -> WbEnd {
    if mine.is_woken() {
        WbEnd::Woken
    } else {
        WbEnd::Stopped
    }
}

/// Sleep until `mine` is woken, the pager's node (if there is one) has a result, the process is ending, or the thread is interrupted or killed (`pager_wait_writeback`); no stop point. A frame of
/// its own (KT13).
#[inline(never)]
fn sleep_for_writeback(node: Option<&WaitNode>, mine: &kcore::dirty::DirtyWaiter) {
    let aspace = own_pid().and_then(proc_space);
    loop {
        let ready = || {
            mine.is_woken()
                || node.is_some_and(|n| n.result_word() != 0)
                || aspace.as_ref().is_some_and(|a| a.ending() & 1 != 0)
                || thread::interrupt_pending_own()
        };
        sleep_until(&ready, false);
        if mine.is_woken()
            || node.is_some_and(|n| n.result_word() != 0)
            || super::lifecycle::killed_now().is_some()
            || super::lifecycle::interrupted_now()
        {
            break;
        }
    }
}

/// Sleep until `ready` (prepare-first), with a stop point for a suspension of the thread or without one (`pager_wait_page_as`). A frame of its own (KT13).
#[inline(never)]
fn sleep_until(ready: &dyn Fn() -> bool, stops: bool) {
    if stops {
        thread::wait_prepared(ready, || thread::Registered::Yes, u64::MAX);
    } else {
        thread::wait_unstopping(ready, || thread::Registered::Yes, u64::MAX);
    }
}

/// The memory worker's unit `SWAP_STARVED` (AVR6): a read of a page out on swap found no frame and nothing in flight, in a flush that was no waiter's (a swap pager's
/// answer, the pager's read of its channel). One swap-out pass (the waiters' own), then every area marked starved is flushed: a read that
/// finds a frame begins, one that finds none with nothing in flight ends its page's waiters NO_MEMORY (`ksys::swap::starved_unit_flush`). No lock held. A frame
/// of its own (KT13).
#[inline(never)]
pub(crate) fn starved_unit() {
    let Some(mut env) = KernelEnv::new() else {
        return;
    };
    let _ = super::calls::swap_pass(
        kcore::reclaim::IDLE_BATCH,
        kcore::reclaim::IDLE_STEPS,
        super::calls::Between::Window,
    );
    let mut mem = crate::vmofam::Session::local();
    irq::off(|| ksys::swap::starved_unit_flush(&mut env, &mut mem));
    mem.end();
}

/// The call that took a page's swap slot away (S8) ends the waits for it and flushes the areas (`ksys::swap::swap_slots_taken`). No lock held. A frame of its own (KT13).
#[inline(never)]
pub(crate) fn swap_slots_taken(vmo: kcore::aspace::VmoRef, range: (u64, u64)) {
    let Some(mut env) = KernelEnv::new() else {
        return;
    };
    let mut mem = crate::vmofam::Session::local();
    irq::off(|| ksys::swap::swap_slots_taken(&mut env, &mut mem, vmo, range));
    mem.end();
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
            // (the destroyer stores the result of every node of the body and wakes its thread: no deadline)
            ksys::pager::Leave::Gone => {
                thread::wait_prepared(
                    || node.result_word() != 0,
                    || thread::Registered::Yes,
                    u64::MAX,
                );
            }
        }
    }
}

/// A read of a pager's request channel made room and took the flush mark (`kcore::observe::Answer::take_flush`: the pager's slot plus one): the requests the
/// full channel refused are written now, with **no lock held**, in the reader's own context (the pager's thread: the work is charged to who caused it). A frame of
/// its own (KT13).
#[inline(never)]
pub(crate) fn flush_marked(mark: u32) {
    let Some(mut env) = KernelEnv::new() else {
        return;
    };
    let mut mem = crate::vmofam::Session::local();
    ksys::pager::pager_flush_marked(&mut env, &mut mem, mark);
    mem.end();
}

/// The reaps of listed pagers' deaths a payer made since boot (`debug_stat` 397): the suite sees that a death was carried out by the close's own payer.
static REAPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The waiters registered on swap areas' pagers (`debug_stat` 398, AVR6): the reads waiting for a window page, a frame or their answer, and the room waits. One area's
/// lock at a time (the pager's `OBJ`), a count O(1) each; 0 when nothing waits for swap: the suite's check that a read ended NO_MEMORY at once left nobody registered.
#[cfg(any(not(feature = "release"), feature = "release-suite"))]
pub(crate) fn swap_waiters() -> u64 {
    let Some(env) = KernelEnv::new() else {
        return 0;
    };
    let mut total = 0u64;
    for i in 0..kcore::swap::AREAS {
        if let Some((_, obj)) = kcore::swap::area_at(i) {
            let n = ipc::with_pager(env.reg, obj, |p| {
                let mut n = 0usize;
                ksys::pager::Env::list(&env, &mut p.waiters, &mut |l| n = kcore::pager::count(l));
                n
            })
            .unwrap_or(0);
            total = total.saturating_add(n as u64);
        }
    }
    total
}

/// The reaps made (`debug_stat` 397).
pub(crate) fn reaps() -> u64 {
    REAPS.load(core::sync::atomic::Ordering::Relaxed)
}

/// The deaths the closes of pagers' request-channel readers listed (`Shared::pager_dead_note`), carried out by the payer of the close, **after its section with no
/// lock held**: the dead pager's waiters are answered (`ksys::pager::pagers_reap`; batches of `BATCH` with a preemption point between, KW1). One load when none
/// died. A frame of its own (KT13).
#[inline(never)]
pub(crate) fn pagers_reap() {
    let Some(shared) = super::obj_shared() else {
        return;
    };
    if !shared.pager_dead_pending() {
        return;
    }
    let Some(mut env) = KernelEnv::new() else {
        return;
    };
    let mut mem = crate::vmofam::Session::local();
    if ksys::pager::pagers_reap(&mut env, &mut mem) {
        REAPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    mem.end();
    // (KLIM7: the death of a swap pager retires the area's place for the collector's reap)
    if super::collector::unlinks_pending() {
        super::collector::kick();
    }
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
