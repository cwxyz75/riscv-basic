//! Streams (STR1, OD394; KERNEL-V1-SPEC amendment of 2026-12-20): the transfers `stream_readv` and `stream_writev`, the calls that make and move a stream, `vmo_set_content_size`, and
//! the two holds a transfer may take (a file VMO's **append hold** and a stream's **seek hold**: `kcore::hold`), with **no `OBJ0`** (OMM3).
//!
//! **A transfer** loops over chunks of at most `abi::stream::CHUNK` (64 KiB). For a write: the first chunk is copied from the caller with no hold taken (a page a pager owes is
//! waited for, nothing having happened); the seek hold is taken if the call uses the stream's offset, the append hold if it appends or ends past the content size when it starts;
//! then each chunk is one section of the VMO's family (`Vmos::file_write_step`: the bytes, the marks and the length together), with an interrupt window between chunks. A later
//! chunk's source is copied with the holds held and **no wait**: a page that is not there ends the call with the short count, so a caller cannot keep a hold by never supplying
//! memory. A read copies a chunk out of the section's bytes into a kernel buffer and then to the caller's buffers.
//!
//! **Partial success** (KERNEL-V1-SPEC amendment, item 3): once a byte has moved, whatever stops the call (a failure, an interrupt, a kill) ends it with OK and the count; with none moved
//! it answers the status. The call is never made again from its start: a refusal that is a page the VMO's own pager owes, or a walk's fence, is waited for **inside** the loop
//! (`wait_need`), as `pager_supply_call` does, and the sections' own effects are all or nothing.
//!
//! **The waits** are the holds' (a node on the waiter's stack, linked in the hold's list under the family's lock, woken by the holder's release, first waiter only; the holder runs at the
//! best priority waiting: `kcore::hold`) and the needs of the VMO's own pages and fences. Each is ended by a named event (a release, a supply, a walk's end, a kill or an interrupt);
//! none has a deadline or a retry. **A call holds a reference on the VMO** for its length (`retain_vmo`), so the file's record outlives every node linked in it.

use super::*;
use kcore::aspace::{FileAt, Put};
use kcore::hold::{Acquired, HoldWaiter};
use kcore::pager::WaitHead;
use klock::waitlist::WaitList;

/// A thread that waits for a hold, once it is no longer waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Got {
    /// The caller has the hold.
    Held,
    /// A kill ended the wait: the call is over.
    Killed,
    /// An interrupt ended the wait.
    Interrupted,
    /// The hold went: its stream was destroyed, or the VMO has no file any more.
    Gone,
}

/// Which hold: a file VMO's append hold, or a stream's seek hold (stream `key` of the VMO's file).
#[derive(Clone, Copy)]
enum Which {
    File(kcore::aspace::VmoRef),
    Stream(kcore::aspace::VmoRef, u64),
}

