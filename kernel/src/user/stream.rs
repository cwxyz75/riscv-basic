//! Streams (STR1, OD394; KERNEL-V1-SPEC amendment of 2026-12-20): the transfers `stream_readv` and `stream_writev`, the calls that make and move a stream, `vmo_set_content_size`, and
//! the two holds a transfer may take (a file VMO's **append hold** and a stream's **seek hold**: `kcore::hold`), with **no `OBJ0`** (OMM3).
//!
//! **A transfer** loops over chunks of at most `abi::stream::CHUNK` (64 KiB). For a write: the first chunk is copied from the caller with no hold taken (a page a pager owes is waited for, nothing having happened); the seek hold
//! is taken if the call uses the stream's offset, the append hold if it appends or ends past the content size when it starts; **the whole write is looked at for the pager's leave before its first byte** (`look_whole`: one
//! comparison for a file with a limit, a walk of the grant bits for a trapped one); then each chunk is one section of the VMO's family (`Vmos::file_write_step`: the bytes, the marks and the length together), with an
//! interrupt window between chunks. A later chunk's source is copied with the holds held and **no wait**: a page that is not there ends the call with the short count, so a caller cannot keep a hold by never supplying
//! memory. A read copies a chunk out of the section's bytes into a kernel buffer and then to the caller's buffers.
//!
//! **Nothing is held across a wait for a server** (STR26, OD451, CONCURRENCY rule 4). A transfer that has moved nothing and needs leave (a grant) or a page from a server lets go of its holds, waits, and begins again (a new place in the
//! holds' queues, a new start for an append, the look again; `write_call`, `read_call`); one that has moved something ends short. So an append waiting for its grant holds up nobody, and one that is granted whole is still one piece.
//!
//! **Partial success** (KERNEL-V1-SPEC amendment, item 3): once a byte has moved, whatever stops the call (a failure, an interrupt, a kill) ends it with OK and the count; with none moved it answers the status. The call is never made
//! again from its start by the kernel after a byte moved: the sections' own effects are all or nothing. A refusal that is a walk's fence or a point to pass is waited for **inside** the loop (`wait_need`): those are the kernel's own work.
//!
//! **The waits** are the holds' (a node on the waiter's stack, linked in the hold's list under the family's lock, woken by the holder's release, first waiter only; the holder runs at the best priority waiting: `kcore::hold`), the
//! kernel's own points (a walk's fence, a bounded look) and, with **no hold taken**, the server's answers (a grant, a page). Each is ended by a named event (a release, a supply, a grant, a walk's end, a kill or an interrupt); none
//! has a deadline or a retry. **A call holds a reference on the VMO** for its length (`retain_vmo`), so the file's record outlives every node linked in it.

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
    // (STR7: a stream made from a File gives its share of the file's counts back in the section that gives its reference back)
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
    /// A holder will not wait for this (the caller's own space operation, which a suspension of the caller may stretch): the call ends. `run_steps` answers INTERRUPTED (nobody reads it: the operation is the calling
    /// thread's own), and a call that has moved bytes ends with the count.
    Short,
    /// The wait ended with this status (the pager's failure, an interrupt).
    Status(Status),
    /// A page a pager owes (or a swap area, or a grant) is what the section needs, and the call holds a hold: **nothing was waited for** (STR26, OD451). The need is back in the thread's record. A call that has moved nothing lets go of its
    /// holds, waits for the need and begins again; one that has moved something ends short.
    Blocked,
}

/// Wait for the need the refused section posted (the pager need of this thread's record), with no lock held: the page of the VMO's own pager or of a swap area, a walk's fence, a
/// bounded look's preemption point. The kinds are `trap::need_restart`'s, and each is ended by the event it names (a supply, a walk's end, a kill, an interrupt).
#[inline(never)]
fn wait_need(holding: bool) -> Waited {
    wait_need_as(holding, holding)
}