/// Run `f` on the hold's state and its list of waiters, in one section of the VMO's family, which ends before this returns. `None`: the VMO or the stream is not there.
#[inline(never)]
fn with_hold<R>(
    w: Which,
    f: impl FnOnce(&mut kcore::hold::HoldState, &mut WaitList<'_, HoldWaiter>) -> R,
) -> Option<R> {
    let mut mem = crate::vmofam::Session::local();
    let go = |st: &mut kcore::hold::HoldState, head: &mut WaitHead| {
        // SAFETY: `head` is the hold's own list, under the family's lock (this runs in its section), and every node linked through it is a `HoldWaiter` on the stack of a thread
        // in `acquire`, which never lets its frame go while the node may be linked: it unlinks it under this same lock (`leave`), or sees it granted or gone first.
        let mut q = unsafe { WaitList::<HoldWaiter>::new(head) };
        f(st, &mut q)
    };
    let r = match w {
        Which::File(v) => mem.fam(v).vmos.file_hold(v.id, go),
        Which::Stream(v, k) => mem.fam(v).vmos.stream_hold(v.id, k, go),
    };
    mem.end();
    r
}

/// Ask for the hold and wait for it: the hold taken at once if free, else the caller's node is linked at the back and the lend made (in the same hold of the family's lock), and the
/// thread sleeps until the holder hands it over (`granted`), it is killed or interrupted (its node then comes off the list, in O(1)), or the hold goes. No deadline: the holder's release,
/// or the end of the thread's call, is the event (the holder runs at the priority of the best waiter, so the wait is bounded by the hold's own work).
#[inline(never)]
fn acquire(w: Which) -> Got {
    let me = thread::current();
    let node = HoldWaiter::new(me);
    let mut refused = 0u32;
    let entered = irq::off(|| {
        with_hold(w, |st, q| {
            thread::pi_op(|g, sink| {
                st.acquire(q, g, WaitList::id_of(&node), me, sink, &mut refused)
            })
        })
    });
    count_refused(refused);
    match entered {
        None => return Got::Gone,
        Some(Acquired::Held) => return Got::Held,
        Some(Acquired::Queued) => {}
    }
    let aspace = own_pid().and_then(proc_space);
    let stop = || {
        aspace.as_ref().is_some_and(|a| a.ending() & 1 != 0) || super::lifecycle::interrupted_now()
    };
    loop {
        // (no stop for a `thread_suspend`: a thread parked here would be handed the hold and keep it until resumed, and nothing a caller controls may keep a hold)
        let _ = thread::wait_unstopping(
            || node.is_granted() || stop(),
            || thread::Registered::Yes,
            u64::MAX,
        );
        if node.is_granted() || stop() {
            break;
        }
    }
    // (leave: a node the hand-over took off is the waiter's own; one still linked is taken off under the family's lock. A hold whose record is gone was abolished, which marked the node)
    let mut refused = 0u32;
    let left = irq::off(|| {
        with_hold(w, |st, q| {
            // (a node the hold's end took off and marked gone is no longer linked: nothing to leave)
            if node.is_gone() {
                return Left::Gone;
            }
            let granted = node.is_granted();
            if thread::pi_op(|g, sink| {
                st.leave(q, g, WaitList::id_of(&node), granted, sink, &mut refused)
            }) {
                Left::Off
            } else {
                Left::Handed
            }
        })
    });
    count_refused(refused);
    match left {
        // (still linked, and now off the list)
        Some(Left::Off) => {
            if super::lifecycle::killed_now().is_some() {
                Got::Killed
            } else {
                // (the call that reports INTERRUPTED takes the thread's flag)
                super::lifecycle::take_interrupt();
                Got::Interrupted
            }
        }
        // (handed the hold)
        Some(Left::Handed) => Got::Held,
        // (the hold went: its stream was destroyed)
        Some(Left::Gone) | None => Got::Gone,
    }
}

/// The lends a hold's operations found the graph refuse (a cycle, a chain too long: `kcore::hold::counted`) are counted as every refused donation is (`DONATIONS_REFUSED`,
/// SCHED-SMP-SPEC 4.8): the waiter stays queued and is served in its turn.
fn count_refused(n: u32) {
    if n != 0 {
        thread::DONATIONS_REFUSED.fetch_add(u64::from(n), core::sync::atomic::Ordering::Relaxed);
    }
}

/// How a waiter's leave found its node.
enum Left {
    Off,
    Handed,
    Gone,
}

/// The holder lets go: the first waiter, if any, has the hold and is woken, with no lock held. A hold that went (its stream was destroyed) has nothing to release.
#[inline(never)]
fn release(w: Which) {
    let me = thread::current();
    let mut refused = 0u32;
    let next = irq::off(|| {
        with_hold(w, |st, q| {
            thread::pi_op(|g, sink| st.release(q, g, me, sink, &mut refused))
        })
    })
    .flatten();
    count_refused(refused);
    if let Some(t) = next {
        super::wake::wake_id(t);
    }
}

/// The object of a stream was destroyed (the last handle went; with no lock held): every thread waiting for its seek hold is woken, told the hold is gone (`HoldState::abolish`),
/// the stream's record leaves the file's map, and the VMO reference the stream held goes back.
#[inline(never)]
pub(super) fn stream_destroyed(s: ipc::StreamObj) {
    let node = loop {
        loop {
            let mut out: [Tid; 16] = [0; 16];
            let n = irq::off(|| {
                with_hold(Which::Stream(s.vmo, s.key), |st, q| {
                    thread::pi_op(|g, sink| st.abolish(q, g, &mut out, sink))
                })
            })
            .unwrap_or(0);
            if let Some(woken) = out.get(..n) {
                super::wake::wake_ids(woken);
            }
            if n < out.len() {
                break;
            }
        }
        if let kcore::aspace::StreamRemoved::Gone(node) = remove_stream(s) {
            break node;
        }
    };
    // (STR14: the record's hold node goes after the section in which the record went out, with no lock held; it was marked gone in the first batch of the abolish)
    if node != 0 {
        kcore::hold::HoldNodes::retire(&mut thread::HoldNodeTable, node);
    }
    // (STR7: a stream made from a view gives its share of the file's counts back in the section that gives its reference back)
    crate::vmofam::release_vmo_held(
        s.vmo,
        s.view.then_some(kcore::aspace::Hold {
            exec: false,
            write: s.write,
        }),
    );
}

/// Take stream `s` out of its file: whether it had no waiter left, and its hold node if so. A frame of its own (KT13).
#[inline(never)]
fn remove_stream(s: ipc::StreamObj) -> kcore::aspace::StreamRemoved {
    let mut mem = crate::vmofam::Session::call();
    let gone = mem.fam(s.vmo).vmos.stream_remove(s.vmo.id, s.key);
    mem.end();
    gone
}

/// What a wait for the need a refused section left came to.
#[derive(Debug, PartialEq, Eq)]
enum Waited {
    /// The page was supplied or the hold ended: take the section again.
    Again,
    /// A kill ended the wait: the call is over.
    Killed,
    /// A holder will not wait for this (a page another process's pager owes, the caller's own space operation): the call ends with what it has, or, with nothing moved, lets go
    /// of its holds first.
    Short,
    /// The wait ended with this status (the pager's failure, an interrupt).
    Status(Status),
}

/// Wait for the need the refused section posted (the pager need of this thread's record), with no lock held: the page of the VMO's own pager or of a swap area, a walk's fence, a
/// bounded look's preemption point. The kinds are `trap::need_restart`'s, and each is ended by the event it names (a supply, a walk's end, a kill, an interrupt).
#[inline(never)]
fn wait_need(holding: bool) -> Waited {
    let Some(need) = crate::vmofam::take_need() else {
        // (a refusal with no need: not a state a section leaves; the call ends rather than loops)
        return Waited::Status(Status::BadState);
    };
    match need.kind() {
        kcore::aspace::NeedKind::Settle { .. } | kcore::aspace::NeedKind::Stale => {
            irq::window();
            Waited::Again
        }
        kcore::aspace::NeedKind::Look => {
            irq::window();
            if super::lifecycle::killed_now().is_some() {
                super::calls::look_abandon(need.vmo, need.page);
                return Waited::Killed;
            }
            Waited::Again
        }
        kcore::aspace::NeedKind::SpaceOp { pid, token } => {
            // (a hold is not kept for the caller's own address-space operation, which a suspension of it may stretch: the call ends short)
            if holding {
                return Waited::Short;
            }
            match super::spaceop::wait(pid, token, true) {
                super::spaceop::Waited::Remake => Waited::Again,
                super::spaceop::Waited::Interrupted => Waited::Status(Status::Interrupted),
                super::spaceop::Waited::Killed => Waited::Killed,
                super::spaceop::Waited::Own => Waited::Status(Status::BadState),
            }
        }
        kcore::aspace::NeedKind::Fence => {
            // (a holder's wait is not a stop point, as a walk's is not)
            let ended = if holding {
                super::fence::wait_holding(need)
            } else {
                super::fence::wait(need)
            };
            if ended {
                Waited::Again
            } else {
                Waited::Killed
            }
        }
        kcore::aspace::NeedKind::Page => page_wait(need, holding),
    }
}

/// The wait for a page a section needs (a page of the VMO's own swap or of a pager above it). A holder's wait is no stop point (a suspended thread must not keep a hold); the pages of
/// the caller's own buffers are never waited for under a hold (`deliver` and `gather_later` give them back).
#[inline(never)]
fn page_wait(need: kcore::aspace::PagerNeed, holding: bool) -> Waited {
    let r = if holding {
        match need.pager {
            kcore::aspace::LOOK_PAGER | kcore::aspace::FENCE_PAGER => {
                super::waits::pager_wait(need, true)
            }
            _ => super::pagers::pager_wait_page_as(need, true, false),
        }
    } else {
        super::waits::pager_wait(need, true)
    };
    match r {
        Ok(()) if super::lifecycle::killed_now().is_some() => Waited::Killed,
        Ok(()) => Waited::Again,
        Err(status) => Waited::Status(status),
    }
}

/// Run one section of a file call until it answers: `step` is called in a memory section of the call's session (a pager need goes to the thread's record); `Ok(None)` is a slice that
/// ended (a preemption point, then again), a refusal that is a need is waited for, and any other status ends it. A killed thread's call ends with `Interrupted`, which nobody reads.
#[inline(never)]
fn run_steps<T>(
    holding: bool,
    mut step: impl FnMut(&mut ksys::MemCtx<'_, kmem::DirectMap>) -> Result<Option<T>, Status>,
) -> Result<T, Status> {
    loop {
        match super::calls::mem_section(false, &mut step) {
            Ok(Some(done)) => return Ok(done),
            Ok(None) => irq::window(),
            Err(e) if e == ksys::refuse() => match wait_need(holding) {
                Waited::Again => {}
                Waited::Killed | Waited::Short => return Err(Status::Interrupted),
                Waited::Status(s) => return Err(s),
            },
            Err(e) => return Err(e),
        }
        if super::lifecycle::killed_now().is_some() {
            return Err(Status::Interrupted);
        }
    }
}

/// The caller's own reference on the VMO for the length of the call (BAD_HANDLE if it went).
#[inline(never)]
fn retain_vmo(v: kcore::aspace::VmoRef) -> Result<(), Status> {
    let mut mem = crate::vmofam::Session::call();
    let r = mem.fam(v).vmos.retain(v.id);
    mem.end();
    r.map_err(|_| Status::BadHandle)
}

// ---------------------------------------------------------------------------
// The caller's memory: the vector of buffers

/// One buffer of a transfer's vector.
#[derive(Clone, Copy, Debug)]
struct Iov {
    ptr: u64,
    len: u64,
}

/// A transfer's vector, and where the copies are in it.
struct Vector {
    iov: Vec<Iov>,
    total: u64,
    /// The entry the next byte is in, and how far into it.
    at: usize,
    within: u64,
}

/// Why a copy to or from the caller stopped.
enum UserErr {
    /// A page the copy needs is not there and must come from a pager (or a swap area): the need to wait for.
    Need(kcore::aspace::PagerNeed),
    /// The copy's own status (a pointer that is not the caller's).
    Status(Status),
}

/// Copy `len` bytes at `ptr` from the caller, in one section of its address space, with the need a refusal leaves returned (the local session keeps it, none is left in the thread's
/// record). A frame of its own (KT13).
#[inline(never)]
fn user_in(cell: &klock::aslock::AsCell, ptr: u64, len: usize) -> Result<Vec<u8>, UserErr> {
    let _as = cell.lock();
    let mut mem = crate::vmofam::Session::local();
    match copy_from_user_in(cell.held_mut(), &mut mem, ptr, len) {
        Ok(v) => Ok(v),
        Err(e) if e == ksys::refuse() => match mem.take_need() {
            Some(n) => Err(UserErr::Need(n)),
            None => Err(UserErr::Status(e)),
        },
        Err(e) => Err(UserErr::Status(e)),
    }
}

/// `f` until it is not a need, the need waited for between (nothing has happened that the wait could undo): the transfer's record, its vector, its first chunk.
#[inline(never)]
fn waiting<T>(mut f: impl FnMut() -> Result<T, UserErr>) -> Result<T, Status> {
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(UserErr::Status(s)) => return Err(s),
            Err(UserErr::Need(n)) => {
                // (the need was taken from the session: put it where `wait_need` looks)
                crate::vmofam::put_need(n);
                match wait_need(false) {
                    Waited::Again => {}
                    Waited::Killed | Waited::Short => return Err(Status::Interrupted),
                    Waited::Status(s) => return Err(s),
                }
            }
        }
    }
}

/// The transfer's record and its vector (everything the call reads of the caller's memory before it has any effect): the offset word and the vector. INVALID_ARGS for a size that is not
/// the record's, a version the kernel does not know, or a vector whose bytes are more than a space holds; TOO_BIG for more than `abi::stream::IOV_MAX` buffers.
/// The `count` entries of a call's vector at `ptr`, and their total length (at most the user limit).
#[inline(never)]
fn read_iov(
    cell: &klock::aslock::AsCell,
    ptr: u64,
    count: usize,
) -> Result<(Vec<Iov>, u64), Status> {
    let mut iov: Vec<Iov> = Vec::new();
    crate::heap::transient(|| iov.try_reserve_exact(count)).map_err(|_| Status::NoMemory)?;
    let mut total = 0u64;
    if count > 0 {
        let raw = waiting(|| user_in(cell, ptr, count.saturating_mul(abi::stream::IOV_BYTES)))?;
        let (entries, _) = raw.as_chunks::<{ abi::stream::IOV_BYTES }>();
        for e in entries {
            let (p, l) = e.split_at(8);
            let ptr = u64::from_le_bytes(p.try_into().unwrap_or([0; 8]));
            let len = u64::from_le_bytes(l.try_into().unwrap_or([0; 8]));
            total = total
                .checked_add(len)
                .filter(|&t| t <= abi::user::TOP)
                .ok_or(Status::InvalidArgs)?;
            iov.push(Iov { ptr, len });
        }
    }
    Ok((iov, total))
}

#[inline(never)]
fn read_vector(cell: &klock::aslock::AsCell, a: [u64; 6]) -> Result<(Vector, u64), Status> {
    if a[2] != abi::stream::ARGS_BYTES as u64 {
        return Err(Status::InvalidArgs);
    }
    let rec = waiting(|| user_in(cell, a[1], abi::stream::ARGS_BYTES))?;
    let word = |i: usize| {
        let mut b = [0u8; 8];
        for (d, s) in b.iter_mut().zip(rec.iter().skip(i.saturating_mul(8))) {
            *d = *s;
        }
        u64::from_le_bytes(b)
    };
    let (version, iov_ptr, count, offset) = (word(0), word(1), word(2), word(3));
    if version != abi::stream::ARGS_V1 {
        return Err(Status::InvalidArgs);
    }
    if count > abi::stream::IOV_MAX {
        return Err(Status::TooBig);
    }
    let count = count as usize;
    let (iov, total) = read_iov(cell, iov_ptr, count)?;
    Ok((
        Vector {
            iov,
            total,
            at: 0,
            within: 0,
        },
        offset,
    ))
}

impl Vector {
    /// The next piece of the vector: its address and how many bytes of it there are (at most `want`), the entries with no bytes left skipped. `None` at its end.
    fn piece(&mut self, want: usize) -> Option<(u64, usize)> {
        loop {
            let e = *self.iov.get(self.at)?;
            let left = e.len.saturating_sub(self.within);
            if left == 0 {
                self.at = self.at.saturating_add(1);
                self.within = 0;
                continue;
            }
            let n = (left.min(want as u64)).min(super::trap::COPY_CHUNK as u64) as usize;
            return Some((e.ptr.saturating_add(self.within), n));
        }
    }

    /// `n` bytes of the piece `piece` returned were used.
    fn advance(&mut self, n: usize) {
        self.within = self.within.saturating_add(n as u64);
    }
}