/// [`wait_need`], where `back` says that a need for a server's page is handed back (`Waited::Blocked`) and not waited for in place: a call that holds a hold, and a chunk of a write (its wait is made by `write_call`, a few frames up the stack, where it is short of the
/// kernel stack's budget: STR26).
#[inline(never)]
fn wait_need_as(holding: bool, back: bool) -> Waited {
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
        kcore::aspace::NeedKind::Page => {
            // (STR26: nothing is held across a wait for a server: the need goes back, and the caller lets go first)
            if back {
                crate::vmofam::put_need(need);
                return Waited::Blocked;
            }
            page_wait(need)
        }
    }
}

/// The wait for a page a section needs (a page of the VMO's own swap or of a pager above it), holding nothing. A stop point: a suspended thread keeps no hold, since it has none.
#[inline(never)]
fn page_wait(need: kcore::aspace::PagerNeed) -> Waited {
    match super::waits::pager_wait(need, true) {
        Ok(()) if super::lifecycle::killed_now().is_some() => Waited::Killed,
        Ok(()) => Waited::Again,
        Err(status) => Waited::Status(status),
    }
}

/// Run one section of a file call until it answers: `step` is called in a memory section of the call's session (a pager need goes to the thread's record); `Ok(None)` is a slice that
/// ended (a preemption point, then again), a refusal that is a need is waited for, and any other status ends it. A killed thread's call ends with `Interrupted`, which nobody reads.
/// **A call that is `holding` a hold does not wait for a page a server owes** (STR26): the need stays in the thread's record and the answer is the refusal itself, `ksys::refuse()`, which no section of these calls answers
/// otherwise: the caller lets go of its holds, waits (`wait_need(false)`) and begins again, or, with bytes moved, ends short.
#[inline(never)]
fn run_steps<T>(
    holding: bool,
    step: impl FnMut(&mut ksys::MemCtx<'_, kmem::DirectMap>) -> Result<Option<T>, Status>,
) -> Result<T, Status> {
    run_steps_as((holding, holding), step)
}

/// [`run_steps`] with `back` apart from `holding` (see [`wait_need_as`]).
#[inline(never)]
fn run_steps_as<T>(
    (holding, back): (bool, bool),
    mut step: impl FnMut(&mut ksys::MemCtx<'_, kmem::DirectMap>) -> Result<Option<T>, Status>,
) -> Result<T, Status> {
    loop {
        match super::calls::mem_section(false, &mut step) {
            Ok(Some(done)) => return Ok(done),
            Ok(None) => irq::window(),
            Err(e) if e == ksys::refuse() => match wait_need_as(holding, back) {
                Waited::Again => {}
                Waited::Killed | Waited::Short => return Err(Status::Interrupted),
                Waited::Status(s) => return Err(s),
                Waited::Blocked => return Err(ksys::refuse()),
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
                    Waited::Blocked => return Err(Status::BadState),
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
        // (`write_call` waits for these and begins again: it never answers one)
        Err(Stop::Grant(..) | Stop::Page) => bad(Status::BadState),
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

/// Why a chunk of a write did not go: a status, QUOTA at a job's limit with the answer's `a2` (STR25: 1 if pages of a file that are not written back yet are paid for by the job that refused or
/// one below it, else 0), or (STR26) a **wait the write has to make holding nothing**: `Grant(from, to)`, the pages `[from, to)` the pager has not allowed, or `Page`, a page of the file a server owes (its need
/// is in the thread's record). The last two are answered only when **no byte has moved**: the call lets go of its holds, waits and begins again; with bytes moved they end the call short. One word like
/// `Status`, carried by the `Err` of the chunks' results (so that no frame of the chain has a parameter for it: KT13). The kernel waits for nothing it holds a hold across (OD451).
enum Stop {
    Status(Status),
    Quota(u64),
    Grant(u32, u32),
    Page,
}

impl From<Status> for Stop {
    fn from(s: Status) -> Stop {
        Stop::Status(s)
    }
}

/// A write, after its vector is read and its stream and VMO are held by the call: the first chunk is copied with nothing held (a page a pager owes is waited for), then, **round by round**, the holds are taken
/// in their order (the stream's seek hold, then the VMO's append hold), the whole write is looked at for leave, and the chunks go one section each. **A round that has to wait for a server before its first byte (a
/// grant, a page) lets go of both holds, waits holding nothing, and the call begins again** (STR26, OD451): a new place in each hold's queue, a new start for an append, and the look again; what the pager refused
/// stays refused (`denied`). A frame of its own (KT13).
#[inline(never)]
fn write_loop(
    cell: &klock::aslock::AsCell,
    (st, job): (ipc::StreamObj, JobId),
    mut vec: Vector,
    offset: u64,
    woken: &mut Option<(u64, u64)>,
) -> Result<u64, Stop> {
    let use_seek = offset == abi::stream::AT_SEEK;
    let mut buf: Vec<u8> = Vec::new();
    let flags = write_prepare(cell, st, (&mut vec, &mut buf), offset)?;
    if vec.total == 0 {
        return Ok(0);
    }
    let mut denied: Option<Status> = None;
    loop {
        let r = write_round(
            cell,
            (st, job),
            (flags, offset, use_seek),
            (&mut vec, &mut buf, denied),
        );
        match r {
            // (the pager refused the range and not one byte fits: its status is the call's, where it would otherwise be asked again)
            Err(Stop::Grant(..)) if denied.is_some() => {
                return Err(denied.map_or(Stop::Page, Stop::Status));
            }
            // (nothing is held now; a grant that is asked for again is not the one that woke the call: it was taken back, and the pager knows)
            Err(stop @ (Stop::Grant(..) | Stop::Page)) => {
                write_blocked(st, stop, (&mut denied, woken))?;
            }
            // (a byte was stored: the grant is used. None: the call ends having stored nothing, whatever the status)
            Ok(n) if n > 0 => {
                *woken = None;
                return r;
            }
            done => return done,
        }
        if super::lifecycle::killed_now().is_some() {
            return Err(Status::Interrupted.into());
        }
    }
}

/// The wait of a write that has moved nothing, holding nothing (STR26): for the pager's answer to its request for leave (`Stop::Grant`; a refusal is kept in `denied`: the next round writes what the limit holds and
/// ends short, or answers the pager's status if not one byte fits), or for a page a server owes (`Stop::Page`). `Ok`: begin again. A frame of its own (KT13).
#[inline(never)]
fn write_blocked(
    st: ipc::StreamObj,
    stop: Stop,
    (denied, woken): (&mut Option<Status>, &mut Option<(u64, u64)>),
) -> Result<(), Stop> {
    match stop {
        Stop::Grant(from, to) => {
            let range = (
                u64::from(from).saturating_mul(4096),
                u64::from(to).saturating_mul(4096),
            );
            match grant_wait(st.vmo, range) {
                Waited::Again => {
                    *woken = Some(range);
                    Ok(())
                }
                // (a kill ends the wait whether or not a grant came with it: the pager is told, and a grant that never was is nothing to it)
                Waited::Killed => {
                    super::pagers::pager_grant_unused(st.vmo, range);
                    Err(Status::Interrupted.into())
                }
                Waited::Short | Waited::Status(Status::Interrupted) => {
                    Err(Status::Interrupted.into())
                }
                Waited::Blocked => Err(Status::BadState.into()),
                // (a refusal, `BUDGET` among them, is no grant: nothing is told)
                Waited::Status(s) => {
                    *denied = Some(s);
                    Ok(())
                }
            }
        }
        Stop::Page => page_blocked(st, (denied, woken)),
        other => Err(other),
    }
}

/// The wait for a page a write's section needed (`Stop::Page`), holding nothing: the need is in the thread's record. A need for the grant of a page of a trapped file (a grant taken back between the look and the
/// write) is the pager's answer to a request a stream write makes. A frame of its own (KT13).
#[inline(never)]
fn page_blocked(
    st: ipc::StreamObj,
    (denied, woken): (&mut Option<Status>, &mut Option<(u64, u64)>),
) -> Result<(), Stop> {
    if let Some(need) = crate::vmofam::take_need() {
        if need.page >= kcore::pager::GRANT_KEY {
            let from = need
                .page
                .saturating_sub(kcore::pager::GRANT_KEY)
                .saturating_mul(4096);
            let to = from.saturating_add(u64::from(need.pages).saturating_mul(4096));
            return match grant_wait(st.vmo, (from, to)) {
                Waited::Again => {
                    *woken = Some((from, to));
                    Ok(())
                }
                Waited::Killed => {
                    super::pagers::pager_grant_unused(st.vmo, (from, to));
                    Err(Status::Interrupted.into())
                }
                Waited::Short | Waited::Status(Status::Interrupted) => {
                    Err(Status::Interrupted.into())
                }
                Waited::Blocked => Err(Status::BadState.into()),
                // (the pager refused the range: kept, as a refusal of the first request is, item 3)
                Waited::Status(s) => {
                    *denied = Some(s);
                    Ok(())
                }
            };
        }
        crate::vmofam::put_need(need);
    }
    match wait_need(false) {
        Waited::Again => Ok(()),
        Waited::Killed | Waited::Short => Err(Status::Interrupted.into()),
        Waited::Status(s) => Err(s.into()),
        Waited::Blocked => Err(Status::BadState.into()),
    }
}

/// One round of a write: the seek hold first, the append hold second (the order every call takes them in), the sections, and both holds let go. A frame of its own (KT13).
#[inline(never)]
fn write_round(
    cell: &klock::aslock::AsCell,
    (st, job): (ipc::StreamObj, JobId),
    (flags, offset, use_seek): (u32, u64, bool),
    (vec, buf, denied): (&mut Vector, &mut Vec<u8>, Option<Status>),
) -> Result<u64, Stop> {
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
        (vec, buf, denied),
    );
    if use_seek {
        release(Which::Stream(st.vmo, st.key));
    }
    r
}

/// A stream write (`write_loop`) that a grant woke and that ends without storing tells the pager the grant is unused, once (T394). A frame of its own (KT13).
#[inline(never)]
fn write_call(
    cell: &klock::aslock::AsCell,
    (st, job): (ipc::StreamObj, JobId),
    vec: Vector,
    offset: u64,
) -> Result<u64, Stop> {
    // (the range of the grant that ended the last wait, until a byte is stored)
    let mut woken: Option<(u64, u64)> = None;
    let r = write_loop(cell, (st, job), vec, offset, &mut woken);
    grant_unused_after(st, &mut woken);
    r
}

/// The call ends with the grant that woke it unused (T394): tell the pager once and forget the range. A frame of its own (KT13).
#[inline(never)]
fn grant_unused_after(st: ipc::StreamObj, woken: &mut Option<(u64, u64)>) {
    if let Some(range) = woken.take() {
        super::pagers::pager_grant_unused(st.vmo, range);
    }
}

/// The append hold of a write, if it needs it (an append, or a write that ends past the content size when it starts), and the chunks. The hold is let go before this returns, whatever it returns. A frame of its own (KT13).
#[inline(never)]
fn write_appending(
    cell: &klock::aslock::AsCell,
    (st, job): (ipc::StreamObj, JobId),
    (flags, offset, use_seek): (u32, u64, bool),
    (vec, buf, denied): (&mut Vector, &mut Vec<u8>, Option<Status>),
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
    // (STR26, item 1: a write larger than its first chunk looks at the whole of itself for leave before its first byte, with its holds taken; a write of one chunk is looked at by its own chunk, and one the pager has
    // refused in part is not asked again)
    let looked = if denied.is_none() && vec.total > buf.len() as u64 {
        look_first(st, (appending, start), vec.total)
    } else {
        Ok(())
    };
    let moved = match looked {
        Ok(()) => write_chunks(
            cell,
            (st, job),
            (
                u8::from(appending) | (u8::from(held || use_seek) << 1),
                start,
            ),
            (vec, buf, denied),
        ),
        Err(e) => Err(e),
    };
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

/// The need a chunk left in the thread's record, which the call will not wait for (the call ends short): dropped. A frame of its own (KT13).
#[inline(never)]
fn need_dropped() {
    let _ = crate::vmofam::take_need();
}

/// The look at the whole write, as an answer of `write_chunks`: `Err(Stop::Grant)` for the range to ask for. A frame of its own (KT13).
#[inline(never)]
fn look_first(st: ipc::StreamObj, (appending, start): (bool, u64), total: u64) -> Result<(), Stop> {
    match look_whole(st, (appending, start), total)? {
        Some((from, to)) => Err(Stop::Grant(from, to)),
        None => Ok(()),
    }
}

/// The look at the whole write before its first byte (STR26, item 1; the call's holds are taken): the pages `[from, to)` the pager has not allowed (from the first without leave to the end of the write), or `None`
/// when every page has leave. `start` is where the write begins (for an append, the content size as the look finds it, the append hold being held). A write of one chunk is not looked at: its chunk's section is the
/// look. A frame of its own (KT13).
#[inline(never)]
fn look_whole(
    st: ipc::StreamObj,
    (appending, start): (bool, u64),
    total: u64,
) -> Result<Option<(u32, u32)>, Status> {
    let start = if appending { content_now(st)? } else { start };
    look_range(st, start, total)
}

/// The content size of the stream's file now (the append hold is held, so it is where an append begins). A frame of its own (KT13).
#[inline(never)]
fn content_now(st: ipc::StreamObj) -> Result<u64, Status> {
    Ok(view(st)?.2)
}

/// The steps of the look over `[start, start + total)` (`look_whole`'s body: the cursor is a `FileAt`, which is large). A frame of its own (KT13).
#[inline(never)]
fn look_range(st: ipc::StreamObj, start: u64, total: u64) -> Result<Option<(u32, u32)>, Status> {
    let mut at = FileAt::NEW;
    at.set_view(st.file);
    let look = run_steps(true, |m| {
        let f = m.mem.fam(st.vmo);
        f.vmos
            .file_look_step(st.vmo.id, (start, total), &mut at)
            .map_err(ksys::stream::file_status)
    })?;
    Ok(match look {
        kcore::aspace::Look::Leave => None,
        kcore::aspace::Look::Ask => Some(at.grant_pages()),
    })
}

/// The chunks of a write: first the look at the whole write, then each chunk one section of the VMO's family (the bytes, the marks and the length together), a switch point between two, the later chunks' sources copied with
/// the holds held and no wait. The bytes moved and the place the last one ended; an error only if no byte moved (the partial-success rule): once a byte has moved, **a chunk that would have to wait for a server (a grant that
/// was taken back, a page) ends the call short** instead (STR26, item 4). A frame of its own (KT13).
#[inline(never)]
fn write_chunks(
    cell: &klock::aslock::AsCell,
    (st, job): (ipc::StreamObj, JobId),
    (mode, start): (u8, u64),
    (vec, buf, denied): (&mut Vector, &mut Vec<u8>, Option<Status>),
) -> Result<(u64, u64), Stop> {
    // (`mode`: bit 0 an append, bit 1 the call holds a hold: STR26)
    let appending = mode & 1 != 0;
    let flags = u8::from(denied.is_some()) | (mode & 2);
    // (a write of one chunk is looked at by its own chunk; a refusal the pager gave already is the chunks' to apply)
    let mut moved = 0u64;
    let mut end = start;
    let mut at = start;
    // (what the whole write has after the chunk in `buf`: a grant is asked up to the end of it)
    let mut rest = vec.total.saturating_sub(buf.len() as u64);
    loop {
        let want = buf.len();
        let off = if appending { None } else { Some(at) };
        match write_chunk(st, job, off, (buf, rest, flags)) {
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
                if matches!(e, Stop::Page) {
                    need_dropped();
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
            if let Some((n, w)) = write_last(st, job, (appending, at), (buf, flags)) {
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

/// The last chunk of a call whose source ran out of pages (`write_chunks`): written as any chunk is, and what it wrote, if anything (bytes have moved, so a refusal, or a wait it would have to make, ends the call
/// short). A frame of its own (KT13).
#[inline(never)]
fn write_last(
    st: ipc::StreamObj,
    job: JobId,
    (appending, at): (bool, u64),
    (buf, flags): (&[u8], u8),
) -> Option<(usize, u64)> {
    match write_chunk(
        st,
        job,
        if appending { None } else { Some(at) },
        (buf, 0, flags),
    ) {
        Ok(done) => Some(done),
        Err(e) => {
            if matches!(e, Stop::Page) {
                need_dropped();
            }
            None
        }
    }
}

/// What one pass of a chunk's sections ended with.
enum Wrote {
    /// The bytes written and where, and whether the write raised the file's limit (the server's own side).
    Done(usize, u64, bool),
    /// The chunk ends past the file's limit, or in a page of a trapped file, that the pager has not allowed: the range to ask for is in `at` (STR2).
    Grant(u32, u32),
    /// A page a server owes is needed (STR26): the need is in the thread's record, and the wait is the call's, made holding nothing, a few frames up.
    Page,
    /// The pages the write pays for were refused by a job's limit (STR25): QUOTA at once, and `a2` of the answer (1 if pages not written back yet are paid for at or below the job that refused).
    Refused(u64),
}

/// One chunk of a write, in the sections of the VMO's family, with the code-creation policy's claim (T384) in the first: the bytes written and where. `more` is what the whole write has left
/// after this chunk, which a grant is asked up to (one request for `[limit, end of the whole write)`). A chunk that ends past the limit of a file whose growth a pager allows **waits for nothing** (STR26):
/// it answers `Stop::Grant` (the call, if it has moved nothing, lets go of its holds, asks and begins again; with bytes moved it ends short). `denied` says that the pager refused the range: the chunk writes
/// what the limit holds and ends short, or answers the pager's status if not one byte fits. A frame of its own (KT13).
#[inline(never)]
fn write_chunk(
    st: ipc::StreamObj,
    job: JobId,
    off: Option<u64>,
    (data, more, flags): (&[u8], u64, u8),
) -> Result<(usize, u64), Stop> {
    let mut at = FileAt::NEW;
    // (STR4, STR20: through a File the server's grants bind the write: the limit, and each page of a trapped file it dirties; a stream made from a VMO handle is the server's own side: it asks nobody and raises the limit)
    at.set_view(st.file);
    // (STR18, item 11: a stream made without COMMIT, from a File of a file that had no granter, commits no page of a RESERVE VMO; review item 1: one made without RESIZE grows no VMO that has no granter)
    at.set_rights(st.commit || st.granted, st.resize);
    // (STR5: the writer pays for the pages of a pager's file it makes dirty or makes)
    at.set_actor(job);
    // (the pager refused the range: write what the limit holds. A call that holds a hold does not wait for a server in the chunk; one that holds nothing waits in place, as before: STR26 item 2)
    at.set_call(flags & 1 != 0, flags & 2 != 0);
    chunk_rounds(st, job, (off, data, more), &mut at)
}

/// What the round of a chunk answered, as the call's: the range to ask the pager for stays `Stop::Grant` (the caller that has a refusal of the pager's turns it into its status). A frame of its own (KT13).
#[inline(never)]
fn chunk_rounds(
    st: ipc::StreamObj,
    job: JobId,
    (off, data, more): (Option<u64>, &[u8], u64),
    at: &mut FileAt,
) -> Result<(usize, u64), Stop> {
    match chunk_round(st, job, (off, data, more), at)? {
        Wrote::Done(n, wrote_at, raised) => {
            // (the server's own write raised the limit: the writers waiting for a grant it covers go on, as after its `vmo_set_content_size`. They hold nothing, so nothing kept this write out)
            if raised {
                grant_wake(st.vmo);
            }
            Ok((n, wrote_at))
        }
        Wrote::Grant(from, to) => Err(Stop::Grant(from, to)),
        Wrote::Page => Err(Stop::Page),
        Wrote::Refused(a2) => Err(Stop::Quota(a2)),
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

/// The sections of one chunk until it is written or has to wait for a server (`write_chunk`'s body), `at` being the call's place in it. A frame of its own (KT13).
#[inline(never)]
fn chunk_round(
    st: ipc::StreamObj,
    job: JobId,
    (off, data, more): (Option<u64>, &[u8], u64),
    at: &mut FileAt,
) -> Result<Wrote, Status> {
    let now = thread::now_ns();
    // (the call's holds are held: a wait in the chunk is no stop point, and a wait for a server is not made: STR26)
    let holding = at.holding();
    let stepped = run_steps_as((holding, true), |m| {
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
            Ok(Some((n, wrote_at))) => Ok(Some(Wrote::Done(n, wrote_at, at.limit_raised()))),
            Ok(None) => Ok(None),
            Err(kcore::aspace::VmoError::NeedGrant) => {
                let (from, to) = at.grant_pages();
                Ok(Some(Wrote::Grant(from, to)))
            }
            // (STR25: refused at a limit: QUOTA at once, and whether pages not written back yet hold the room)
            Err(kcore::aspace::VmoError::Quota) => Ok(Some(quota_refused(&mut f))),
            Err(e) => Err(ksys::stream::file_status(e)),
        }
    });
    match stepped {
        // (STR26: a page a server owes: the need is in the thread's record)
        Err(e) if e == ksys::refuse() => Ok(Wrote::Page),
        other => other,
    }
}

/// Wait for the pager of file VMO `vmo` to allow growth over bytes `[from, to)` (STR2), **holding nothing** (STR26): the call let go of its holds before it came here. Ended by a grant that covers the page at `from`,
/// a failure of that range, the pager's death, a kill or an interrupt; no deadline.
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
                    Waited::Blocked => return Err(Status::BadState),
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
                    Waited::Blocked => return Err(Status::BadState),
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
            // (STR26: a page a server owes, with the seek hold held: nothing was waited for. Nothing moved: the call lets go and waits; else it ends short)
            Err(e) if e == ksys::refuse() => return read_blocked(moved, at),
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

/// A read's chunk met a page a server owes while the call holds the seek hold (STR26): with nothing moved the call gives the need back to be waited for without the hold (`ReadEnd::Blocked`); with bytes moved it ends short
/// there. A frame of its own (KT13).
#[inline(never)]
fn read_blocked(moved: u64, at: u64) -> ReadEnd {
    let need = crate::vmofam::take_need();
    match need {
        Some(n) if moved == 0 => ReadEnd::Blocked(n),
        _ if moved == 0 => ReadEnd::Failed(Status::BadState),
        _ => ReadEnd::Done(moved, at),
    }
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
                        Waited::Blocked => return Err(Delivery::Status(Status::BadState)),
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
        // (STR15: a size claims nothing: the maker is claimed by `pager_create_vmo` and `vmo_create_maker`)
        Ok(()) => Ok((None, None)),
        Err(e) => bad(e),
    }
}

/// The server's own growth raised the limit: the writers waiting for a grant the new limit covers go on (STR2). It takes the family's section and the pager's lock once per chunk that raised the limit, with or without a waiter (a count would be one more shared word; a chunk that raises the limit is one in a page's worth of the server's writes). A frame of its own (KT13).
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
    let cut = set_size_run(id, bytes)?;
    // (STR3: the first section of a cut of a file a pager serves lowered the length at once and took the VMO's hold (`Holder::range`); the pages past the new end go now, in batches under
    // that hold, dirty ones too, with a switch point between two, as a shrink's do. The hold is let go whatever the batches came to, and the waits for pages that are gone end)
    cut_pages(id, cut)
}

/// The sections of a content size (STR18: it makes no file record, so no hold node): the range of pages a cut has still to drop. A frame of its own (KT13: the call's state is large).
#[inline(never)]
fn set_size_run(id: kcore::aspace::VmoRef, bytes: u64) -> Result<Option<(u64, u64)>, Status> {
    let mut at = FileAt::NEW;
    let now = thread::now_ns();
    run_steps(false, |m| {
        let f = m.mem.fam(id);
        // (STR24: V4 binds a cut of a file's content size against a mapping of the VMO itself by a stranger, and no other: the look is in the section that begins the cut, so that no mapping
        // is made between the look and the new length. Its refusal when the look's budget ends is the look's need, which `run_steps` waits for and begins again)
        ksys::cut_strangers(&super::Index, &mut *f.vmos, id, bytes)?;
        f.vmos
            .set_content_size_step(f.mm, f.jobs, id.id, bytes, now, &mut at)
            .map(|done| done.then_some(()))
            .map_err(ksys::stream::file_status)
    })?;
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