/// Copy bytes from the caller's vector into `out` (appended) until it holds `target` bytes or the vector ends: what stopped the copy short, if anything did. The vector moves
/// only past the pieces copied, so a copy that is made again after a wait goes on from there.
#[inline(never)]
fn gather(
    cell: &klock::aslock::AsCell,
    vec: &mut Vector,
    target: usize,
    out: &mut Vec<u8>,
) -> Option<UserErr> {
    while out.len() < target {
        let left = target.saturating_sub(out.len());
        let (ptr, n) = vec.piece(left)?;
        match user_in(cell, ptr, n) {
            Ok(bytes) => {
                out.extend_from_slice(&bytes);
                vec.advance(n);
            }
            Err(e) => return Some(e),
        }
    }
    None
}

/// Copy `data` out to the caller's vector from where `vec` is, a piece at a time, each piece all or nothing (the destination is verified, then written). The bytes copied, and what
/// stopped the copy short.
#[inline(never)]
fn scatter(
    cell: &klock::aslock::AsCell,
    vec: &mut Vector,
    data: &[u8],
) -> (usize, Option<UserErr>) {
    let mut done = 0usize;
    while done < data.len() {
        let left = data.len().saturating_sub(done);
        let Some((ptr, n)) = vec.piece(left) else {
            return (done, None);
        };
        let Some(piece) = data.get(done..done.saturating_add(n)) else {
            return (done, Some(UserErr::Status(Status::BadState)));
        };
        if let Err(e) = user_out(cell, ptr, piece) {
            return (done, Some(e));
        }
        vec.advance(n);
        done = done.saturating_add(n);
    }
    (done, None)
}

/// One piece to the caller: verified writable, then written, under the address-space lock. A frame of its own (KT13).
#[inline(never)]
fn user_out(cell: &klock::aslock::AsCell, ptr: u64, bytes: &[u8]) -> Result<(), UserErr> {
    let _as = cell.lock();
    let mut mem = crate::vmofam::Session::local();
    let r = kcore::usercopy::verify_writable_in(cell.held_mut(), &mut mem, ptr, bytes.len())
        .and_then(|()| {
            kcore::usercopy::copy_to_user_verified_in(cell.held_mut(), &mut mem, ptr, bytes)
        });
    match r {
        Ok(()) => Ok(()),
        Err(e) if e == ksys::refuse() => match mem.take_need() {
            Some(n) => Err(UserErr::Need(n)),
            None => Err(UserErr::Status(e)),
        },
        Err(e) => Err(UserErr::Status(e)),
    }
}

// ---------------------------------------------------------------------------
// The transfer

/// The stream behind the caller's handle, which carries `need` (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED). No lock is held after it: the call is linearised here.
#[inline(never)]
fn resolve_stream(
    cx: &mut super::call::CallCx,
    h: u64,
    need: Rights,
) -> Result<ipc::StreamObj, Status> {
    let (objs, caller) = cx.split();
    let was = irq::save_and_disable();
    let r = {
        let _pin = klock::kdomain::pin();
        ipc::stream_of(objs.registry_for_call(), caller.handles, Handle(h), need)
    };
    irq::restore(was);
    r
}

/// `stream_readv(stream, args, size) -> count` and `stream_writev(stream, args, size) -> count`.
#[inline(never)]
pub(super) fn xfer_call(cx: &mut super::call::CallCx, writing: bool, a: [u64; 6]) -> Reply {
    let aspace = cx.aspace().clone();
    let cell: &klock::aslock::AsCell = &aspace;
    // (the handle first: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED come before the record's INVALID_ARGS)
    let need = if writing { Rights::WRITE } else { Rights::READ };
    let st = match resolve_stream(cx, a[0], need) {
        Ok(s) => s,
        Err(e) => return bad(e),
    };
    let (vec, offset) = match read_vector(cell, a) {
        Ok(v) => v,
        Err(e) => return bad(e),
    };
    if let Err(e) = retain_vmo(st.vmo) {
        return bad(e);
    }
    let job = cx.job;
    let r = if writing {
        write_reply(cell, (st, job), vec, offset)
    } else {
        read_reply(cell, st, vec, offset)
    };
    crate::vmofam::release_vmo(st.vmo);
    r
}

/// A read's answer: the count, or the status. A frame of its own (KT13).
#[inline(never)]
fn read_reply(cell: &klock::aslock::AsCell, st: ipc::StreamObj, vec: Vector, offset: u64) -> Reply {
    match read_call(cell, st, vec, offset) {
        Ok(n) => Ok((Some(n), None)),
        Err(e) => bad(e),
    }
}

/// A write's answer: the count, or the status; QUOTA at a job's limit with nothing moved carries the answer's `a2` (STR25: 1 if pages not written back yet are paid for at or below the job that
/// refused, else 0). A frame of its own (KT13).
#[inline(never)]
fn write_reply(
    cell: &klock::aslock::AsCell,
    (st, job): (ipc::StreamObj, JobId),
    vec: Vector,
    offset: u64,
) -> Reply {
    match write_call(cell, (st, job), vec, offset) {
        Ok(n) => Ok((Some(n), None)),
        Err(Stop::Quota(a2)) => Err((Status::Quota, None, Some(a2))),
        // (every QUOTA of the call names `a2`, 0 when no limit's count was read: the register is the caller's own argument otherwise)
        Err(Stop::Status(Status::Quota)) => Err((Status::Quota, None, Some(0))),
        Err(Stop::Status(e)) => bad(e),
    }
}

/// The stream's flags, seek offset and the content size (BAD_HANDLE: the stream is gone).
#[inline(never)]
fn view(st: ipc::StreamObj) -> Result<(u32, u64, u64), Status> {
    let mut mem = crate::vmofam::Session::local();
    let v = mem.fam(st.vmo).vmos.stream_view(st.vmo.id, st.key);
    mem.end();
    v.ok_or(Status::BadHandle)
}

/// Set the stream's seek offset after a transfer that used it.
#[inline(never)]
fn set_seek(st: ipc::StreamObj, pos: u64) {
    let mut mem = crate::vmofam::Session::local();
    mem.fam(st.vmo).vmos.stream_set_seek(st.vmo.id, st.key, pos);
    mem.end();
}

/// The status of a refused hold: nothing moved yet, so it is the call's.
fn held_status(g: Got) -> Status {
    match g {
        Got::Interrupted | Got::Killed => Status::Interrupted,
        Got::Gone | Got::Held => Status::BadHandle,
    }
}

/// The start of a write: the offset checked, the stream's flags, and the first chunk copied with nothing held (a page a pager owes is waited for) into `buf`. A frame of its own, so that its locals
/// are not in the call's while the chunks go (KT13).
#[inline(never)]
fn write_prepare(
    cell: &klock::aslock::AsCell,
    st: ipc::StreamObj,
    (vec, buf): (&mut Vector, &mut Vec<u8>),
    offset: u64,
) -> Result<u32, Status> {
    if offset != abi::stream::AT_SEEK && offset > abi::user::TOP {
        return Err(Status::InvalidArgs);
    }
    let (flags, _, _) = view(st)?;
    let first = (vec.total).min(abi::stream::CHUNK as u64) as usize;
    crate::heap::transient(|| buf.try_reserve_exact(first)).map_err(|_| Status::NoMemory)?;
    gather_waiting(cell, vec, first, buf)?;
    Ok(flags)
}

/// Why a chunk of a write did not go: a status, or (STR25) QUOTA at a job's limit with the answer's `a2`: 1 if pages of a file that are not written back yet are paid for by the job that refused or
/// one below it, else 0. One word like `Status`, carried by the `Err` of the chunks' results (so that no frame of the chain has a parameter for it: KT13). The kernel waits for nothing (OD451).
enum Stop {
    Status(Status),
    Quota(u64),
}

impl From<Status> for Stop {
    fn from(s: Status) -> Stop {
        Stop::Status(s)
    }
}

/// A write, after its vector is read and its stream and VMO are held by the call: the first chunk is copied with nothing held (a page a pager owes is waited for), then the
/// holds are taken in their order (the stream's seek hold, then the VMO's append hold), and the chunks go one section each. A frame of its own (KT13).
#[inline(never)]
fn write_call(
    cell: &klock::aslock::AsCell,
    (st, job): (ipc::StreamObj, JobId),
    mut vec: Vector,
    offset: u64,
) -> Result<u64, Stop> {
    let use_seek = offset == abi::stream::AT_SEEK;
    let mut buf: Vec<u8> = Vec::new();
    let flags = write_prepare(cell, st, (&mut vec, &mut buf), offset)?;
    if vec.total == 0 {
        return Ok(0);
    }
    // (the seek hold first, the append hold second: the order every call takes them in)
    if use_seek {
        let got = acquire(Which::Stream(st.vmo, st.key));
        if got != Got::Held {
            return Err(held_status(got).into());
        }
    }
    let r = write_appending(
        cell,
        (st, job),
        (flags, offset, use_seek),
        (&mut vec, &mut buf),
    );
    if use_seek {
        release(Which::Stream(st.vmo, st.key));
    }
    r
}

/// The append hold of a write, if it needs it (an append, or a write that ends past the content size when it starts), and the chunks. A frame of its own (KT13).
#[inline(never)]
fn write_appending(
    cell: &klock::aslock::AsCell,
    (st, job): (ipc::StreamObj, JobId),
    (flags, offset, use_seek): (u32, u64, bool),
    (vec, buf): (&mut Vector, &mut Vec<u8>),
) -> Result<u64, Stop> {
    let (_, seek, content) = view(st)?;
    let appending = flags & abi::stream::APPEND as u32 != 0;
    let start = if use_seek { seek } else { offset };
    let past = start.checked_add(vec.total).is_none_or(|end| end > content);
    let held = appending || past;
    if held {
        let got = acquire(Which::File(st.vmo));
        if got != Got::Held {
            return Err(held_status(got).into());
        }
    }
    let moved = write_chunks(cell, (st, job), (appending, start), (vec, buf));
    if held {
        release(Which::File(st.vmo));
    }
    // (the stream's offset moves to the end of what was written, whatever stopped the call)
    if use_seek {
        if let Ok((n, end)) = moved {
            if n > 0 {
                set_seek(st, end);
            }
        }
    }
    moved.map(|(n, _)| n)
}

/// The chunks of a write: each one section of the VMO's family (the bytes, the marks and the length together), a switch point between two, the later chunks' sources copied with
/// the holds held and no wait. The bytes moved and the place the last one ended; an error only if no byte moved (the partial-success rule). A frame of its own (KT13).
#[inline(never)]
fn write_chunks(
    cell: &klock::aslock::AsCell,
    (st, job): (ipc::StreamObj, JobId),
    (appending, start): (bool, u64),
    (vec, buf): (&mut Vector, &mut Vec<u8>),
) -> Result<(u64, u64), Stop> {
    let mut moved = 0u64;
    let mut end = start;
    let mut at = start;
    // (what the whole write has after the chunk in `buf`: a grant is asked up to the end of it)
    let mut rest = vec.total.saturating_sub(buf.len() as u64);
    loop {
        let want = buf.len();
        let off = if appending { None } else { Some(at) };
        match write_chunk(st, job, off, (buf, rest)) {
            Ok((n, wrote_at)) => {
                moved = moved.saturating_add(n as u64);
                end = wrote_at.saturating_add(n as u64);
                at = end;
                // (the VMO cannot grow: the bytes that fit, and no more)
                if n < want {
                    break;
                }
            }
            Err(e) => {
                if moved == 0 {
                    return Err(e);
                }
                break;
            }
        }
        if vec.piece(1).is_none() {
            break;
        }
        // (the switch point between two chunks: an interrupt or a kill ends the call here, with what it did)
        irq::window();
        if super::lifecycle::killed_now().is_some() || super::lifecycle::take_interrupt() {
            break;
        }
        let Some(short) = refill(cell, vec, buf, &mut rest) else {
            break;
        };
        if short {
            // (a source page that is not there: this chunk is the last and the call ends with what it has, so a grant is asked for this chunk alone: nothing after it will be written)
            if let Some((n, w)) = write_last(st, job, (appending, at), (buf, 0)) {
                moved = moved.saturating_add(n as u64);
                end = w.saturating_add(n as u64);
            }
            break;
        }
    }
    Ok((moved, end))
}

/// The next chunk of a write copied into `buf` with the holds held (`write_chunks`): `None` when there is nothing more to write, `Some(true)` when a source page is not there (the chunk is the
/// last), and `rest` lowered by the chunk. A frame of its own (KT13).
#[inline(never)]
fn refill(
    cell: &klock::aslock::AsCell,
    vec: &mut Vector,
    buf: &mut Vec<u8>,
    rest: &mut u64,
) -> Option<bool> {
    buf.clear();
    let target = (vec.total).min(abi::stream::CHUNK as u64) as usize;
    let more = gather_later(cell, vec, target, buf);
    if buf.is_empty() {
        return None;
    }
    *rest = rest.saturating_sub(buf.len() as u64);
    Some(more.is_some())
}

/// The last chunk of a call whose source ran out of pages (`write_chunks`): written as any chunk is (it may wait for a grant), and what it wrote, if anything. A frame of its own (KT13).
#[inline(never)]
fn write_last(
    st: ipc::StreamObj,
    job: JobId,
    (appending, at): (bool, u64),
    (buf, more): (&[u8], u64),
) -> Option<(usize, u64)> {
    // (the chunk after the first: bytes have moved, so a refusal ends the call short)
    write_chunk(
        st,
        job,
        if appending { None } else { Some(at) },
        (buf, more),
    )
    .ok()
}

/// What one pass of a chunk's sections ended with.
enum Wrote {
    /// The bytes written and where.
    Done(usize, u64),
    /// The chunk ends past the file's limit and the file's pager has not allowed it: wait for a grant (STR2).
    Grant,
    /// The pages the write pays for were refused by a job's limit (STR25): QUOTA at once, and `a2` of the answer (1 if pages not written back yet are paid for at or below the job that refused).
    Refused(u64),
}

/// One chunk of a write, in the sections of the VMO's family, with the code-creation policy's claim (T384) in the first: the bytes written and where. `more` is what the whole write has left
/// after this chunk, which a grant is asked up to (one request for `[limit, end of the whole write)`). A chunk that ends past the limit of a file whose growth a pager allows **asks the pager and
/// waits**, holding the append hold and no lock, until it grants, fails the range, dies, or the thread is interrupted or killed; a failed range lets the chunk write what the limit holds and
/// end short (the status, if none fits). A frame of its own (KT13).
#[inline(never)]
fn write_chunk(
    st: ipc::StreamObj,
    job: JobId,
    off: Option<u64>,
    (data, more): (&[u8], u64),
) -> Result<(usize, u64), Stop> {
    let mut at = FileAt::NEW;
    // (STR4: through a view of a trapped file each page the write dirties needs the server's grant; through the server's own object none does)
    at.set_view(st.view);
    // (STR5: the writer pays for the pages of a pager's file it makes dirty or makes)
    at.set_actor(job);
    chunk_rounds(st, job, (off, data, more), &mut at)
}

/// `write_chunk`'s loop over the rounds of a chunk, `at` being the call's place in it. A frame of its own (KT13).
#[inline(never)]
fn chunk_rounds(
    st: ipc::StreamObj,
    job: JobId,
    (off, data, more): (Option<u64>, &[u8], u64),
    at: &mut FileAt,
) -> Result<(usize, u64), Stop> {
    let mut refused: Option<Status> = None;
    loop {
        match chunk_round(st, job, (off, data, more), at)? {
            Wrote::Done(n, wrote_at) => return Ok((n, wrote_at)),
            Wrote::Grant => granted(st, at, &mut refused)?,
            Wrote::Refused(a2) => return Err(Stop::Quota(a2)),
        }
        if super::lifecycle::killed_now().is_some() {
            return Err(Status::Interrupted.into());
        }
    }
}

/// Drop the refusal an earlier section left noted on this hart (STR6). A frame of its own, so that the chunk's step has none of its temporaries (KT13: the write's frames are on the deepest path of a thread's stack).
#[inline(never)]
fn refusal_dropped(f: &mut kcore::vmofam::Sec<'_, kmem::DirectMap>) {
    let _ = f.jobs.counters().take_refusal();
}

/// A section's charge was refused (`Quota`): the answer's `a2`, whether the job that refused (the ledger noted it on this hart) or one below it pays for a page of a file that is not written back yet
/// (`Jobs::dirty_paid`, one load). A refusal that no job's limit made (kernel bytes, the machine's commit) has no level and says 0. A frame of its own (KT13).
#[inline(never)]
fn quota_refused(f: &mut kcore::vmofam::Sec<'_, kmem::DirectMap>) -> Wrote {
    let a2 = match f.jobs.counters().take_refusal() {
        Some(level) => u64::from(f.jobs.counters().dirty_paid(level) > 0),
        None => 0,
    };
    Wrote::Refused(a2)
}

/// The sections of one chunk until it is written or needs a grant (`write_chunk`'s loop body). A frame of its own (KT13).
#[inline(never)]
fn chunk_round(
    st: ipc::StreamObj,
    job: JobId,
    (off, data, more): (Option<u64>, &[u8], u64),
    at: &mut FileAt,
) -> Result<Wrote, Status> {
    let now = thread::now_ns();
    // (the call's holds are held: a wait in the chunk is no stop point)
    run_steps(true, |m| {
        ksys::write_claim(m.mem, st.vmo, job)?;
        let mut f = m.mem.fam(st.vmo);
        // (STR6: the job that refuses this section's charge is noted on the hart; one an earlier section left is dropped first)
        refusal_dropped(&mut f);
        match f.vmos.file_write_step(
            f.mm,
            f.jobs,
            st.vmo.id,
            Put {
                off,
                data,
                now,
                more,
            },
            at,
        ) {
            Ok(Some((n, wrote_at))) => Ok(Some(Wrote::Done(n, wrote_at))),
            Ok(None) => Ok(None),
            Err(kcore::aspace::VmoError::NeedGrant) => Ok(Some(Wrote::Grant)),
            // (STR25: refused at a limit: QUOTA at once, and whether pages not written back yet hold the room)
            Err(kcore::aspace::VmoError::Quota) => Ok(Some(quota_refused(&mut f))),
            Err(e) => Err(ksys::stream::file_status(e)),
        }
    })
}

/// After a section answered `NeedGrant`: wait for the pager, and say what the write does next: `Ok` to try the section again (a grant, or the pager refused the range and the section now takes what
/// fits: `at` and `refused` say so), `Err` when the call ends with that status (interrupted or killed; or the refusal came again with not one byte fitting). A frame of its own (KT13).
#[inline(never)]
fn granted(
    st: ipc::StreamObj,
    at: &mut FileAt,
    refused: &mut Option<Status>,
) -> Result<(), Status> {
    // (the pager refused the range and not one byte fits under the limit: the call's status)
    if let Some(s) = *refused {
        return Err(s);
    }
    match grant_wait(st.vmo, at.grant_need()) {
        Waited::Again => {}
        Waited::Killed | Waited::Short => return Err(Status::Interrupted),
        Waited::Status(Status::Interrupted) => return Err(Status::Interrupted),
        Waited::Status(s) => {
            *refused = Some(s);
            at.deny_grant();
        }
    }
    Ok(())
}

/// Wait for the pager of file VMO `vmo` to allow growth over bytes `[from, to)` (STR2): the thread holds the call's append hold and no lock, and is not stopped by a suspension. Ended by a
/// grant that covers the page at `from`, a failure of that range, the pager's death, a kill or an interrupt; no deadline.
#[inline(never)]
fn grant_wait(vmo: kcore::aspace::VmoRef, (from, to): (u64, u64)) -> Waited {
    match super::pagers::pager_wait_grant(vmo, (from, to)) {
        Ok(()) if super::lifecycle::killed_now().is_some() => Waited::Killed,
        Ok(()) => Waited::Again,
        Err(status) => Waited::Status(status),
    }
}

/// [`gather`] for a later chunk, with the holds held: a need that is only a point to pass is waited for and the copy goes on; a page that is not there ends it (`Some`).
#[inline(never)]
fn gather_later(
    cell: &klock::aslock::AsCell,
    vec: &mut Vector,
    target: usize,
    out: &mut Vec<u8>,
) -> Option<UserErr> {
    loop {
        match gather(cell, vec, target, out) {
            Some(UserErr::Need(n)) if soft_need(n, true) == Soft::Pass => {}
            other => return other,
        }
    }
}

/// [`gather`], the need a page a pager owes leaves waited for (nothing has happened yet).
#[inline(never)]
fn gather_waiting(
    cell: &klock::aslock::AsCell,
    vec: &mut Vector,
    target: usize,
    out: &mut Vec<u8>,
) -> Result<(), Status> {
    loop {
        match gather(cell, vec, target, out) {
            None => return Ok(()),
            // (a bad buffer after good ones: the good bytes are the write, and the call ends with them: partial success)
            Some(UserErr::Status(_)) if !out.is_empty() => return Ok(()),
            Some(UserErr::Status(s)) => return Err(s),
            Some(UserErr::Need(n)) => {
                crate::vmofam::put_need(n);
                match wait_need(false) {
                    Waited::Again => {}
                    Waited::Killed | Waited::Short => return Err(Status::Interrupted),
                    Waited::Status(s) => return Err(s),
                }
            }
        }
    }
}

/// How a read's chunks ended.
enum ReadEnd {
    /// The bytes moved and the place the last one ended.
    Done(u64, u64),
    /// Nothing has moved, and the caller's buffer needs a page the call would not wait for with its hold held: the hold is let go, the need waited for, and the read begun again.
    Blocked(kcore::aspace::PagerNeed),
    Failed(Status),
}

/// A read: the seek hold if the call uses the stream's offset, then chunks of at most 64 KiB, each one section, copied out to the vector. A call that has moved nothing and finds its
/// buffer needs a page is not kept in the hold for it: it lets go, waits, and begins again (an event waited for, not time). A frame of its own (KT13).
#[inline(never)]
fn read_call(
    cell: &klock::aslock::AsCell,
    st: ipc::StreamObj,
    mut vec: Vector,
    offset: u64,
) -> Result<u64, Status> {
    let use_seek = offset == abi::stream::AT_SEEK;
    if !use_seek && offset > abi::user::TOP {
        return Err(Status::InvalidArgs);
    }
    view(st)?;
    loop {
        if use_seek {
            let got = acquire(Which::Stream(st.vmo, st.key));
            if got != Got::Held {
                return Err(held_status(got));
            }
        }
        let start = if use_seek {
            view(st).map(|v| v.1)
        } else {
            Ok(offset)
        };
        let r = match start {
            Ok(start) => read_chunks(cell, st, &mut vec, (start, use_seek)),
            Err(e) => ReadEnd::Failed(e),
        };
        if use_seek {
            if let ReadEnd::Done(n, end) = r {
                if n > 0 {
                    set_seek(st, end);
                }
            }
            release(Which::Stream(st.vmo, st.key));
        }
        match r {
            ReadEnd::Done(n, _) => return Ok(n),
            ReadEnd::Failed(e) => return Err(e),
            ReadEnd::Blocked(need) => {
                crate::vmofam::put_need(need);
                match wait_need(false) {
                    Waited::Again => {}
                    Waited::Killed | Waited::Short => return Err(Status::Interrupted),
                    Waited::Status(s) => return Err(s),
                }
            }
        }
    }
}

/// The chunks of a read. An error only if nothing moved. A frame of its own (KT13).
#[inline(never)]
fn read_chunks(
    cell: &klock::aslock::AsCell,
    st: ipc::StreamObj,
    vec: &mut Vector,
    (start, holding): (u64, bool),
) -> ReadEnd {
    let mut moved = 0u64;
    let mut at = start;
    let mut buf: Vec<u8> = Vec::new();
    while vec.piece(1).is_some() {
        let left = vec.total.saturating_sub(moved);
        let want = left.min(abi::stream::CHUNK as u64) as usize;
        buf.clear();
        if crate::heap::transient(|| buf.try_reserve_exact(want)).is_err() {
            return if moved == 0 {
                ReadEnd::Failed(Status::NoMemory)
            } else {
                ReadEnd::Done(moved, at)
            };
        }
        buf.resize(want, 0);
        let got = match read_chunk(st, at, &mut buf, holding) {
            Ok(n) => n,
            Err(e) => {
                return if moved == 0 {
                    ReadEnd::Failed(e)
                } else {
                    ReadEnd::Done(moved, at)
                }
            }
        };
        let data = buf.get(..got).unwrap_or(&[]);
        let delivered = match deliver(cell, vec, data, (moved == 0, holding)) {
            Ok(n) => n,
            Err(Delivery::Need(n)) => return ReadEnd::Blocked(n),
            Err(Delivery::Status(s)) => return ReadEnd::Failed(s),
        };
        moved = moved.saturating_add(delivered as u64);
        at = at.saturating_add(delivered as u64);
        // (end of the file, or a destination that stopped the copy)
        if delivered < want {
            break;
        }
        irq::window();
        if super::lifecycle::killed_now().is_some() || super::lifecycle::take_interrupt() {
            break;
        }
    }
    ReadEnd::Done(moved, at)
}

/// Why a copy out gave nothing.
enum Delivery {
    Status(Status),
    /// A need the call will not wait for with its hold held (nothing has moved).
    Need(kcore::aspace::PagerNeed),
}

/// The chunk's bytes copied to the vector. While no byte has reached the caller, a page the caller's buffer needs from a pager is waited for (a holder gives the need back instead, to wait
/// without its hold); after, a need that is a point to pass (a walk's end, a look's budget) is waited for and the copy goes on, and a page that is not there ends the copy short. The bytes
/// that reached the caller.
#[inline(never)]
fn deliver(
    cell: &klock::aslock::AsCell,
    vec: &mut Vector,
    data: &[u8],
    (nothing_yet, holding): (bool, bool),
) -> Result<usize, Delivery> {
    let mut done = 0usize;
    loop {
        let (n, stopped) = scatter(cell, vec, data.get(done..).unwrap_or(&[]));
        done = done.saturating_add(n);
        match stopped {
            None => return Ok(done),
            Some(UserErr::Need(need)) => {
                match soft_need(need, holding) {
                    Soft::Pass => continue,
                    Soft::Killed if nothing_yet && done == 0 => {
                        return Err(Delivery::Status(Status::Interrupted))
                    }
                    Soft::Killed => return Ok(done),
                    Soft::Not => {}
                }
                if nothing_yet && done == 0 {
                    if holding {
                        return Err(Delivery::Need(need));
                    }
                    crate::vmofam::put_need(need);
                    match wait_need(false) {
                        Waited::Again => continue,
                        Waited::Killed | Waited::Short => {
                            return Err(Delivery::Status(Status::Interrupted))
                        }
                        Waited::Status(s) => return Err(Delivery::Status(s)),
                    }
                }
                return Ok(done);
            }
            Some(UserErr::Status(s)) if nothing_yet && done == 0 => {
                return Err(Delivery::Status(s))
            }
            Some(UserErr::Status(_)) => return Ok(done),
        }
    }
}

/// A need that only asks for a point to pass (a settle, a stale mark, a bounded look's budget, a walk's fence): waited for as a holder waits (no stop point) and the copy goes on.
/// `false`: the need is a page or an operation the call would not wait for here (or the thread was killed), and the copy ends. A look left behind by a kill is abandoned.
#[inline(never)]
fn soft_need(need: kcore::aspace::PagerNeed, holding: bool) -> Soft {
    match need.kind() {
        kcore::aspace::NeedKind::Settle { .. } | kcore::aspace::NeedKind::Stale => {
            irq::window();
            Soft::Pass
        }
        kcore::aspace::NeedKind::Look => {
            irq::window();
            if super::lifecycle::killed_now().is_some() {
                super::calls::look_abandon(need.vmo, need.page);
                return Soft::Killed;
            }
            Soft::Pass
        }
        kcore::aspace::NeedKind::Fence => {
            let ended = if holding {
                super::fence::wait_holding(need)
            } else {
                super::fence::wait(need)
            };
            if ended {
                Soft::Pass
            } else {
                Soft::Killed
            }
        }
        _ => Soft::Not,
    }
}

/// What [`soft_need`] did with a need.
#[derive(PartialEq, Eq)]
enum Soft {
    /// The point was passed: the copy goes on.
    Pass,
    /// The need is a page or an operation the call does not wait for here.
    Not,
    /// The thread was killed (a look it left is abandoned already): the call is over.
    Killed,
}

/// One chunk of a read, in the sections of the VMO's family: the bytes read. A frame of its own (KT13).
#[inline(never)]
fn read_chunk(
    st: ipc::StreamObj,
    off: u64,
    out: &mut [u8],
    holding: bool,
) -> Result<usize, Status> {
    let mut at = FileAt::NEW;
    run_steps(holding, |m| {
        let f = m.mem.fam(st.vmo);
        f.vmos
            .file_read_step(f.mm, st.vmo.id, off, out, &mut at)
            .map_err(ksys::stream::file_status)
    })
}

/// `vmo_set_content_size(vmo, bytes)`: RESIZE on the handle, then the sections of the VMO's family, a switch point between two (a growth zeroes what the old end left), a page of the
/// old end's that is out on swap waited for between. A frame of its own (KT13).
#[inline(never)]
pub(super) fn set_size_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let id = {
        let (objs, caller) = cx.split();
        let was = irq::save_and_disable();
        let r = {
            let _pin = klock::kdomain::pin();
            ksys::stream::content_vmo(&objs, caller.handles, Handle(a[0]))
        };
        irq::restore(was);
        match r {
            Ok(x) => x,
            Err(e) => return bad(e),
        }
    };
    if let Err(e) = retain_vmo(id) {
        return bad(e);
    }
    let r = set_size_steps(id, a[1]);
    if r.is_ok() {
        grant_wake(id);
    }
    crate::vmofam::release_vmo(id);
    match r {
        // (STR15: a size claims nothing: the maker is claimed by `pager_create_vmo` with FILE and `vmo_create_maker`)
        Ok(()) => Ok((None, None)),
        Err(e) => bad(e),
    }
}

/// The server's own growth raised the limit: the writers waiting for a grant the new limit covers go on (STR2). A frame of its own (KT13).
#[inline(never)]
fn grant_wake(id: kcore::aspace::VmoRef) {
    let mut mem = crate::vmofam::Session::local();
    let e = ksys::pager::grant_ending_of(&mut mem, id);
    if let (Some(e), Some(mut env)) = (e, super::pagers::KernelEnv::new()) {
        ksys::pager::end_waits(&mut env, &e);
    }
}

/// The steps of [`set_size_call`]. A frame of its own (KT13).
#[inline(never)]
fn set_size_steps(id: kcore::aspace::VmoRef, bytes: u64) -> Result<(), Status> {
    // (STR14: the first content size makes the file's record, and the record's append hold needs its node in the donation graph: the section that finds the record to be made says so,
    // the node is made outside it and the section runs again. A call on a VMO that has its record takes no section for it. A node the steps did not use is retired after them)
    let cut = set_size_run(id, bytes)?;
    // (STR3: the first section of a cut of a file a pager serves lowered the length at once and took the VMO's hold (`Holder::range`); the pages past the new end go now, in batches under
    // that hold, dirty ones too, with a switch point between two, as a shrink's do. The hold is let go whatever the batches came to, and the waits for pages that are gone end)
    cut_pages(id, cut)
}

/// The sections of a content size, with the hold node for a record they may make: the range of pages a cut has still to drop. A frame of its own (KT13: the call's state is large).
#[inline(never)]
fn set_size_run(id: kcore::aspace::VmoRef, bytes: u64) -> Result<Option<(u64, u64)>, Status> {
    let mut at = FileAt::NEW;
    at.wants_node();
    let now = thread::now_ns();
    let r = run_steps(false, |m| {
        let r = {
            let f = m.mem.fam(id);
            f.vmos
                .set_content_size_step(f.mm, f.jobs, id.id, bytes, now, &mut at)
                .map(|done| done.then_some(()))
                .map_err(ksys::stream::file_status)
        };
        // (a node asked for is made outside the family's section; the step asked before it changed anything, so a refusal changes nothing)
        if at.wants_a_node() {
            m.mem.end();
            at.provide_node(&mut thread::HoldNodeTable)
                .map_err(ksys::stream::file_status)?;
        }
        r
    });
    let unused = at.unused_node();
    if unused != 0 {
        kcore::hold::HoldNodes::retire(&mut thread::HoldNodeTable, unused);
    }
    r?;
    Ok(at.cut_range())
}

/// The batches of a cut (STR3), when the first section began one: the pages `[first, end)` of the file go, the hold is let go whatever came of them. A frame of its own (KT13).
#[inline(never)]
fn cut_pages(id: kcore::aspace::VmoRef, range: Option<(u64, u64)>) -> Result<(), Status> {
    if let Some((first, end)) = range {
        let call = ksys::RangeCall { id, first, end };
        let r = super::calls::range_batches(nr::VMO_SET_SIZE, call);
        let _ = super::calls::range_finish_call(call, r.is_ok());
        r?;
    }
    Ok(())
}
