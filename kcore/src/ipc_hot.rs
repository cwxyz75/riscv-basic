//! The hot calls with no `&mut Registry` (OSP4 part 3; SCHED-SMP-SPEC amendment of 2026-12-04 (b)): `channel_write`, `channel_call`'s request and
//! its wait, `channel_read` (and by transaction id), the socket calls, `object_signal`, `port_queue`, `port_wait`'s poll and the registration of a
//! wait, each over a [`View`]: the slot cells (each slot under its own lock, `OBJ`; a port's queue under `PORTQ`), the registry's shared part, and an
//! answer of the caller's ([`crate::observe::Answer`], fitted before any lock). The caller holds its handle table (`HT`) and passes the ledger
//! (`JobsAt`, reached a charge at a time, after `OBJ`; no lock since LGS3).
//!
//! **One implementation.** The `&mut Kobjs` entry points of `kcore::ipc` run the same code over the registry's own view (`Registry::view`): a write
//! (`channel_write_from` → `enqueue_staged`), `object_signal`, `socket_write_in`, `socket_shutdown`, `socket_commit`, `port_queue_in`, the reads
//! (`channel_read_in` / `channel_read_txid_in`, and the full path's held read: `channel_take`, `channel_abort`, `channel_finish_with` over
//! [`HeldRead`]) and the polls (`port_poll_with`, `port_poll_many_in`, over [`port_poll`]). The registry's view may allocate under a lock (it is the
//! full path, on the full path) and applies the credits first (`settle`, and a port's dead bindings are pruned before its poll), so it never needs the
//! full path.
//!
//! **No allocation and no user copy under an object lock (K6), and none of the bytes under the reader's table.** Bytes come in staged (a `Vec` the
//! caller allocated and filled before any lock) and are moved into the message or the socket's buffer; a read moves the message's bytes out under the
//! end's lock and holds the message ([`HeldRead`]), the caller copies them with no lock held, then takes its table's `HT` and moves the handles
//! (out of the message under the end's lock, into the table, their numbers written by the caller: at most `MAX_MSG_HANDLES` words, the only copy
//! under `HT`); a port poll unlinks what it takes under `PORTQ`, the caller copies, and the poll commits or puts everything back. What would need an
//! allocation under a lock (a queue, a call map, a socket buffer or a port's slab full to its capacity) answers [`HotError::Full`] before anything
//! changed, and the kernel runs the call on the full path, which makes the room.
//!
//! **Destruction (OSP5 item 5).** The IPC calls destroy nothing: references only move. A write moves the sender's handles into the message (detach,
//! queue, finish: the slot is freed, the reference goes with the message), a read moves them from the message into the reader's table, a refused write
//! restores them, a failed write of a read's handle numbers puts them back. The one place a reference could be left over (a failed copy whose channel
//! end was destroyed meanwhile, so the message is gone) does not release it here: it is put in the answer (`Answer::release`) for the full path to
//! release, as the removed handles whose bindings must end are (`Answer::gone`). Only [`close`] destroys, and only a simple object
//! (`object::release_hot`: its last reference, a kind it destroys, no handles queued in it, no close watch, not tracked, a timer only on the
//! monotonic clock with the queues at hand; its observers are drained and its bindings told in place, `View::destroyed`); anything else it pushes into the answer for the full path's release. The destruction is the full path's, step for step
//! (KT9: it allocates nothing; the registry's lists hold room for every live object, `Shared::list_room`), and its credit is handed back in
//! [`Closed`] for the caller to apply after every lock (no lock of the ledger, LGS3). A hot charged creation on a registry with no ledger bound answers
//! `Full(Unbound)`.
//!
//! **The full-path cases** ([`Full`]): `NotObserving` (a registration with the registry not observing), `QueueRoom` (a channel end's first message, which makes the floor of its maps, KLIM15, or its queue full to its
//! capacity), `CallRoom` (a channel end's call map with no room made for a call's entry), `SocketRoom` (a socket buffer that holds bytes and has no room
//! for the write's), `PortRoom` (a port's slab full to its capacity), `Prune` (a port with bindings of destroyed objects to prune), `Unbound`,
//! `Refused` (a creation the table, the job's policy or quota, the registry's capacity or its lists' room refuses: the full path makes the room or
//! reports the error in the order SYSCALLS.md gives) and `Collect` (a creation past the collector's trigger, `Shared::trigger_due`: the full path
//! starts the pass). Each is answered before the call changed anything; each is cured by one run of the full path.

use super::*;
use crate::observe::{ObsKind, Refused, Via};

/// The room a write's `n` handle entries and their objects need, made **before any lock** (the caller's `HT` included: OSP4 part 3, review n9): a
/// write or a call is handed it, so nothing is allocated under the table's lock.
pub struct WriteRoom {
    entries: Vec<Entry>,
    gone: Vec<ObjId>,
}

impl WriteRoom {
    /// Room for `n` handles (NO_MEMORY: the caller's full path makes the call and reports in its order).
    pub fn new(n: usize) -> Result<WriteRoom, Status> {
        let mut entries: Vec<Entry> = Vec::new();
        entries.try_reserve_exact(n).map_err(|_| Status::NoMemory)?;
        let mut gone: Vec<ObjId> = Vec::new();
        gone.try_reserve_exact(n).map_err(|_| Status::NoMemory)?;
        Ok(WriteRoom { entries, gone })
    }

    /// (A frame of its own, KT13.) The room with the bytes: what the enqueue takes (a room made for fewer handles than the write moves is made up here: a caller's mistake, not a
    /// path; the room is checked).
    #[inline(never)]
    fn staged(mut self, data: Vec<u8>, n: usize) -> Result<StagedMsg, Status> {
        if self.entries.capacity() < n {
            self.entries
                .try_reserve_exact(n)
                .map_err(|_| Status::NoMemory)?;
        }
        if self.gone.capacity() < n {
            self.gone
                .try_reserve_exact(n)
                .map_err(|_| Status::NoMemory)?;
        }
        Ok((data, self.entries, self.gone))
    }
}

/// What a staged write brings: room for its `n` handle entries and their objects, and the bytes. A frame of its own (KT13).
#[inline(never)]
fn stage_handles(data: Vec<u8>, n: usize) -> Result<StagedMsg, Status> {
    WriteRoom::new(n)?.staged(data, n)
}

/// `channel_write(ch, data, handles)`: the message (its bytes `data`, staged by the caller, are **moved** in) queued on the peer of `ch`, the handles
/// moved out of the caller's table `table` (whose `HT` the caller holds). The errors and their order are `ipc::channel_write_in`'s; `Full` before
/// anything changed. The removed handles' observers are woken through the answer, and their bindings noted there (`Answer::gone`) only when some port
/// binds their object.
pub fn channel_write(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    ch: Handle,
    data: Vec<u8>,
    handles: &[Handle],
    jobs: &mut dyn JobsAt,
) -> Result<(), HotError> {
    let route = route_of(v, &*table, ch, &data, handles)?;
    match stage_handles(data, handles.len()) {
        Ok(staged) => enqueue_staged(v, table, &route, staged, handles, jobs, None).map(|_| ()),
        Err(st) => Err(st.into()),
    }
}

/// [`channel_write`] with the room for the handles made by the caller before it took the table's lock ([`WriteRoom`]): nothing is allocated under `HT`.
#[allow(clippy::too_many_arguments)] // (a write's arguments and its room)
pub fn channel_write_with(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    ch: Handle,
    data: Vec<u8>,
    room: WriteRoom,
    handles: &[Handle],
    jobs: &mut dyn JobsAt,
) -> Result<(), HotError> {
    let route = route_of(v, &*table, ch, &data, handles)?;
    match room.staged(data, handles.len()) {
        Ok(staged) => enqueue_staged(v, table, &route, staged, handles, jobs, None).map(|_| ()),
        Err(st) => Err(st.into()),
    }
}

/// `channel_reply(ch, id, data, handles)` (CALL2): the reply to call `id` of the peer end staged in the call's record, the caller woken in the same take. The room
/// for the handles made by the caller before it took the table's lock ([`WriteRoom`]). The errors are a write's, then CALLER_GONE (the call is not live: the
/// handles are closed) ([`reply_staged`]). `revoke(tid, call_no)` ends the lend of the call's caller, after the take, with no object lock held.
#[allow(clippy::too_many_arguments)] // (a write's arguments, the call's id and the revoke)
pub fn channel_reply(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    ch: Handle,
    id: u64,
    (data, room): (Vec<u8>, WriteRoom),
    handles: &[Handle],
    jobs: &mut dyn JobsAt,
    revoke: &mut dyn FnMut(u64, u64),
) -> Result<(), HotError> {
    let route = route_of(v, &*table, ch, &data, handles)?;
    reply_staged(
        v,
        (table, handles),
        &route,
        id,
        room.staged(data, handles.len()),
        (jobs, revoke),
    )
}

/// The two ends a write of a hot call goes between (IPF1, OD326 (5)): by the **peer hint** when every check that needs no lock passes, so that the
/// write is one section of the pair and no take of the sender's end comes before it; the take then checks what the hint said (the end a channel whose
/// peer is the hinted one, `enqueue_take`) and answers `Full(Route)` when it did not hold. Anything the hint cannot settle (no hint, a check that
/// fails) goes to `channel_write_checks`, which reads the end under its lock and gives the errors in their order. A frame of its own (KT13).
#[inline(never)]
fn route_of(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    ch: Handle,
    data: &[u8],
    handles: &[Handle],
) -> Result<PairTo, Status> {
    match hinted_route(v, table, ch, data, handles) {
        Some(route) => Ok(route),
        None => channel_write_checks(v.cells(), table, ch, data, handles),
    }
}

/// `route_of`'s checks with no lock: the sizes, the handles, WRITE and the transfers (`None`: one failed, or there is no hint).
fn hinted_route(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    ch: Handle,
    data: &[u8],
    handles: &[Handle],
) -> Option<PairTo> {
    if data.len() > MAX_MSG_BYTES || handles.len() > MAX_MSG_HANDLES {
        return None;
    }
    let end = table.get(ch).ok()?;
    handles_resolve(table, handles).ok()?;
    if !end.rights.contains(Rights::WRITE) {
        return None;
    }
    handles_transferable(table, handles).ok()?;
    hinted_pair(v, table, end.obj, handles)
}

/// The route by `me`'s peer hint, if it names another object and no handle names either end (an end of this channel among the handles is
/// NOT_SUPPORTED: the checks under the lock say so). A frame of its own (KT13).
#[inline(never)]
fn hinted_pair(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    me: ObjId,
    handles: &[Handle],
) -> Option<PairTo> {
    let peer = v.shared().peer_hint(me)?;
    if peer == me {
        return None;
    }
    for &h in handles {
        let o = table.get(h).ok()?.obj;
        if o == me || o == peer {
            return None;
        }
    }
    Some(PairTo::hinted(me, peer))
}

/// The kernel's own write on a channel end it keeps (OMM1, F11: a pager's request, a swap request, a dirty notice): `data` (staged by the caller, before
/// any lock) queued on the peer of end `end`, by the end's object and with no table and no handles. The checks are `channel_write_checks`'s that apply
/// (the size, the end a channel, its peer there), then the enqueue in one take of the pair's locks (`PORTQ` if a port is bound, the message's charge to
/// the reader's job). The errors: `TooBig`, `BadHandle` (no live object), `WrongType`, `PeerClosed`, `ShouldWait` (the queue is full), `NoMemory`
/// and `Quota` and `Full` only for a queue whose room was not kept (`channel_reserve_queue` keeps a pager's: on an end that kept it the request is paid for by
/// that room, AVR1, and the refusals are a full queue and a closed peer).
pub fn kernel_write(
    v: &mut View<'_, KObj>,
    end: ObjId,
    data: Vec<u8>,
    jobs: &mut dyn JobsAt,
) -> Result<(), HotError> {
    if data.len() > MAX_MSG_BYTES {
        return Err(Status::TooBig.into());
    }
    let peer = match crate::object::with_obj_in(v.cells(), end, |o| match o {
        KObj::Channel(c) => Some(c.peer),
        _ => None,
    }) {
        Some(Some(Some(peer))) => peer,
        Some(Some(None)) => return Err(Status::PeerClosed.into()),
        Some(None) => return Err(Status::WrongType.into()),
        None => return Err(Status::BadHandle.into()),
    };
    let route = PairTo::new(end, peer);
    let mut msg = Some(Message {
        data,
        handles: Vec::new(),
        caller: None,
        serial: 0,
        out: 0,
        taken: 0,
        held: false,
        delivered: 0,
        // (AVR1: the kernel's own request: free on an end that kept room for it)
        free: true,
    });
    enqueue_message(v, jobs, &route, &mut msg)
}

/// `channel_call`'s request (L22: it carries `caller`, the thread and its call number) and the caller's wait for the reply, by its wait record `rec`
/// (`Registry::obs_rec_of`): the request is queued, the call's **record** made on the caller's own end and the `Call` registered on it **in one take** of the
/// pair's locks (CALL2), so the reply, which can only follow the request's read, finds both (PK1). An earlier registration of the record's goes first. The call's
/// reply id, whether the wait was registered (false: the reply was there already, or the peer gone), and the caller's end that holds the call's record. The
/// errors are the write's, then `Full`.
#[allow(clippy::too_many_arguments)] // (a write's arguments, and the call's two)
pub fn channel_call(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    ch: Handle,
    (data, room): (Vec<u8>, WriteRoom),
    handles: &[Handle],
    jobs: &mut dyn JobsAt,
    caller: (u64, u64),
    rec: u32,
) -> Result<(u64, bool, ObjId), HotError> {
    if !v.observing() {
        return Err(HotError::Full(Full::NotObserving));
    }
    let route = route_of(v, &*table, ch, &data, handles)?;
    let end = route.from();
    call_stage(
        v,
        table,
        (ch, &route, data, handles),
        room,
        jobs,
        caller,
        rec,
    )
    .map(|(id, registered)| (id, registered, end))
}

/// `channel_call`'s staging: the room the caller made, with the bytes, then the queueing. A frame of its own (KT13).
#[inline(never)]
fn call_stage(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    (ch, route, data, handles): (Handle, &PairTo, Vec<u8>, &[Handle]),
    room: WriteRoom,
    jobs: &mut dyn JobsAt,
    caller: (u64, u64),
    rec: u32,
) -> Result<(u64, bool), HotError> {
    match room.staged(data, handles.len()) {
        Ok(staged) => call_enqueue(v, table, (ch, route, staged, handles), jobs, caller, rec),
        Err(st) => Err(st.into()),
    }
}

/// `channel_call`'s queueing: the record's earlier registration forgotten, the call handed to the enqueue's take through the answer (`Answer::call`), the request
/// queued. The reply id and whether the `Call` was registered. A frame of its own (KT13).
#[inline(never)]
fn call_enqueue(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    (ch, route, staged, handles): (Handle, &PairTo, StagedMsg, &[Handle]),
    jobs: &mut dyn JobsAt,
    (tid, call_no): (u64, u64),
    rec: u32,
) -> Result<(u64, bool), HotError> {
    v.forget(rec);
    let via = Via {
        table: Lookup::id(&*table),
        handle: ch.0,
    };
    v.answer().call_registered = false;
    let start = CallStart {
        tid,
        call_no,
        rec: Some(rec),
        via,
    };
    let id = enqueue_staged(v, table, route, staged, handles, jobs, Some(start))?;
    Ok((id, v.answer().call_registered))
}

/// A channel read between its take ([`read_begin`]) and its end ([`HeldRead::commit`] or [`HeldRead::abort`]): the message is held (every other
/// read skips it) and its **bytes** are out, here, for the caller to copy with no lock held; its handle entries stay in the message (the sweep traces
/// them there, SW1) until [`HeldRead::move_handles`] moves them into the reader's table, in one epoch section, after the copy. One implementation for
/// the hot read and the full path's (`ipc::channel_take`, which the kernel's deferred read finishes after its copy).
#[must_use]
pub struct HeldRead {
    me: ObjId,
    peer: Option<ObjId>,
    src: Src,
    data: Vec<u8>,
    nhandles: u32,
    /// The bytes this read delivers: all of `data`, or (a read of a prefix of a longer message, D33) its first `window`. Narrow with `nhandles` so that this grows the record
    /// by nothing (KT13: the frames that carry it are at their budget).
    window: u32,
    /// The handles `move_handles` put in the reader's table, in the message's order.
    handles: Vec<Handle>,
    /// A read of a prefix (PARTIAL, D34): it holds its end's `part_busy` from its take to its commit or abort, which clear it and raise PREFIX_FREE.
    prefix: bool,
    /// Set by the read's end: a held read dropped without one would leave its message skipped by every read until its end goes, so the drop asserts it in
    /// the builds that check.
    done: bool,
}

impl Drop for HeldRead {
    fn drop(&mut self) {
        debug_assert!(self.done, "a HeldRead ends with commit or abort");
    }
}

impl core::fmt::Debug for HeldRead {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HeldRead")
            .field("me", &self.me)
            .field("src", &self.src)
            .field("bytes", &self.window)
            .field("handles", &self.nhandles)
            .finish()
    }
}

/// `channel_read`'s take (`reply`: the reply of the call with that id, staged in the end's record of it, CALL2; `None`: the oldest message) is picked under the
/// end's lock, its sizes checked against `max_bytes`, `max_handles` and `room` (the reader's table's room, as its caller knows it: the move checks it
/// again under `HT`), its bytes moved out and the message held. The errors and their order are `ipc::channel_read_in`'s (BAD_HANDLE, WRONG_TYPE,
/// ACCESS_DENIED, SHOULD_WAIT or PEER_CLOSED, `TooSmall` for BUFFER_TOO_SMALL with the sizes, QUOTA). Nothing is allocated and nothing is copied to the
/// user under the lock. A frame of its own (KT13).
///
/// `part` (D33): the call is a read of a prefix and names the message it means by its token (the queue's oldest message only: a call's reply is read whole); see
/// [`read_pick_part`]. The held read then delivers `max.0` bytes of a longer message, and [`HeldRead::keep_rest`] makes what stays queued.
#[inline(never)]
pub fn read_begin(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    ch: Handle,
    reply: Option<u64>,
    max: (usize, usize),
    room: usize,
) -> Result<HeldRead, HotError> {
    read_begin_part(v, table, ch, reply, max, (room, None))
}

/// [`read_begin`] with `part` (a frame of its own: KT13).
#[inline(never)]
pub fn read_begin_part(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    ch: Handle,
    reply: Option<u64>,
    max: (usize, usize),
    (room, part): (usize, Option<u64>),
) -> Result<HeldRead, HotError> {
    // (matches, not `?`: the frame keeps one copy of what each step hands on, KT13)
    match read_end(v, table, ch) {
        Ok(me) => match read_take(v, me, reply, max, (room, part)) {
            Ok(h) if h.is_split() => split_ready(v, h),
            r => r,
        },
        Err(e) => Err(e),
    }
}

/// A read of a prefix has its message held: the rest it leaves queued is made now ([`HeldRead::keep_rest`]); with no memory for it the read is ended with nothing taken and
/// NO_MEMORY. A frame of its own (KT13).
#[inline(never)]
fn split_ready(v: &mut View<'_, KObj>, mut h: HeldRead) -> Result<HeldRead, HotError> {
    match h.keep_rest(v) {
        Ok(()) => Ok(h),
        Err(e) => {
            h.abort(v);
            Err(e.into())
        }
    }
}

/// The channel end `ch` names, with READ. A frame of its own (KT13).
#[inline(never)]
fn read_end(v: &View<'_, KObj>, table: &dyn Lookup, ch: Handle) -> Result<ObjId, HotError> {
    Ok(resolve_in(
        v.cells(),
        table,
        ch,
        Some(abi::info::kind::CHANNEL),
        Rights::READ,
        |_, _| (),
    )?
    .0
    .id)
}

/// The take under the end's lock: the message picked, its sizes checked, the message held. A frame of its own (KT13).
#[inline(never)]
fn read_take(
    v: &mut View<'_, KObj>,
    me: ObjId,
    reply: Option<u64>,
    max: (usize, usize),
    (room, part): (usize, Option<u64>),
) -> Result<HeldRead, HotError> {
    if reply.is_none() {
        return queue_take(v, me, max, &(room, part));
    }
    // (a call's reply is staged in its record, not in the queue: holding it changes no signal word)
    let shared = v.shared();
    v.with_obj(me, |o| {
        let KObj::Channel(c) = o else {
            return Err(Status::WrongType.into());
        };
        let src = read_pick(c, reply, max, (room, &|| shared.lent_wanted(me)))?;
        hold(c, me, src)
    })
    .ok_or(Status::BadHandle)?
}

/// The take of the oldest takeable queued message, in one take of the end's and its peer's locks (the peer by the hint, checked under the lock): the message
/// is held, and when that changes the end's word (the last takeable message is held: READABLE goes down; the first message held on a closed peer's end:
/// PEER_CLOSED goes down) the end is settled in the same take, so a reader that waits on the signals is never woken to a SHOULD_WAIT (NR8). A frame of its
/// own (KT13).
#[inline(never)]
fn queue_take(
    v: &mut View<'_, KObj>,
    me: ObjId,
    max: (usize, usize),
    ask: &(usize, Option<u64>),
) -> Result<HeldRead, HotError> {
    let mut peer = v.shared().peer_hint(me).filter(|&p| p != me);
    let mut held = None;
    // (a hint that is not the peer under the lock is replaced by the peer the end names: it changes at most once, to none, when the peer is destroyed)
    loop {
        match queue_settle(v, (me, peer), (max, ask), &mut held) {
            None => return Err(Status::BadHandle.into()),
            Some(Err(HotError::Full(Full::Route))) => peer = peer_now(v, me),
            Some(Err(e)) => return Err(e),
            Some(Ok(())) => break,
        }
    }
    match held {
        Some(h) => Ok(h),
        None => Err(Status::BadState.into()),
    }
}

/// The peer end `me` names now, under its lock (none if it is gone or its peer was destroyed). A frame of its own (KT13).
#[inline(never)]
fn peer_now(v: &mut View<'_, KObj>, me: ObjId) -> Option<ObjId> {
    v.with_obj(me, |o| o.peer()).flatten()
}

/// `queue_take`'s take of the pair's locks, the end settled in it when the hold changed its word. `None`: the end is gone. A frame of its own (KT13).
#[inline(never)]
fn queue_settle(
    v: &mut View<'_, KObj>,
    (me, peer): (ObjId, Option<ObjId>),
    ask: ((usize, usize), &(usize, Option<u64>)),
    held: &mut Option<HeldRead>,
) -> Option<Result<(), HotError>> {
    v.with_pair_settled(me, peer, |cx, ms, _| {
        let changed = queue_hold(cx.shared, ms, (me, peer), ask, held);
        Settled {
            changed: matches!(changed, Ok(true)),
            out: changed.map(|_| ()),
            asserted: 0,
            arrived: None,
        }
    })
}

/// `queue_take`'s step under the pair's locks: the message picked and held into `held`; whether the end's word changed. A frame of its own (KT13).
#[inline(never)]
fn queue_hold(
    shared: &crate::object::Shared<KObj>,
    ms: &mut crate::object::Slot<KObj>,
    (me, peer): (ObjId, Option<ObjId>),
    (max, &(room, part)): ((usize, usize), &(usize, Option<u64>)),
    held: &mut Option<HeldRead>,
) -> Result<bool, HotError> {
    let Some(KObj::Channel(c)) = ms.obj.as_mut() else {
        return Err(Status::WrongType.into());
    };
    if c.peer != peer {
        return Err(HotError::Full(Full::Route));
    }
    // (D34: a read of a prefix does not look past a message another read of a prefix holds, which would let a reader of the stream's bytes return those that follow it before the rest
    // of it; BAD_STATE: the caller waits for PREFIX_FREE, which is up when none holds one. Before anything else: before SHOULD_WAIT and PEER_CLOSED too)
    refuse_if_busy(c, part.is_some())?;
    let (src, split) = read_pick_part(c, None, max, (room, &|| shared.lent_wanted(me)), part)?;
    once_hold(c, src, me, held)?;
    if let (true, Some(h)) = (split, held.as_mut()) {
        // (a read of a prefix of a longer message: it delivers `max.0` bytes, and the commit leaves the rest queued)
        h.window = u32::try_from(max.0).unwrap_or(u32::MAX);
    }
    if part.is_some() && mark_busy(c, held.as_mut()) {
        return Ok(true);
    }
    Ok(c.hold_changed_word())
}

/// D34: the end is busy with a read of a prefix (`held`) until it commits or aborts: the word's PREFIX_FREE falls. Whether the end's word changed (it did: it was up, or the end has it from now). A frame of
/// its own (KT13).
#[inline(never)]
fn mark_busy(c: &mut Channel, held: Option<&mut HeldRead>) -> bool {
    let Some(h) = held else { return false };
    h.prefix = true;
    c.queue.part_busy = true;
    c.queue.part_used = true;
    true
}

/// D34: BAD_STATE for a read of a prefix (`prefix`) while another holds a message of the end (`Queue::part_busy`). A frame of its own (KT13).
#[inline(never)]
fn refuse_if_busy(c: &Channel, prefix: bool) -> Result<(), Status> {
    if prefix && c.queue.part_busy && !cfg!(feature = "fault-prefix-busy-ignored") {
        return Err(Status::BadState);
    }
    Ok(())
}

/// The message a read takes, under the end's lock, and its sizes checked: TOO_SMALL, then QUOTA for the table's room. `reply`: the reply of that call, which is
/// in the call's record or not there yet (CALL2); else the oldest queued message. A frame of its own (KT13).
#[inline(never)]
pub(crate) fn read_pick(
    c: &Channel,
    reply: Option<u64>,
    max: (usize, usize),
    ask: (usize, &dyn Fn() -> bool),
) -> Result<Src, HotError> {
    read_pick_part(c, reply, max, ask, None).map(|(src, _)| src)
}

/// [`read_pick`] for a read that may take a prefix (D33): `part` is the token the caller names (the queue's oldest message only). Nothing to take is the errors of a read; then a
/// message with another token is BAD_STATE (nothing changed: the caller looks again); then a message with more than `max_bytes` bytes that may be read in part (`Message::splittable`,
/// and `max_bytes` at least 1, so a message partly read has delivered a byte) is picked with `true`, its handles to fit `max_handles` and the table's `room` as a whole one's do.
/// A frame of its own (KT13).
#[inline(never)]
pub(crate) fn read_pick_part(
    c: &Channel,
    reply: Option<u64>,
    (max_bytes, max_handles): (usize, usize),
    (room, lent): (usize, &dyn Fn() -> bool),
    part: Option<u64>,
) -> Result<(Src, bool), HotError> {
    let (found, m) = match reply {
        Some(id) => match c
            .calls
            .get(&id)
            .and_then(CallRec::reply)
            .filter(|m| !m.is_held())
        {
            Some(m) => (Src::Reply(id), m),
            None => {
                // (no reply yet, or another read of it is in progress: a peer that is gone will never reply; the call's own wait is told by its wake)
                return Err(if c.peer_closed
                    && !c.calls.get(&id).is_some_and(|r| r.reply().is_some())
                {
                    Status::PeerClosed
                } else {
                    Status::ShouldWait
                }
                .into());
            }
        },
        None => {
            let Some(found) = pick(c) else {
                // (nothing to deliver; if the peer is gone nothing more can ever arrive, so say so, even when other, non-matching messages remain queued. A
                // message another read holds may come back (its copy fails: `HeldRead::abort`), so while one is queued the answer is SHOULD_WAIT: a reader told
                // PEER_CLOSED might close its end and destroy a message it could still have read; OSP4 part 3, review M5. The same for one taken out of the
                // queue by a one-section read, `lent`: `Shared::lent`, IPF1. The negative control `fault-lent-peer-closed` does not look)
                // (KLIM6: the count of the messages held, kept with the queue, not a scan of it)
                let out = || !cfg!(feature = "fault-lent-peer-closed") && lent();
                return Err(if c.peer_closed && c.held_msgs == 0 && !out() {
                    Status::PeerClosed
                } else {
                    Status::ShouldWait
                }
                .into());
            };
            (
                Src::Queue(found),
                c.queue.get(&found).ok_or(Status::BadState)?,
            )
        }
    };
    if let Some(token) = part {
        // (the negative control `fault-prefix-no-token-check` reads whatever is first)
        if m.token() != token && !cfg!(feature = "fault-prefix-no-token-check") {
            return Err(Status::BadState.into());
        }
    }
    let split = part.is_some() && m.data.len() > max_bytes && max_bytes > 0 && m.splittable();
    if (m.data.len() > max_bytes && !split) || m.handles.len() > max_handles {
        return Err(HotError::TooSmall {
            bytes: m.data.len(),
            handles: m.handles.len(),
        });
    }
    if m.handles.len() > room {
        return Err(Status::Quota.into());
    }
    Ok((found, split))
}

/// The picked message `src` held under the end's lock: its bytes moved out (nothing is freed or allocated), its entries left in it, and (a queued one) counted
/// among the end's held messages. A frame of its own (KT13).
#[inline(never)]
fn hold(c: &mut Channel, me: ObjId, src: Src) -> Result<HeldRead, HotError> {
    let peer = c.peer;
    let m = c.msg_at(src).ok_or(Status::BadState)?;
    let data = core::mem::take(&mut m.data);
    m.taken = data.len();
    m.held = true;
    let held = HeldRead {
        me,
        peer,
        src,
        nhandles: u32::try_from(m.handles.len()).unwrap_or(u32::MAX),
        window: u32::try_from(data.len()).unwrap_or(u32::MAX),
        data,
        handles: Vec::new(),
        prefix: false,
        done: false,
    };
    if matches!(src, Src::Queue(_)) {
        c.held_msgs = c.held_msgs.saturating_add(1);
    }
    Ok(held)
}

impl HeldRead {
    /// The bytes this read delivers, for the caller's copy (with no lock held): the message's, or a prefix of them (a read of a prefix of a longer message, D33).
    pub fn data(&self) -> &[u8] {
        self.data.get(..self.window as usize).unwrap_or(&self.data)
    }

    /// Whether this read takes only a prefix of its message (D33).
    pub fn is_split(&self) -> bool {
        (self.window as usize) < self.data.len()
    }

    /// A read of a prefix makes what the message keeps (its bytes after the ones this read delivers) **before** the commit, outside every lock, and puts it in the message while the
    /// read holds it: the held message's `data` is empty, and now holds the rest, with `taken` the bytes this read delivers, so that its length and cost are what they were
    /// (`Message::len` is `data.len() + taken`). The commit then has only to say that `taken` is gone: it allocates and frees nothing under a lock, and cannot fail once the
    /// handles have moved. NO_MEMORY: nothing changed (the read is still held: the caller aborts it). A read of a whole message has nothing to make. An end destroyed meanwhile
    /// freed the message with the rest in it.
    #[inline(never)]
    pub fn keep_rest(&mut self, v: &View<'_, KObj>) -> Result<(), Status> {
        if !self.is_split() {
            return Ok(());
        }
        let window = self.window as usize;
        let tail = self.data.get(window..).unwrap_or(&[]);
        let mut rest: Vec<u8> = Vec::new();
        rest.try_reserve_exact(tail.len())
            .map_err(|_| Status::NoMemory)?;
        rest.extend_from_slice(tail);
        let mut rest = Some(rest);
        let src = self.src;
        v.with_obj(self.me, |o| {
            let KObj::Channel(c) = o else { return };
            if let Some(m) = c.msg_at(src).filter(|m| m.held) {
                debug_assert!(m.data.is_empty(), "a held message's bytes are out");
                // (the empty vector the hold left is what is replaced: nothing is freed under the lock)
                m.data = rest.take().unwrap_or_default();
                m.taken = window;
            }
        });
        // (`rest` is still ours when the end went: dropped here, outside the lock)
        drop(rest);
        Ok(())
    }

    /// How many handles the message carries.
    pub fn handles(&self) -> usize {
        self.nhandles as usize
    }

    /// The list of the handles' numbers made roomy for them, **before** the caller takes its table's lock, so that `move_handles` allocates nothing
    /// under `HT` but the table's own growth (OSP4 part 3, review n9). NO_MEMORY: nothing changed (the read is still held).
    pub fn reserve_handles(&mut self) -> Result<(), Status> {
        let n = self.nhandles;
        if self.handles.capacity() < n as usize {
            self.handles
                .try_reserve_exact(n as usize)
                .map_err(|_| Status::NoMemory)?;
        }
        Ok(())
    }

    /// The read ends with nothing taken (a copy that failed, a destination that is not writable, a killed caller): the bytes go back into the message,
    /// which every read may take again, first in the queue as it was (a call's reply: back in its record). An end destroyed meanwhile freed the message (and
    /// released its entries).
    ///
    /// A queued message is readable again, so the put-back is a settle of the pair asserting READABLE (OSP4 part 3, review M5): a read that skipped it was told
    /// SHOULD_WAIT and may be waiting, and an EDGE binding is told, in one take of the pair's locks.
    pub fn abort(mut self, v: &mut View<'_, KObj>) {
        self.done = true;
        let mut data = Some(core::mem::take(&mut self.data));
        let (src, prefix) = (self.src, self.prefix);
        let _ = v.with_pair_settled(self.me, self.peer, |_, ms, _| {
            let back = match ms.obj.as_mut() {
                Some(KObj::Channel(c)) => match c.msg_at(src).filter(|m| m.held) {
                    Some(m) => {
                        // (a read of a prefix had put the rest in the message: the whole message replaces it, and the rest is dropped with `data`'s remains, outside the section)
                        data = Some(core::mem::replace(
                            &mut m.data,
                            data.take().unwrap_or_default(),
                        ));
                        m.taken = 0;
                        m.held = false;
                        if matches!(src, Src::Queue(_)) {
                            c.held_msgs = c.held_msgs.saturating_sub(1);
                        }
                        if prefix {
                            c.queue.part_busy = false;
                        }
                        true
                    }
                    None => false,
                },
                _ => false,
            };
            let queued = back && matches!(src, Src::Queue(_));
            let freed = back && prefix;
            Settled {
                out: (),
                changed: queued || freed,
                asserted: if queued { abi::signals::READABLE } else { 0 }
                    | if freed { abi::signals::PREFIX_FREE } else { 0 },
                arrived: None,
            }
        });
        drop(data);
    }

    /// The message's handles into the reader's table `table` (its `HT` held by the caller; no object lock): the room checked again and made (QUOTA,
    /// NO_MEMORY), the entries taken out of the message under the end's lock (shaded as they leave it: SW1) and inserted, then `put` (the caller's write of
    /// their numbers to user memory, at most `MAX_MSG_HANDLES` words). The take-out and the insert are meant to be one epoch section of the caller's
    /// (SW1: a handle in flight); `put` runs with no object lock. A failure ends the read (`abort`): what was inserted is taken back out of the table and
    /// put back in the message (or, if the end went meanwhile, left to the full path to release, `Answer::release`). BAD_HANDLE: the end was destroyed
    /// since the take (the reader's handle was closed by another thread), which freed the message. A message with no handles needs none of this.
    pub fn move_handles(
        mut self,
        v: &mut View<'_, KObj>,
        table: &mut HandleTable,
        put: impl FnOnce(&[Handle]) -> Result<(), Status>,
    ) -> Result<HeldRead, HotError> {
        if self.nhandles == 0 {
            return Ok(self);
        }
        match self.move_in(v, table, put) {
            Ok(()) => Ok(self),
            Err(st) => {
                // (a message gone with its end: the abort finds nothing to give back)
                self.abort(v);
                Err(st.into())
            }
        }
    }

    /// `move_handles`'s steps: the room, the entries out of the message, their insert, `put` (a failed one puts them back). A frame of its own (KT13).
    #[inline(never)]
    fn move_in(
        &mut self,
        v: &mut View<'_, KObj>,
        table: &mut HandleTable,
        put: impl FnOnce(&[Handle]) -> Result<(), Status>,
    ) -> Result<(), Status> {
        // (the list `reserve_handles` made roomy, if the caller made it)
        let mut handles: Vec<Handle> = core::mem::take(&mut self.handles);
        handles.clear();
        handle_room(table, self.nhandles as usize, &mut handles)?;
        // (`None`: the end went with the message, nothing to put back, nothing to take)
        let list = entries_out(v, self.me, self.src).ok_or(Status::BadHandle)?;
        insert_entries(v, table, &list, &mut handles);
        match put(&handles) {
            Ok(()) => {
                self.handles = handles;
                Ok(())
            }
            Err(st) => {
                entries_back(v, table, (self.me, self.src), &handles, list);
                Err(st)
            }
        }
    }

    /// The read's commit, in one take of the end's and its peer's locks: the held message leaves the queue (its vectors are empty: nothing is freed
    /// under the lock), its bytes off the end's count, the meter and its job's charge, a call's entry for it complete, the pair settled, and a call
    /// request's donation asked for (`donate`, DC1: the kernel makes the edge there, **after** the section, with no object lock held: IPF1, OD326
    /// (5)). An end destroyed since the take has nothing to remove (its destruction credited the message). What was read.
    pub fn commit(
        mut self,
        v: &mut View<'_, KObj>,
        jobs: &mut dyn JobsAt,
        donate: &mut dyn FnMut(CallTag),
    ) -> Received {
        self.done = true;
        if self.is_split() {
            return self.commit_part(v, jobs);
        }
        let lent = read_commit(
            v,
            (self.me, self.peer),
            (self.src, self.prefix),
            jobs,
            donate,
        );
        Received {
            data: core::mem::take(&mut self.data),
            handles: core::mem::take(&mut self.handles),
            lent,
        }
    }
}

impl HeldRead {
    /// The commit of a read of a prefix (D33), in one take of the end's and its peer's locks: the message **stays queued, first**, with the bytes after those this read delivered
    /// (put there by [`HeldRead::keep_rest`]) and no handles (they are in the reader's table), not held; the charge of what left it (the handles' block, the delivered bytes' share)
    /// is given back to the receiving job and taken off the end's queue cost, and the pair is settled (the message is takeable again: READABLE asserted, as a put-back does; the room
    /// may make the peer WRITABLE). The bytes this read copied are freed by the caller's drop, outside the section. What was delivered. A frame of its own (KT13).
    #[inline(never)]
    fn commit_part(&mut self, v: &mut View<'_, KObj>, jobs: &mut dyn JobsAt) -> Received {
        let window = self.window as usize;
        if let Src::Queue(serial) = self.src {
            let shared = v.shared();
            let me = self.me;
            let (_, mark) = shared.marked_after(me, || {
                v.with_pair_settled(me, self.peer, |_, ms, _| {
                    let job = ms.job();
                    let done = match ms.obj.as_mut() {
                        Some(KObj::Channel(c)) => part_out(c, serial, window),
                        _ => None,
                    };
                    if let (Some(credit), Some(j)) = (done, job) {
                        jobs.at(|jl| jl.credit(j, Resource::IpcBytes, credit as u64));
                    }
                    Settled {
                        out: (),
                        changed: done.is_some(),
                        asserted: if done.is_some() {
                            abi::signals::READABLE | abi::signals::PREFIX_FREE
                        } else {
                            0
                        },
                        arrived: None,
                    }
                })
            });
            // (AVR1, as `read_commit`: the room this commit made is looked at after it: a kernel write refused for want of room is flushed by the call)
            if mark != 0 {
                v.answer().set_flush(mark);
            }
        }
        // (the bytes delivered: the vector the read held, cut to them; what is behind them is the message's own)
        self.data.truncate(window);
        Received {
            data: core::mem::take(&mut self.data),
            handles: core::mem::take(&mut self.handles),
            lent: None,
        }
    }
}

/// The held message `serial` of `c` after a read of a prefix: the first `window` bytes were delivered (its token changes), its handles are out for good, and it is queued and
/// takeable. The charge that left it (`Some(bytes)`: what the receiving job is credited and the queue's cost is lowered by), or `None` when the message is not there (its end was
/// destroyed and credited it). Allocates and frees nothing. A frame of its own (KT13).
#[inline(never)]
fn part_out(c: &mut Channel, serial: u64, window: usize) -> Option<usize> {
    let m = c.queue.get_mut(&serial).filter(|m| m.held)?;
    debug_assert!(m.handles.is_empty(), "the handles moved before the commit");
    debug_assert_eq!(
        m.taken, window,
        "the rest was put in the message by keep_rest"
    );
    let before = m.charged();
    m.taken = 0;
    m.out = 0;
    m.held = false;
    m.delivered = m.delivered.saturating_add(window);
    // (the negative control `fault-prefix-keeps-charge` leaves the queue's cost and the job's charge as the whole message had them)
    let after = if cfg!(feature = "fault-prefix-keeps-charge") {
        before
    } else {
        m.charged()
    };
    let freed = before.saturating_sub(after);
    c.queued_cost = c.queued_cost.saturating_sub(freed);
    c.held_msgs = c.held_msgs.saturating_sub(1);
    c.queue.part_busy = false;
    // (no handles in it any more: it is not a carrier)
    c.queue.carriers.remove(&serial);
    Some(freed)
}

/// Room for `n` handles in the reader's table (QUOTA when it has none: it shrank since the take), made, and in the list of their numbers. A frame of its
/// own (KT13).
#[inline(never)]
fn handle_room(table: &mut HandleTable, n: usize, handles: &mut Vec<Handle>) -> Result<(), Status> {
    if table.room() < n {
        return Err(Status::Quota);
    }
    table.reserve(n)?;
    if handles.capacity() < n {
        handles.try_reserve_exact(n).map_err(|_| Status::NoMemory)?;
    }
    Ok(())
}

/// The held message's entries taken out of it under the end's lock, each object shaded as it leaves (SW1: in flight from here to the reader's table).
/// `None`: the message went with its end. A frame of its own (KT13).
#[inline(never)]
fn entries_out(v: &View<'_, KObj>, me: ObjId, src: Src) -> Option<Vec<Entry>> {
    let shared = v.shared();
    v.with_obj(me, |o| {
        let KObj::Channel(c) = o else { return None };
        let m = c.msg_at(src).filter(|m| m.held)?;
        // (OSP6, IF1 and the in-flight barrier: each reference leaves flight in this step, the count lowered **before** the shade, so a pass's
        // gather either sees the lower count or its candidate is made live here. The negative controls `fault-copy-no-barrier` and `fault-takeout-no-shade`
        // (this shade alone: the insert's stays, which comes too late, after the pass may have decided) leave the shade out)
        for e in &m.handles {
            shared.infl_out(e.obj);
            if !cfg!(any(
                feature = "fault-copy-no-barrier",
                feature = "fault-takeout-no-shade"
            )) {
                shared.shade(e.obj);
            }
        }
        let list = core::mem::take(&mut m.handles);
        m.out = list.len();
        if matches!(src, Src::Queue(_)) {
            c.queued_handles = c.queued_handles.saturating_sub(list.len());
        }
        Some(list)
    })
    .flatten()
}

/// The taken entries into the reader's table (the room was made), their numbers into `handles`. A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::expect_used)] // INVARIANT: the table's room for them was made under its `HT`, which the caller holds (`handle_room`)
fn insert_entries(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    list: &[Entry],
    handles: &mut Vec<Handle>,
) {
    for e in list {
        handles.push(table.insert(v, e.obj, e.rights).expect("room was made"));
    }
}

/// A failed write of the handle numbers: the handles out of the reader's table, then the entries back into the held message (shaded as they go back,
/// SW1). A message gone with its end leaves its references to the full path (`Answer::release`). A frame of its own (KT13).
#[inline(never)]
fn entries_back(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    (me, src): (ObjId, Src),
    handles: &[Handle],
    list: Vec<Entry>,
) {
    for &h in handles {
        let _ = table.take_back(v, h);
    }
    let shared = v.shared();
    let mut back = Some(list);
    v.with_obj(me, |o| {
        let KObj::Channel(c) = o else { return };
        if !c.msg_at(src).is_some_and(|m| m.held) {
            return;
        }
        if let Some(list) = back.take() {
            // (OSP6, IF1: in flight again from this step, counted before the shade)
            for e in &list {
                shared.infl_in(e.obj);
                shared.shade(e.obj);
            }
            if matches!(src, Src::Queue(_)) {
                c.queued_handles = c.queued_handles.saturating_add(list.len());
            }
            if let Some(m) = c.msg_at(src) {
                m.handles = list;
                m.out = 0;
            }
        }
    });
    if let Some(list) = back {
        for e in list {
            v.answer().push_release(e.obj);
        }
    }
}

/// `channel_read`'s commit (see [`HeldRead::commit`]): the caller of a `channel_call` request, if the message was one (L22), its call marked read (CALL2); a call's
/// reply is taken out of the record, which is marked done. A frame of its own (KT13).
#[inline(never)]
fn read_commit(
    v: &mut View<'_, KObj>,
    (me, peer): (ObjId, Option<ObjId>),
    (src, prefix): (Src, bool),
    jobs: &mut dyn JobsAt,
    donate: &mut dyn FnMut(CallTag),
) -> Option<CallTag> {
    let shared = v.shared();
    let reader = v.answer().reader();
    // (a reply's take needs this end alone)
    let peer = if matches!(src, Src::Reply(_)) {
        None
    } else {
        peer
    };
    let (lent, mark) = shared.marked_after(me, || {
        v.with_pair_settled(me, peer, |cx, ms, ps| {
            let job = ms.job();
            let Some(KObj::Channel(c)) = ms.obj.as_mut() else {
                return refused(None);
            };
            if !c.msg_at(src).is_some_and(|m| m.held) {
                return refused(None);
            }
            let Some((cost, caller)) = commit_out(c, src, lent_places(cx.shared, me)) else {
                return refused(None);
            };
            if let Some(j) = job {
                jobs.at(|jl| jl.credit(j, Resource::IpcBytes, cost as u64));
            }
            // (a request's reader marks its call read, on the caller's end: the reply is then accepted; the caller's end is the peer's, locked with this one)
            if let Some(tag) = caller {
                mark_read(ps, tag.id, reader);
            }
            // (D34: a read of a prefix that takes its message whole ends the end's busy state)
            if prefix {
                c.queue.part_busy = false;
            }
            Settled {
                out: caller,
                changed: matches!(src, Src::Queue(_)) || prefix,
                asserted: if prefix { abi::signals::PREFIX_FREE } else { 0 },
                arrived: None,
            }
        })
        .flatten()
    });
    // (AVR1: the message left the queue in `marked_after`'s take, **then** the mark was looked at (`SeqCst` both): a pager's request that the kernel's write was
    // refused for want of room, whose flusher stored the mark and then tried once more, is written by whichever of the two comes second. The flush is the call's,
    // after its section)
    if mark != 0 {
        v.answer().set_flush(mark);
    }
    if let Some(lent) = lent {
        donate(lent);
    }
    lent
}

/// The message `src` out of its end for good (a read's commit): its charge and the call it is the request of. A frame of its own (KT13).
#[inline(never)]
fn commit_out(c: &mut Channel, src: Src, lent: usize) -> Option<(usize, Option<CallTag>)> {
    match src {
        Src::Queue(serial) => {
            let m = c.take(serial)?;
            c.held_msgs = c.held_msgs.saturating_sub(1);
            // (the room the queue does not need any more is given back, so that the maps hold what the messages are charged for: allocates nothing)
            c.lower_maps(lent);
            Some((m.charged(), m.caller))
        }
        Src::Reply(id) => reply_done(c, id),
    }
}

/// The call `id`'s reply, whose read is committed: the record is marked done and the message in it emptied in place. Its charge and the caller it names (none, a reply
/// answers no call). A frame of its own (KT13).
#[inline(never)]
fn reply_done(c: &mut Channel, id: u64) -> Option<(usize, Option<CallTag>)> {
    let rec = c.calls.get_mut(&id)?;
    if !matches!(rec.state, CallState::Replied) {
        return None;
    }
    let out = (rec.reply.charged(), rec.reply.caller);
    rec.state = CallState::Done;
    rec.reply.clear();
    c.calls.replied_sub();
    Some(out)
}

/// The call `id` of the channel end in `slot` (the caller's end) is read: its record's state becomes `Read`, so that a reply is accepted (CALL2). A call that
/// ended has no record: nothing changes (the reply to it will say CALLER_GONE).
fn mark_read(slot: Option<&mut crate::object::Slot<KObj>>, id: u64, reader: crate::sched::Tid) {
    if let Some(KObj::Channel(c)) = slot.and_then(|s| s.obj.as_mut()) {
        if let Some(rec) = c.calls.get_mut(&id) {
            if matches!(rec.state, CallState::Queued { .. }) {
                rec.state = CallState::Read { reader };
            }
        }
    }
}

/// The call `id`'s record back to `Queued` (its request's one-section read was undone).
fn unmark_read(slot: Option<&mut crate::object::Slot<KObj>>, id: u64, serial: u64) {
    if let Some(KObj::Channel(c)) = slot.and_then(|s| s.obj.as_mut()) {
        if let Some(rec) = c.calls.get_mut(&id) {
            if matches!(rec.state, CallState::Read { .. }) {
                rec.state = CallState::Queued { serial };
            }
        }
    }
}

/// A message taken out of its queue in one section of the pair (IPF1, OD326 (5)): a `channel_call`'s reply, or its request as the server reads it.
/// Its handles are in the reader's table **hidden** ([`HandleTable::insert_hidden`]): no value names them until [`OnceRead::done`] publishes them, so
/// no other thread of the reader can close or send one while the bytes are copied, and a put back finds every one. The bytes are the caller's to copy.
/// What is left needs no object lock to succeed: [`OnceRead::done`] publishes the handles and gives back the queued bytes' charge, or
/// [`OnceRead::restore`] puts the message back (a copy that failed: a read takes nothing until the copy has succeeded). Until one of the two the
/// message is **lent** ([`Shared::lent`](crate::object::Shared::lent)): its place in the queue is kept, so the put back allocates nothing and cannot
/// fail, a reader of a closed peer's end is not told PEER_CLOSED, its charge stands and its job is held by a use. Only the end's own destruction
/// meanwhile drops it (with its references), as it drops every queued message.
/// The caller makes an empty one and [`read_once`] fills it: it is too large to be passed up through the take by value (KT13).
pub struct OnceRead {
    me: ObjId,
    peer: Option<ObjId>,
    /// Where the message was taken from (a queue's place is kept for it, a call's record keeps its reply's).
    src: Src,
    /// The message as it was in the queue (its handle entries stay here, for the put back).
    msg: Message,
    /// The hidden handles of its entries in the reader's table, in order.
    handles: Vec<Handle>,
    job: Option<JobId>,
    cost: usize,
    /// A message is in it: it ends with [`OnceRead::done`] or [`OnceRead::restore`].
    live: bool,
    /// The message was held where it is instead ([`OnceRead::take_held`]).
    held: Option<HeldRead>,
}

impl Default for OnceRead {
    fn default() -> OnceRead {
        OnceRead::new()
    }
}

impl Drop for OnceRead {
    fn drop(&mut self) {
        debug_assert!(!self.live, "a OnceRead ends with done or restore");
    }
}

impl core::fmt::Debug for OnceRead {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OnceRead")
            .field("me", &self.me)
            .field("src", &self.src)
            .field("bytes", &self.msg.data.len())
            .field("handles", &self.handles.len())
            .finish()
    }
}

/// The end `ch` names for a one-section read, and its peer by the hint: **by the table alone** (the kind and the peer are looked at under the take,
/// `read_once`). A handle that lacks READ goes through `read_end`, which gives the errors in their order.
pub fn once_end(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    ch: Handle,
) -> Result<(ObjId, Option<ObjId>), HotError> {
    let e = table.get(ch)?;
    if !e.rights.contains(Rights::READ) {
        return Err(match read_end(v, table, ch) {
            Err(x) => x,
            Ok(_) => Status::AccessDenied.into(),
        });
    }
    let peer = v.shared().peer_hint(e.obj).filter(|&p| p != e.obj);
    Ok((e.obj, peer))
}

/// What a one-section read asks of the take.
pub struct OnceAsk {
    /// Read the reply of the call with this id (`channel_call`'s reply, staged in its record), not the queue's oldest message.
    pub reply: Option<u64>,
    /// The reader's buffers: bytes and handles.
    pub max: (usize, usize),
    /// Take whole only a `channel_call` request (a server's `channel_read`); anything else is held. False: the reply of a call, taken whole.
    pub calls_only: bool,
}

/// Whether a one-section read of `end` should hold the reader's `HT` and give [`read_once`] the table: the reader has a handle buffer (`max_handles`)
/// and a message with handles was queued on the end at some time (`Shared::carries`).
pub fn once_wants_table(
    v: &View<'_, KObj>,
    (me, _): (ObjId, Option<ObjId>),
    max_handles: usize,
) -> bool {
    max_handles > 0 && v.shared().carries(me)
}

/// `channel_read`'s take and commit in **one section** of the end's and its peer's locks (`(me, peer)` from [`once_end`]): the message picked as
/// [`read_begin`] picks it (the same errors in the same order, nothing changed by one) and taken out of the queue into `read` (an empty
/// [`OnceRead`]), its handles hidden into the reader's table `table` (its `HT` held by the caller, with the epoch section; `None`: the reader has no
/// handle buffer, and a message with handles is refused by its sizes). With `calls_only` a message that is no call request is held where it is
/// instead, which [`OnceRead::take_held`] gives. `Full(Route)`: the end is not as the hint said, nothing changed, read it the held way. `Full` also
/// for a table with no room made. A frame of its own (KT13).
#[inline(never)]
pub fn read_once(
    v: &mut View<'_, KObj>,
    mut table: Option<&mut HandleTable>,
    (me, peer): (ObjId, Option<ObjId>),
    ask: &OnceAsk,
    jobs: &mut dyn JobsAt,
    read: &mut OnceRead,
) -> Result<(), HotError> {
    debug_assert!(!read.live && read.held.is_none(), "an empty OnceRead");
    // (the table's room and the list of numbers are made before the take: nothing of them is allocated under the end's lock, K6)
    let room = once_room(table.as_deref_mut(), ask.max.1, &mut read.handles)?;
    once_take(v, (me, peer), ask, (room, table.is_some()), jobs, read)?;
    if let (true, Some(t)) = (read.live, table) {
        once_hide(v, t, read);
    }
    Ok(())
}

/// The room the reader's table `t` has for a message's handles (with no table: any message's), made for the `max` the reader has a buffer for, and the
/// list of their numbers. A frame of its own (KT13).
#[inline(never)]
fn once_room(
    t: Option<&mut HandleTable>,
    max: usize,
    handles: &mut Vec<Handle>,
) -> Result<usize, HotError> {
    let Some(t) = t else {
        return Ok(MAX_MSG_HANDLES);
    };
    let room = t.room();
    let n = max.min(MAX_MSG_HANDLES).min(room);
    if n > 0 && handle_room(t, n, handles).is_err() {
        return Err(HotError::Full(Full::Refused));
    }
    Ok(room)
}

/// The taken message's entries into the reader's table, hidden (the room was made; the take's epoch section holds, SW1). A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::expect_used)] // INVARIANT: the table's room for them was made under its `HT`, which the caller holds (`once_room`)
fn once_hide(v: &mut View<'_, KObj>, t: &mut HandleTable, read: &mut OnceRead) {
    for e in &read.msg.handles {
        read.handles
            .push(t.insert_hidden(v, e.obj, e.rights).expect("room was made"));
    }
}

/// `read_once`'s section: what was taken or held is left in `read` (a frame of its own, and the body in another: KT13).
#[inline(never)]
fn once_take(
    v: &mut View<'_, KObj>,
    (me, peer): (ObjId, Option<ObjId>),
    ask: &OnceAsk,
    (room, have_table): (usize, bool),
    jobs: &mut dyn JobsAt,
    read: &mut OnceRead,
) -> Result<(), HotError> {
    let shared = v.shared();
    let reader = v.answer().reader();
    // (a call's reply is in the caller's own end: its take needs that end alone, one take of one lock, CALL2)
    let locked = if ask.reply.is_some() { None } else { peer };
    let (r, mark) = shared.marked_after(me, || {
        v.with_pair_settled(me, locked, |cx, ms, ps| {
            let found = once_pick(
                ms,
                (me, peer),
                ask,
                (room, have_table, &|| cx.shared.lent_wanted(me)),
                read,
            );
            // (a reply's read changes no signal word: it locked the caller's end alone, and the word of an end follows its peer too. A message held where it is
            // changes it when it was the last takeable one: NR8)
            let changed = (read.live && matches!(read.src, Src::Queue(_)))
                || (ask.reply.is_none() && read.held.is_some() && hold_changed_word(ms));
            if read.live {
                once_taken(cx.shared, read, jobs);
                // (a call's request: its call is marked read, on the caller's end, in the same take, so a reply is accepted from here on)
                if let (Src::Queue(_), Some(tag)) = (read.src, read.msg.caller) {
                    mark_read(ps, tag.id, reader);
                }
                // (the room the queue does not need now is given back, the place of the message out kept: a queue drained by these reads holds no more than its
                // messages are charged for, as one drained by `read_commit` does; allocates nothing)
                if let Some(KObj::Channel(c)) = ms.obj.as_mut() {
                    c.lower_maps(lent_places(cx.shared, me));
                }
                // (NR8: on a closed peer's end PEER_CLOSED stays down while a message is out; the last read to end settles the end, `end_of_stream`)
                if matches!(read.src, Src::Queue(_)) {
                    lend_holds_peer_closed(cx.shared, ms, me);
                }
            }
            Settled {
                out: found,
                changed,
                asserted: 0,
                arrived: None,
            }
        })
    });
    // (AVR1: this take removes a message too, and looked at the flush mark after it, as `read_commit` does: a reader that makes room by this path flushes)
    if mark != 0 {
        v.answer().set_flush(mark);
    }
    r.unwrap_or(Err(Status::BadHandle.into()))
}

/// Whether the message the take just held changed the end's word (the last takeable one: NR8). A frame of its own (KT13).
#[inline(never)]
fn hold_changed_word(ms: &crate::object::Slot<KObj>) -> bool {
    matches!(ms.obj.as_ref(), Some(KObj::Channel(c)) if c.hold_changed_word())
}

/// A message just went out of the end's queue with a one-section read: on a closed peer's end PEER_CLOSED is down until the last of them ends (NR8; the end's lock
/// held). A frame of its own (KT13).
#[inline(never)]
fn lend_holds_peer_closed(
    shared: &crate::object::Shared<KObj>,
    ms: &mut crate::object::Slot<KObj>,
    me: ObjId,
) {
    if let Some(KObj::Channel(c)) = ms.obj.as_mut() {
        if c.peer_closed && shared.lent_wanted(me) {
            c.lent_hold = true;
        }
    }
}

/// The message of the take, under the end's lock: held where it is, or out of the queue into `read` (nothing changed by an error). A frame of its own
/// (KT13).
#[inline(never)]
fn once_pick(
    ms: &mut crate::object::Slot<KObj>,
    (me, peer): (ObjId, Option<ObjId>),
    ask: &OnceAsk,
    (room, have_table, lent): (usize, bool, &dyn Fn() -> bool),
    read: &mut OnceRead,
) -> Result<(), HotError> {
    let job = ms.job();
    let Some(KObj::Channel(c)) = ms.obj.as_mut() else {
        return Err(Status::WrongType.into());
    };
    if c.peer != peer {
        return Err(HotError::Full(Full::Route));
    }
    let src = read_pick(c, ask.reply, ask.max, (room, lent))?;
    let whole = c.msg_at(src).is_some_and(|m| {
        (!ask.calls_only || m.caller.is_some()) && (m.handles.is_empty() || have_table)
    });
    if !whole {
        return once_hold(c, src, me, &mut read.held);
    }
    once_remove(c, src, (me, peer), job, read)
}

/// The message `serial` held in its queue ([`hold`]). A frame of its own (KT13).
#[inline(never)]
fn once_hold(
    c: &mut Channel,
    src: Src,
    me: ObjId,
    held: &mut Option<HeldRead>,
) -> Result<(), HotError> {
    *held = Some(hold(c, me, src)?);
    Ok(())
}

/// The message `src` out of its queue (or a call's reply out of its record, which is marked done), its bytes with it, into `read`. A queued message's place
/// stays kept (`entries_for` counts the messages out: the lend is counted by [`once_taken`], in this same take). A frame of its own (KT13).
#[inline(never)]
fn once_remove(
    c: &mut Channel,
    src: Src,
    (me, peer): (ObjId, Option<ObjId>),
    job: Option<JobId>,
    read: &mut OnceRead,
) -> Result<(), HotError> {
    match src {
        Src::Queue(serial) => queue_swap_out(c, serial, &mut read.msg)?,
        Src::Reply(id) => reply_swap_out(c, id, &mut read.msg)?,
    }
    let peer = if matches!(src, Src::Reply(_)) {
        None
    } else {
        peer
    };
    (read.me, read.peer, read.job, read.src) = (me, peer, job, src);
    read.cost = read.msg.charged();
    read.live = true;
    Ok(())
}

/// The queued message `serial` out of its queue into `into`. A frame of its own (KT13).
#[inline(never)]
fn queue_swap_out(c: &mut Channel, serial: u64, into: &mut Message) -> Result<(), HotError> {
    *into = c.take(serial).ok_or(Status::BadState)?;
    Ok(())
}

/// The call `id`'s reply out of its record into `into` (a swap: the record keeps the empty message `into` had), the record marked done. A frame of its own (KT13).
#[inline(never)]
fn reply_swap_out(c: &mut Channel, id: u64, into: &mut Message) -> Result<(), HotError> {
    let rec = c.calls.get_mut(&id).ok_or(Status::BadState)?;
    if !matches!(rec.state, CallState::Replied) {
        return Err(Status::BadState.into());
    }
    core::mem::swap(&mut rec.reply, into);
    rec.state = CallState::Done;
    c.calls.replied_sub();
    Ok(())
}

/// What the taking of a message does beside its queue, in the same section. A frame of its own (KT13).
#[inline(never)]
fn once_taken(shared: &crate::object::Shared<KObj>, read: &OnceRead, jobs: &mut dyn JobsAt) {
    // (a queued message's place is kept until the read ends, and no reader is told its peer's end of stream meanwhile)
    if matches!(read.src, Src::Queue(_)) {
        shared.lend(read.me);
    }
    // (the charge stays until the copy has succeeded: the job is held so that it is there for the credit, or for the message put back, should the
    // end go meanwhile)
    if let Some(j) = read.job {
        jobs.at(|jl| jl.retain(j));
    }
    // (OSP6, IF1: each reference leaves flight in this step, the count lowered before the shade; SW1: the insert is in the same epoch section)
    for e in &read.msg.handles {
        shared.infl_out(e.obj);
        if !cfg!(any(
            feature = "fault-copy-no-barrier",
            feature = "fault-takeout-no-shade"
        )) {
            shared.shade(e.obj);
        }
    }
}

impl OnceRead {
    /// An empty one, for [`read_once`] to fill (no allocation).
    pub fn new() -> OnceRead {
        OnceRead {
            me: ObjId::NONE,
            peer: None,
            src: Src::Queue(0),
            msg: Message::empty(),
            handles: Vec::new(),
            job: None,
            cost: 0,
            live: false,
            held: None,
        }
    }

    /// Whether [`read_once`] held the message: if so the held read is left in `out` (by a swap: no copy of it on the caller's stack, KT13).
    pub fn held_into(&mut self, out: &mut Option<HeldRead>) -> bool {
        core::mem::swap(&mut self.held, out);
        out.is_some()
    }

    /// The held read, if [`read_once`] held the message instead of taking it.
    pub fn take_held(&mut self) -> Option<HeldRead> {
        self.held.take()
    }

    /// The message's bytes, for the caller's copy (with no lock held).
    pub fn data(&self) -> &[u8] {
        &self.msg.data
    }

    /// The numbers the message's handles will have ([`OnceRead::done`] makes them name it), for the caller's copy.
    pub fn handles(&self) -> &[Handle] {
        &self.handles
    }

    /// The read's end, with no object lock: the handles published in the reader's table (`table`: its `HT` held; `None` only for a message with no
    /// handles), the queued bytes off the meter and the job's charge. What was read; a call request's caller is in `lent`, for the donation (DC1),
    /// which the caller of this makes now.
    pub fn done(
        &mut self,
        v: &mut View<'_, KObj>,
        table: Option<&mut HandleTable>,
        jobs: &mut dyn JobsAt,
    ) -> Received {
        self.live = false;
        debug_assert!(self.handles.is_empty() || table.is_some(), "the table");
        if let Some(t) = table {
            for &h in &self.handles {
                t.publish(h);
            }
        }
        if matches!(self.src, Src::Queue(_)) && v.shared().unlend(self.me) {
            end_of_stream(v, (self.me, self.peer));
        }
        if let Some(j) = self.job {
            jobs.at(|jl| {
                jl.credit(j, Resource::IpcBytes, self.cost as u64);
                jl.release(j);
            });
        }
        Received {
            data: core::mem::take(&mut self.msg.data),
            handles: core::mem::take(&mut self.handles),
            lent: self.msg.caller,
        }
    }

    /// The copy failed: the hidden handles out of the reader's table (`table`: its `HT` held, with an epoch section) and the message back in its
    /// queue at the place kept for it, readable again (the settle and the wakes of [`HeldRead::abort`]). Nothing is allocated and nothing can fail; an
    /// end destroyed meanwhile has no queue to go back to, and the message goes as its queued ones did: the charge given back here, the references
    /// left to the full path (`Answer::release`).
    pub fn restore(
        &mut self,
        v: &mut View<'_, KObj>,
        table: Option<&mut HandleTable>,
        jobs: &mut dyn JobsAt,
    ) {
        self.live = false;
        debug_assert!(self.handles.is_empty() || table.is_some(), "the table");
        if let Some(t) = table {
            for &h in &self.handles {
                let _ = t.take_hidden(v, h);
            }
        }
        self.handles.clear();
        let mut msg = Some(core::mem::replace(&mut self.msg, Message::empty()));
        let (me, src) = (self.me, self.src);
        let _ = v.with_pair_settled(me, self.peer, |cx, ms, ps| {
            // (the request of a call was marked read by the take: the call is back to waiting for a read)
            if let (Some(tag), Src::Queue(serial)) = (msg.as_ref().and_then(|m| m.caller), src) {
                unmark_read(ps, tag.id, serial);
            }
            let back = once_put_back(cx.shared, me, ms, (src, &mut msg));
            if back && matches!(src, Src::Queue(_)) {
                // (the put back asserts READABLE: a reader turned away is told by it; the last message out of a closed peer's end back, PEER_CLOSED is up
                // again with it: NR8)
                if cx.shared.unlend(me) {
                    if let Some(KObj::Channel(c)) = ms.obj.as_mut() {
                        c.lent_hold = false;
                    }
                }
            }
            let queued = back && matches!(src, Src::Queue(_));
            Settled {
                out: (),
                changed: queued,
                asserted: if queued { abi::signals::READABLE } else { 0 },
                arrived: None,
            }
        });
        // (not put back: the end went)
        if let Some(lost) = &msg {
            once_lost(v, lost, (self.job, self.cost), jobs);
        }
        if let Some(j) = self.job {
            jobs.at(|jl| jl.release(j));
        }
    }
}

/// The last message out of a closed peer's end was read: PEER_CLOSED, down while it was out (NR8), is up, and asserted, so that the end's waiters and EDGE
/// bindings look once more and are told the stream ended. A frame of its own (KT13).
#[inline(never)]
fn end_of_stream(v: &mut View<'_, KObj>, (me, peer): (ObjId, Option<ObjId>)) {
    let _ = v.with_pair_settled(me, peer, |cx, ms, _| {
        // (a read that took another message out of the end since keeps the hold: its own last one ends it. The lend rises only under this lock)
        if cx.shared.lent(me) == 0 {
            if let Some(KObj::Channel(c)) = ms.obj.as_mut() {
                c.lent_hold = false;
            }
        }
        let closed = matches!(ms.obj.as_ref(), Some(KObj::Channel(c)) if c.peer_closed);
        Settled {
            out: (),
            changed: closed,
            asserted: if closed { abi::signals::PEER_CLOSED } else { 0 },
            arrived: None,
        }
    });
}

/// The message back in its queue at its place, if its end is there (it stays in `msg` else). Its place was kept (every push leaves room for the lent,
/// `ipc::admit_message`): nothing is allocated. A frame of its own (KT13).
#[inline(never)]
fn once_put_back(
    shared: &crate::object::Shared<KObj>,
    me: ObjId,
    ms: &mut crate::object::Slot<KObj>,
    (src, msg): (Src, &mut Option<Message>),
) -> bool {
    let Some(KObj::Channel(c)) = ms.obj.as_mut() else {
        return false;
    };
    if let Src::Reply(id) = src {
        return put_back_reply(shared, c, id, msg);
    }
    let Some(m) = msg.take() else {
        return false;
    };
    debug_assert!(
        {
            let n = c
                .queue
                .len()
                .saturating_add(c.held)
                .saturating_add(shared.lent(me) as usize);
            c.queue.fits(n)
        },
        "the place was kept"
    );
    for e in &m.handles {
        shared.infl_in(e.obj);
        shared.shade(e.obj);
    }
    c.put(m);
    true
}

/// A call's reply back into its record, if the call is still there (it is, but for the end's destruction, which frees the record with the end). A frame of its own
/// (KT13).
#[inline(never)]
fn put_back_reply(
    shared: &crate::object::Shared<KObj>,
    c: &mut Channel,
    id: u64,
    msg: &mut Option<Message>,
) -> bool {
    let Some(rec) = c.calls.get_mut(&id) else {
        return false;
    };
    if !matches!(rec.state, CallState::Done) {
        return false;
    }
    let Some(m) = msg.as_mut() else {
        return false;
    };
    core::mem::swap(&mut rec.reply, m);
    *msg = None;
    for e in &rec.reply.handles {
        shared.infl_in(e.obj);
        shared.shade(e.obj);
    }
    rec.state = CallState::Replied;
    c.calls.replied_add();
    true
}

/// A message whose end went while it was out: its charge given back and its references left to the full path. A frame of its own (KT13).
#[inline(never)]
fn once_lost(
    v: &mut View<'_, KObj>,
    lost: &Message,
    (job, cost): (Option<JobId>, usize),
    jobs: &mut dyn JobsAt,
) {
    if let Some(j) = job {
        jobs.at(|jl| jl.credit(j, Resource::IpcBytes, cost as u64));
    }
    for e in &lost.handles {
        v.answer().push_release(e.obj);
    }
}

/// `channel_read` in one go, for a caller that holds the reader's table (`HT`) across it: the take, `copy` (the caller's copy of
/// the bytes), the handles moved and `put` (their numbers), the commit. A failure at any step ends the read with nothing taken (see [`HeldRead`]).
#[allow(clippy::too_many_arguments)] // (a read's arguments, and the caller's three hooks)
pub fn channel_read(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    ch: Handle,
    reply: Option<u64>,
    max: (usize, usize),
    jobs: &mut dyn JobsAt,
    (copy, put): (
        impl FnOnce(&[u8]) -> Result<(), Status>,
        impl FnOnce(&[Handle]) -> Result<(), Status>,
    ),
    donate: &mut dyn FnMut(CallTag),
) -> Result<Received, HotError> {
    let room = table.room();
    match read_begin(v, &*table, ch, reply, max, room) {
        Ok(held) => read_rest(v, table, held, jobs, (copy, put), donate),
        Err(e) => Err(e),
    }
}

/// `channel_read` after the take: the copy, the handles, the commit. A frame of its own (KT13).
#[inline(never)]
fn read_rest(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    held: HeldRead,
    jobs: &mut dyn JobsAt,
    (copy, put): (
        impl FnOnce(&[u8]) -> Result<(), Status>,
        impl FnOnce(&[Handle]) -> Result<(), Status>,
    ),
    donate: &mut dyn FnMut(CallTag),
) -> Result<Received, HotError> {
    if let Err(st) = copy(held.data()) {
        held.abort(v);
        return Err(st.into());
    }
    read_move_commit(v, table, held, jobs, put, donate)
}

/// `channel_read`'s handles moved, then its commit. A frame of its own (KT13).
#[inline(never)]
fn read_move_commit(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    held: HeldRead,
    jobs: &mut dyn JobsAt,
    put: impl FnOnce(&[Handle]) -> Result<(), Status>,
    donate: &mut dyn FnMut(CallTag),
) -> Result<Received, HotError> {
    match held.move_handles(v, table, put) {
        Ok(held) => Ok(held.commit(v, jobs, donate)),
        Err(e) => Err(e),
    }
}

/// `object_signal(h, clear, set)` (`ipc::object_signal`'s code over the view): an event's bits, or the caller's own channel end's or socket end's.
pub fn object_signal(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    clear: u32,
    set: u32,
) -> Result<(), HotError> {
    Ok(object_signal_in(v, table, h, clear, set)?)
}

/// `object_signal_peer(h, clear, set)` (`ipc::object_signal_peer`'s code over the view): no allocation, no lock beyond the pair's.
pub fn object_signal_peer(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    clear: u32,
    set: u32,
) -> Result<(), HotError> {
    Ok(object_signal_peer_in(v, table, h, clear, set)?)
}

/// The thread object's SUSPENDED word raised or lowered, its observers told (`ipc::thread_set_suspended`'s code over the view).
pub fn thread_set_suspended(v: &mut View<'_, KObj>, obj: ObjId, suspended: bool) {
    thread_set_suspended_in(v, obj, suspended);
}

/// The process and kernel thread a thread handle that carries `need` names (`ksys::thread_target`'s lookup, over the view's cells and the caller's table).
pub fn thread_of(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(u64, Option<crate::sched::Tid>), Status> {
    thread_of_in(v.cells(), table, h, need)
}

/// `socket_shutdown(h)` (`ipc::socket_shutdown`'s code over the view).
pub fn socket_shutdown(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
) -> Result<(), HotError> {
    Ok(socket_shutdown_in(v, table, h)?)
}

/// `socket_write(h, bytes, len, flags)` (IPK2): the write's bytes are copied by `fill` (before any lock, a page's worth at a time), then queued in one take of the
/// two ends' locks. How many bytes went. The errors are `ipc::socket_write_in`'s; `Full(SocketRoom)` when the end's queue map has no room made for the pages,
/// and `Full(Refused)` when the copy failed (the full path reports it). What the write did not use is freed after the locks.
pub fn socket_write(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    (len, flags): (usize, u64),
    fill: &mut dyn WriteFill,
    jobs: &mut dyn JobsAt,
) -> Result<usize, HotError> {
    socket_write_flow(v, table, h, (len, flags), fill, jobs)
}

/// `socket_read(h, max)`: the end's pages that cover up to `max` bytes taken out of its queue (one take of the end's lock, the pair settled), given to `copy` (the
/// caller's copy to user memory, with no lock held), then the pages read are given back and credited and the rest put back at the front (one take, the pair
/// settled). How many bytes. A failed copy takes nothing (the pages go back). The errors are `ipc::socket_read_in`'s.
pub fn socket_read(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
    jobs: &mut dyn JobsAt,
    mut copy: impl FnMut(&ReadClaim) -> Result<(), Status>,
) -> Result<usize, HotError> {
    let mut claim = socket_claim_in(v, table, h, (max, None))?;
    let n = claim.n();
    if n == 0 {
        return Ok(0);
    }
    if let Err(e) = copy(&claim) {
        socket_abort_in(v, &mut claim);
        return Err(e.into());
    }
    socket_commit_in(v, &mut claim, jobs)?;
    drop(claim);
    Ok(n)
}

/// `port_queue(port, key, payload)`: the packet charged, listed and the port's waiters told in one take of its `PORTQ`. The errors are
/// `ipc::port_queue_in`'s; `Full(Prune)` when the port has dead bindings to prune, `Full(PortRoom)` when its slab is full to its capacity.
pub fn port_queue(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    port: Handle,
    key: u64,
    payload: [u8; abi::port_packet::PAYLOAD_BYTES],
    jobs: &mut dyn JobsAt,
) -> Result<(), HotError> {
    let port_obj = port_hot(v, table, port, Rights::WRITE)?;
    port_queue_in_view(v, jobs, port_obj, key, payload)
}

/// The port `port` names (with `need`), and that it has no dead bindings to prune (`Full(Prune)`: pruning frees slots and index entries, the full
/// path's).
fn port_hot(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    port: Handle,
    need: Rights,
) -> Result<ObjId, HotError> {
    let id = resolve_in(
        v.cells(),
        table,
        port,
        Some(abi::info::kind::PORT),
        need,
        |_, _| (),
    )?
    .0
    .id;
    let dead = v
        .with_q(id, |q| q.port.as_ref().map(|p| p.dead != NIL))
        .flatten()
        .ok_or(Status::BadHandle)?;
    if dead {
        return Err(HotError::Full(Full::Prune));
    }
    Ok(id)
}

/// How a poll's take is undone.
#[derive(Clone, Copy)]
enum Undo {
    /// A packet unlinked from the ready list (its slot kept, not freed or credited until the commit).
    Packet(u32),
    /// A binding reported: which binding it was (its slot's generation, and its object and key: the slot may be freed and handed to another binding,
    /// even one of the same object and key, while the poll copies with no lock held; OSP4 part 3, review M2 and re-review B4), what it was before
    /// (armed, pending).
    Binding {
        slot: u32,
        gen: u32,
        obj: ObjId,
        key: u64,
        armed: bool,
        pending: u32,
    },
}

/// `port_wait`'s poll (`port_wait_many`, AB4): up to `max` items, the oldest first (as many successive polls of one would give them), **taken out
/// under `PORTQ`** (a packet unlinked, its slot kept; a binding reported), into `out` (made roomy here, before any lock); then `copy` (the caller's copy
/// of the records to user memory, no lock held, over the caller's context `cx`); then the commit (the packets' slots freed and credited, the ledger
/// reached through `cx` only after `copy`: T305 B) or, on a failed copy, the put-back (everything relinked at the head in its order, the bindings'
/// state restored; a level binding put back is reported with its signals as they are at the next poll). How many items. A user packet the record has
/// no room for (`user_ok`) stops the poll (BUFFER_TOO_SMALL if it is the first). `Full(Prune)` when the port has dead bindings.
#[allow(clippy::too_many_arguments)] // (a poll's arguments, and the caller's context with its two hooks)
pub fn port_poll<C: ?Sized>(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    port: Handle,
    (max, user_ok): (usize, bool),
    out: &mut Vec<PortItem>,
    cx: &mut C,
    copy: impl FnOnce(&[PortItem], &mut C) -> Result<(), Status>,
    ledger: impl FnOnce(&mut C) -> &mut dyn JobsAt,
) -> Result<usize, HotError> {
    let (port_obj, n, mut undo) = poll_prepare(v, table, port, max, out)?;
    poll_all(v, port_obj, (n, user_ok), out, &mut undo)?;
    if out.is_empty() {
        return Ok(0);
    }
    v.settle_port(port_obj);
    match copy(out, cx) {
        Ok(()) => {
            poll_commit(v, port_obj, &undo, ledger(cx));
            Ok(out.len())
        }
        Err(st) => {
            poll_put_back(v, port_obj, &undo);
            out.clear();
            Err(st.into())
        }
    }
}

/// The poll's look-up and its room (in `out` and for the undo list), before any lock: the port, how many items at most, the undo list. A frame of its
/// own (KT13).
#[inline(never)]
fn poll_prepare(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    port: Handle,
    max: usize,
    out: &mut Vec<PortItem>,
) -> Result<(ObjId, usize, Vec<Undo>), HotError> {
    let port_obj = port_hot(v, table, port, Rights::WAIT)?;
    let n = v
        .with_q(port_obj, |q| q.port.as_ref().map(|p| p.listed.min(max)))
        .flatten()
        .ok_or(Status::BadHandle)?;
    out.clear();
    out.try_reserve_exact(n).map_err(|_| Status::NoMemory)?;
    let mut undo: Vec<Undo> = Vec::new();
    undo.try_reserve_exact(n).map_err(|_| Status::NoMemory)?;
    Ok((port_obj, n, undo))
}

/// Up to `n` items taken (`poll_take`), into `out` and `undo` (their room made); an error puts back what was taken. A frame of its own (KT13).
#[inline(never)]
fn poll_all(
    v: &mut View<'_, KObj>,
    port_obj: ObjId,
    (n, user_ok): (usize, bool),
    out: &mut Vec<PortItem>,
    undo: &mut Vec<Undo>,
) -> Result<(), HotError> {
    for _ in 0..n {
        match poll_take(v, port_obj, user_ok, (out, undo)) {
            Ok(true) => {}
            Ok(false) => break,
            Err(Status::BufferTooSmall) if !out.is_empty() => break,
            Err(e) => {
                poll_put_back(v, port_obj, undo);
                return Err(e.into());
            }
        }
    }
    Ok(())
}

/// One item of the poll: the head of the ready list taken out (a packet in one take of `PORTQ`; a binding read, its object's signals looked at with
/// the port's lock let go, and reported in a second take if it is still the head, else the step starts again). A frame of its own (KT13).
#[inline(never)]
fn poll_take(
    v: &View<'_, KObj>,
    port: ObjId,
    user_ok: bool,
    (out, undo): (&mut Vec<PortItem>, &mut Vec<Undo>),
) -> Result<bool, Status> {
    loop {
        // (matches, not `?`, and the item pushed where it is made: the frame keeps no copy of an item, KT13)
        let (slot, gen, obj) = match poll_head_in(v, port, user_ok) {
            Ok(Head::Empty) => return Ok(false),
            Ok(Head::Packet(item, slot)) => {
                v.shared().port_units_add(1);
                out.push(item);
                undo.push(Undo::Packet(slot));
                return Ok(true);
            }
            Ok(Head::Binding(slot, gen, obj)) => (slot, gen, obj),
            Err(e) => return Err(e),
        };
        match poll_report_in(v, port, (slot, gen, obj), (out, undo)) {
            Ok(true) => {
                v.shared().port_units_add(1);
                return Ok(true);
            }
            Ok(false) => {}
            Err(e) => return Err(e),
        }
    }
}

/// The head of the ready list under `PORTQ` (`poll_head`). A frame of its own (KT13).
#[inline(never)]
fn poll_head_in(v: &View<'_, KObj>, port: ObjId, user_ok: bool) -> Result<Head, Status> {
    v.with_q(port, |q| {
        let p = q.port.as_mut()?;
        Some(poll_head(p, user_ok))
    })
    .flatten()
    .ok_or(Status::BadHandle)?
}

/// A binding at the head, reported in a second take of `PORTQ` if it is still the head (`None`: another poll took it), that take under the lock of
/// the binding's object (and its peer's), so the observed bits are its word as it is when the binding is reported (`View::with_word_q`; the order
/// of a cascade, which tells the port under the object's lock). It costs no lock the look of before did not: that look took the object's lock in a
/// take of its own, then the port's. A frame of its own (KT13).
#[inline(never)]
fn poll_report_in(
    v: &View<'_, KObj>,
    port: ObjId,
    (slot, gen, obj): (u32, u32, ObjId),
    (out, undo): (&mut Vec<PortItem>, &mut Vec<Undo>),
) -> Result<bool, Status> {
    let r = v
        .with_word_q(obj, port, |signals, q| {
            q.port
                .as_mut()
                .map(|p| poll_report(p, (slot, gen, obj), signals))
        })
        .flatten()
        .ok_or(Status::BadHandle)?;
    Ok(push_taken((out, undo), r))
}

/// A reported item and its undo into the poll's lists (their room made before any lock); false for none. A frame of its own (KT13).
#[inline(never)]
fn push_taken(
    (out, undo): (&mut Vec<PortItem>, &mut Vec<Undo>),
    r: Option<(PortItem, Undo)>,
) -> bool {
    match r {
        Some((item, u)) => {
            out.push(item);
            undo.push(u);
            true
        }
        None => false,
    }
}

/// What is at the head of a port's ready list.
enum Head {
    Empty,
    Packet(PortItem, u32),
    /// The slot, its generation and the object the binding names.
    Binding(u32, u32, ObjId),
}

/// The head looked at under `PORTQ`: a packet is unlinked and returned (its slot kept); a binding is named. A frame of its own (KT13).
#[inline(never)]
fn poll_head(p: &mut PortObj, user_ok: bool) -> Result<Head, Status> {
    if p.head == NIL {
        return Ok(Head::Empty);
    }
    let head = p.head;
    match p.slots.get(head as usize).map(|s| &s.item) {
        Some(Item::Packet(k)) => {
            if !user_ok {
                return Err(Status::BufferTooSmall);
            }
            let item = PortItem::User {
                key: k.key,
                payload: k.payload,
            };
            // (the negative control `fault-port-packet-twice`: the packet is reported and stays queued, so it is reported again)
            if !cfg!(feature = "fault-port-packet-twice") {
                p.list_remove(head);
            }
            Ok(Head::Packet(item, head))
        }
        Some(Item::Binding(b)) => Ok(Head::Binding(
            head,
            p.slots.get(head as usize).map_or(0, |s| s.gen),
            b.obj,
        )),
        _ => Err(Status::BadState), // (a free slot in the list: the audit names this)
    }
}

/// The binding in `slot` reported under `PORTQ` (as `report_binding`), if it is still the head; `None` if another poll took it meanwhile. A frame of
/// its own (KT13).
#[inline(never)]
fn poll_report(
    p: &mut PortObj,
    (slot, gen, obj): (u32, u32, ObjId),
    signals: Option<Shown>,
) -> Option<(PortItem, Undo)> {
    // (the head, and the same binding the look named: an unbind and a bind of another object landing in the slot meanwhile, with the port's lock let
    // go, would be reported with the signals of the object looked at)
    if p.head != slot || p.slots.get(slot as usize)?.gen != gen {
        return None;
    }
    let b = p.binding_mut(slot)?;
    if b.obj != obj {
        return None;
    }
    let undo = Undo::Binding {
        slot,
        gen,
        obj: b.obj,
        key: b.key,
        armed: b.armed,
        pending: b.pending,
    };
    let observed = if b.edge {
        b.pending
    } else {
        signals.map_or(0, |s| s.for_min(b.min) & b.mask)
    };
    let (key, oneshot, edge) = (b.key, b.oneshot, b.edge);
    if oneshot {
        b.armed = false;
        b.pending = 0;
        p.list_remove(slot);
    } else if edge {
        b.pending = 0;
        p.list_remove(slot);
    } else if !cfg!(feature = "fault-port-binding-starves") {
        // a level binding stays ready: behind everything that was waiting
        p.list_remove(slot);
        p.list_push(slot);
    }
    // (the negative control `fault-port-binding-starves`: a level binding stays at the head, so the bindings behind it are never reported)
    Some((PortItem::Signal { key, observed }, undo))
}

/// The poll's commit: the taken packets' slots freed (one take of `PORTQ`), their charge credited. A port destroyed since
/// was credited by its destruction. A frame of its own (KT13).
#[inline(never)]
fn poll_commit(v: &mut View<'_, KObj>, port: ObjId, undo: &[Undo], jobs: &mut dyn JobsAt) {
    // (the negative control `fault-port-packet-twice`: the reported packets stay queued, charged)
    if cfg!(feature = "fault-port-packet-twice") {
        return;
    }
    let job = v.with_slot(port, |s| s.job()).flatten();
    let freed = v
        .with_q(port, |q| {
            let p = q.port.as_mut()?;
            let mut k = 0usize;
            for u in undo {
                if let Undo::Packet(slot) = *u {
                    p.free_slot(slot);
                    p.packets = p.packets.saturating_sub(1);
                    k = k.saturating_add(1);
                }
            }
            Some(k)
        })
        .flatten()
        .unwrap_or(0);
    if freed > 0 {
        let bytes = freed.saturating_mul(PACKET_COST);
        // (the negative control `fault-port-no-credit`: the charge is not given back)
        if let Some(j) = job.filter(|_| !cfg!(feature = "fault-port-no-credit")) {
            jobs.at(|jl| jl.credit(j, Resource::IpcBytes, bytes as u64));
        }
    }
}

/// The poll's put-back, after a failed copy. A binding is put back only if its slot still holds **that** binding (the slot's generation, its object and
/// key; another thread may have unbound it, its handle closed or its object died while the poll copied with no lock, and the slot may hold another
/// binding, even of the same object and key, or nothing now: OSP4 part 3, review M2 and re-review B4). A frame of its own (KT13).
///
/// Two steps. **First, one take of `PORTQ`** (and the port settled): every packet and every binding still listed is relinked at the head of the ready
/// list in the order the poll took them, ahead of anything listed since, and each binding's state (armed, pending) is restored. One take, so a poll on
/// another hart sees all of them back or none, and in their order: the oldest first, as before the poll (a take per item, in reverse, let another poll
/// take the last item put back before the first: the re-review of #899, negative control `fault-putback-per-entry`). **Then each binding is told its
/// object's word** in a take of the object's lock with `PORTQ` under it (`View::tell_bound`, as a bind and a rearm are): a binding the report
/// unlisted (a one-shot or an edge binding) is listed again if it is ready now, **at the tail**, behind what is waiting, and a level binding whose
/// signals dropped meanwhile is unlisted, so it is not reported for them. No write is lost between the steps: one before the object's take is in the
/// word told, one after it finds the binding armed (restored in the first step) in the object's list and lists it. (A word looked at before the port's
/// take and noted in it lost a write between the look and the take: the review of #899, negative control `fault-putback-told-apart`.)
#[inline(never)]
fn poll_put_back(v: &mut View<'_, KObj>, port: ObjId, undo: &[Undo]) {
    if undo.is_empty() {
        return;
    }
    if cfg!(feature = "fault-putback-told-apart") {
        poll_put_back_apart(v, port, undo);
        return;
    }
    if cfg!(feature = "fault-putback-per-entry") {
        poll_put_back_per_entry(v, port, undo);
        return;
    }
    v.with_port_settled(port, |q| {
        let Some(p) = q.port.as_mut() else { return };
        for u in undo.iter().rev() {
            match *u {
                Undo::Packet(slot) => p.list_push_front(slot),
                Undo::Binding {
                    slot,
                    gen,
                    obj,
                    key,
                    armed,
                    pending,
                } => {
                    let Some(b) = same_binding(p, (slot, gen, obj, key)) else {
                        continue;
                    };
                    b.armed = armed;
                    b.pending |= pending;
                    if p.slots.get(slot as usize).is_some_and(|s| s.listed) {
                        p.list_remove(slot);
                        p.list_push_front(slot);
                    }
                }
            }
        }
    });
    for u in undo {
        if let Undo::Binding {
            slot,
            gen,
            obj,
            key,
            ..
        } = *u
        {
            v.tell_bound(
                (obj, port, slot),
                false,
                false,
                (
                    |q| {
                        q.port
                            .as_mut()
                            .is_some_and(|p| same_binding(p, (slot, gen, obj, key)).is_some())
                    },
                    |_| {},
                ),
            );
        }
    }
}

/// The binding in `slot` if it is still the one a poll took (the slot's generation, the object and key, not dead).
fn same_binding(
    p: &mut PortObj,
    (slot, gen, obj, key): (u32, u32, ObjId, u64),
) -> Option<&mut Binding> {
    if p.slots.get(slot as usize).is_none_or(|s| s.gen != gen) {
        return None;
    }
    p.binding_mut(slot)
        .filter(|b| b.obj == obj && b.key == key && !b.dead)
}

/// The negative control `fault-putback-per-entry`: each item put back in a take of its own, in reverse (a packet in a take of `PORTQ`, a binding
/// restored and told in a take of its object's lock), so another poll can take the last item put back before the first.
fn poll_put_back_per_entry(v: &mut View<'_, KObj>, port: ObjId, undo: &[Undo]) {
    for u in undo.iter().rev() {
        match *u {
            Undo::Packet(slot) => {
                v.with_port_settled(port, |q| {
                    if let Some(p) = q.port.as_mut() {
                        p.list_push_front(slot);
                    }
                });
            }
            Undo::Binding {
                slot,
                gen,
                obj,
                key,
                armed,
                pending,
            } => {
                v.tell_bound(
                    (obj, port, slot),
                    false,
                    false,
                    (
                        |q| {
                            let Some(b) = q
                                .port
                                .as_mut()
                                .and_then(|p| same_binding(p, (slot, gen, obj, key)))
                            else {
                                return false;
                            };
                            b.armed = armed;
                            b.pending |= pending;
                            true
                        },
                        |q| {
                            if let Some(p) = q.port.as_mut() {
                                if p.slots.get(slot as usize).is_some_and(|s| s.listed) {
                                    p.list_remove(slot);
                                    p.list_push_front(slot);
                                }
                            }
                        },
                    ),
                );
            }
        }
    }
}

/// The negative control `fault-putback-told-apart`: the words looked at first, each under its object's lock, then the restores and the notes in one
/// take of `PORTQ`.
fn poll_put_back_apart(v: &mut View<'_, KObj>, port: ObjId, undo: &[Undo]) {
    // (the bindings' objects' signals, each under its own lock, before `PORTQ`: an object's lock is never taken under a port's)
    let now: Vec<Option<Shown>> = undo
        .iter()
        .map(|u| match *u {
            Undo::Binding { obj, .. } => crate::observe::derived_shown_in(v.cells(), obj),
            Undo::Packet(_) => None,
        })
        .collect();
    v.with_port_settled(port, |q| {
        let Some(p) = q.port.as_mut() else { return };
        for (u, &now) in undo.iter().zip(now.iter()).rev() {
            match *u {
                Undo::Packet(slot) => p.list_push_front(slot),
                Undo::Binding {
                    slot,
                    gen,
                    obj,
                    key,
                    armed,
                    pending,
                } => {
                    let Some(b) = same_binding(p, (slot, gen, obj, key)) else {
                        continue;
                    };
                    b.armed = armed;
                    b.pending |= pending;
                    p.note(slot, now);
                    if p.slots.get(slot as usize).is_some_and(|s| s.listed) {
                        p.list_remove(slot);
                        p.list_push_front(slot);
                    }
                }
            }
        }
    });
}

/// What the hot reply wait of `channel_call` (the kernel's `user::hot::call_wait_reply`) does after a read of its reply took nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReplyStep {
    /// End on the full path's reply half (`waits::call_reply`, which waits with its back-off and reports as the full call does).
    Cold,
    /// Nothing there yet and the wait is registered: look at the deadline, register again and sleep.
    Again,
    /// The read's error is the call's answer.
    Report,
}

/// [`ReplyStep`] for read error `e` (`fallback`: the read asked for the full path), `registered`: whether the read followed a sleep on a registration
/// (false: the registration said the reply was there, or the peer gone). A read that finds nothing after a registration that said "met" means another
/// read holds the only reply while the peer is closed: looking again at once would spin with no window to the deadline (OSP4 part 3, review M1), so
/// it goes cold.
pub fn reply_step(e: &HotError, fallback: bool, registered: bool) -> ReplyStep {
    match e {
        _ if fallback => ReplyStep::Cold,
        HotError::Status(Status::ShouldWait) if !registered => ReplyStep::Cold,
        HotError::Status(Status::ShouldWait) => ReplyStep::Again,
        HotError::Full(_) => ReplyStep::Cold,
        // (a copy the caller can mend: the full path keeps the call parked with the reply, CALL3)
        HotError::TooSmall { .. }
        | HotError::Status(Status::InvalidArgs | Status::Quota | Status::NoMemory) => {
            ReplyStep::Cold
        }
        _ => ReplyStep::Report,
    }
}

/// A wait's registration (`object_wait`, `port_wait`'s `Poller`, a call's `Call`): record `rec` (`Registry::obs_rec_of`) waits for `kind` on the
/// object `h` names in `table`, through that handle, the predicate looked at under the object's lock in the take that appends it (PK1:
/// `View::register`). `Ok(true)`: registered, sleep; `Ok(false)`: the predicate holds or the object went, look again. BAD_HANDLE for a handle that
/// names nothing; ACCESS_DENIED for an `object_wait` or a poller through a handle without WAIT; `Full(NotObserving)`, and `Full(CallRoom)` for a call
/// whose end's map has no room made.
pub fn wait_register(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    rec: u32,
    kind: ObsKind,
) -> Result<bool, HotError> {
    wait_register_at(v, table, h, rec, kind).map(|(r, _)| r)
}

/// [`wait_register`], with the object the registration was made on: what the handle named at the one look the registration made (a second look could,
/// after a close and a reuse of the handle, name another object: OSP4 part 3, review n6).
pub fn wait_register_at(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    rec: u32,
    kind: ObsKind,
) -> Result<(bool, ObjId), HotError> {
    if !v.observing() {
        return Err(HotError::Full(Full::NotObserving));
    }
    let entry = table.get(h)?;
    // (the right the call checked at its start, checked again at this look: the handle may have been replaced meanwhile, review n6)
    if matches!(
        kind,
        ObsKind::Mask(_) | ObsKind::Count(..) | ObsKind::Poller(_)
    ) && !entry.rights.contains(Rights::WAIT)
    {
        return Err(Status::AccessDenied.into());
    }
    let via = Via {
        table: table.id(),
        handle: h.0,
    };
    let r = v.register(rec, entry.obj, kind, via).map_err(|e| match e {
        Refused::Full => HotError::Full(Full::CallRoom),
        Refused::NoMem => HotError::Full(Full::NotObserving),
    })?;
    Ok((r, entry.obj))
}

/// A `port_wait`'s registration (IPF2): record `rec` is filed at the port `h` names under the priority `priority` reads
/// ([`View::port_waiter_register`]; the caller delivers the answer's wakes before it sleeps, the rule may have woken another waiter or `rec` itself).
/// The right is checked at this look, as [`wait_register_at`]. `false`: `h` names no port.
pub fn port_wait_register(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    rec: u32,
    priority: impl FnOnce() -> u8,
) -> Result<bool, HotError> {
    if !v.observing() {
        return Err(HotError::Full(Full::NotObserving));
    }
    let entry = table.get(h)?;
    if !entry.rights.contains(Rights::WAIT) {
        return Err(Status::AccessDenied.into());
    }
    let via = Via {
        table: table.id(),
        handle: h.0,
    };
    v.port_waiter_register(rec, entry.obj, via, priority)
        .map_err(|_| HotError::Full(Full::NotObserving))
}

// --- OSP5: creation and the last close with no `OBJ0` ---

/// What a hot creation makes **before any lock** (OSP5): the vacant slots of its objects (taken from the store, whose growth takes `SlotGrow` and
/// allocates: never under `HT`), and what a kind's body needs allocated (a channel's two first queues, a port's slab). Handed to the creation under the
/// caller's `HT`; what it did not use goes back to the store when the room is dropped (slots never published: straight to the free list).
pub struct CreateRoom<'a> {
    cells: &'a dyn SlotCells<KObj>,
    slots: [Option<u32>; 2],
    queues: [Option<Inbox>; 2],
    port: Option<crate::fbox::FBox<PortObj>>,
}

impl<'a> CreateRoom<'a> {
    /// `n` (at most two) vacant slots of `shared`'s store (NO_MEMORY: the store could not grow), then what `fill` adds. The room is built here only
    /// (KT13: the constructors return this call's result, no frame holds a second room).
    fn with_slots(
        shared: &'a crate::object::Shared<KObj>,
        n: usize,
        fill: fn(&mut Self) -> Result<(), Status>,
    ) -> Result<Self, Status> {
        let mut room = CreateRoom {
            cells: shared.cells(),
            slots: [None, None],
            queues: [None, None],
            port: None,
        };
        match room.take_slots(n).and_then(|()| fill(&mut room)) {
            Ok(()) => Ok(room),
            // (the slots taken go back with the room's drop)
            Err(e) => Err(e),
        }
    }

    /// `n` (at most two) vacant slots into the room (NO_MEMORY: the store could not grow).
    fn take_slots(&mut self, n: usize) -> Result<(), Status> {
        for s in self.slots.iter_mut().take(n) {
            *s = Some(self.cells.take_free().ok_or(Status::NoMemory)?);
        }
        Ok(())
    }

    /// The room of one object with nothing more (an event, a timer, a VMO's object).
    pub fn one(shared: &'a crate::object::Shared<KObj>) -> Result<Self, Status> {
        Self::with_slots(shared, 1, |_| Ok(()))
    }

    /// The room of a channel: two slots and the ends' empty queues (`first_queue`: no block of the maps until the end's first message, KLIM15).
    pub fn channel(shared: &'a crate::object::Shared<KObj>) -> Result<Self, Status> {
        Self::with_slots(shared, 2, Self::fill_queues)
    }

    /// The ends' first queues into the room. A frame of its own (KT13).
    #[inline(never)]
    fn fill_queues(&mut self) -> Result<(), Status> {
        let a = first_queue()?;
        let b = first_queue()?;
        self.queues = [Some(a), Some(b)];
        Ok(())
    }

    /// The room of a port with concurrency limit `limit` (0: none; [`super::port_limit_of`]): a slot and its slab, with room for `PORT_FIRST` slots
    /// (a hot `port_queue` fills them with no allocation under `PORTQ`).
    pub fn port(shared: &'a crate::object::Shared<KObj>, limit: u32) -> Result<Self, Status> {
        let mut room = Self::with_slots(shared, 1, Self::fill_port)?;
        if let Some(p) = room.port.as_mut() {
            p.limit = limit;
        }
        Ok(room)
    }

    /// The port's slab into the room. A frame of its own (KT13).
    #[inline(never)]
    fn fill_port(&mut self) -> Result<(), Status> {
        let mut port = PortObj::try_new(0)?;
        port.slots
            .try_reserve(PORT_FIRST)
            .map_err(|_| Status::NoMemory)?;
        self.port = Some(port);
        Ok(())
    }

    /// Has the room `n` slots?
    fn has(&self, n: usize) -> bool {
        self.slots.iter().filter(|s| s.is_some()).count() >= n
    }

    /// The next slot (`None`: the room has none left: a caller's mistake, checked by [`CreateRoom::has`] before anything changed).
    fn take_slot(&mut self) -> Option<u32> {
        self.slots.iter_mut().find_map(Option::take)
    }
}

impl Drop for CreateRoom<'_> {
    fn drop(&mut self) {
        for s in self.slots.iter_mut() {
            if let Some(i) = s.take() {
                // (never published: no reader can hold it)
                self.cells.give_free(i);
            }
        }
    }
}

/// The payer of a creating call (`ipc::payer_of`'s order, OSP5), resolved **under the caller's `HT`** (`table` is the locked table) and **held**:
/// `value` 0 is the caller's own job `own`; any other value must be a job handle with MANAGE (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, in that order,
/// the call's answer). Then, in one reach of the ledger (no lock since LGS3, after `HT`), the job's creation policy admits `kind` (`Jobs::admit`; `Ok(None)` on a
/// refusal: the full path answers in its order) and **a use of the job is taken** (`Jobs::retain`), which the caller gives back with
/// [`payer_give`] on every path once the creation is made or refused.
///
/// Why held: a `JobId` is a slot of the ledger that is reused once the job's record is freed. The handle is found under `HT`, so no close of it can
/// run meanwhile and its object (which holds a use of the job) is alive at the retain; after it, the record lives until `payer_give` whatever
/// happens to the job's handles, so the charge made later (after `HT` was let go, or in a VMO's memory session before it) reaches the job the
/// handle named and never a job made later in the same slot (review of OSP5, finding 1).
pub fn payer_take(
    cells: &dyn SlotCells<KObj>,
    table: &HandleTable,
    (own, value, kind): (JobId, u64, u64),
    jobs: &mut dyn JobsAt,
) -> Result<Option<Payer>, Status> {
    let job = if value == 0 {
        own
    } else {
        let (_, r) = resolve_in(
            cells,
            table,
            Handle(value),
            Some(abi::info::kind::JOB),
            Rights::MANAGE,
            |o, _| match o {
                KObj::Job(j) => Ok(j.id),
                _ => Err(Status::WrongType),
            },
        )?;
        r?
    };
    Ok(jobs.at(|j| {
        let p = j.admit(job, kind).ok()?;
        #[cfg(not(feature = "fault-hot-payer-unheld"))]
        j.retain(job);
        Some(p)
    }))
}

/// The use of the job [`payer_take`] took, given back (one reach of the ledger, with no lock needed): the job's record is freed here
/// if every other holder let it go meanwhile (its last handle closed and nothing charged to it).
pub fn payer_give(jobs: &mut dyn JobsAt, payer: Payer) {
    #[cfg(not(feature = "fault-hot-payer-unheld"))]
    jobs.at(|j| j.release(payer.job()));
    #[cfg(feature = "fault-hot-payer-unheld")]
    let _ = (jobs, payer);
}

/// The admission of a hot creation of `n` objects of `kind` (each holding `extra` record bytes) charged to `payer` (OSP5), under the caller's `HT` and
/// in its epoch section, with the full path's checks: each refusal is [`HotError::Full`] with nothing changed (the full path settles what is owed and
/// answers in its order, and a refusal for room there waits for a pass), in this order: no ledger bound to the registry (`Unbound`, LGS3); a collector trigger due
/// (`Collect`: the threshold or the overdue mark, which the full path's creation asks for); the payer's kinds (ACCESS_DENIED, a kernel bug, as
/// `Quota::objects_with`); the table's room, made (`Refused`); the live count admitted under the cap and the lists' room (`Shared::admit_live`,
/// `Refused`); the policy and the charge, in one take of the ledger (`Refused`); the koids (`Refused`). The first koid. A frame of its own (KT13).
#[inline(never)]
fn create_admit(
    v: &View<'_, KObj>,
    table: &mut HandleTable,
    (payer, kind, extra): (Payer, u64, u64),
    n: usize,
    jobs: &mut dyn JobsAt,
) -> Result<u64, HotError> {
    let shared = v.shared();
    if !shared.ledger_bound() {
        return Err(HotError::Full(Full::Unbound));
    }
    if shared.trigger_due(n) {
        return Err(HotError::Full(Full::Collect));
    }
    payer_covers(payer, kind)?;
    if table.room() < n || table.reserve(n).is_err() {
        return Err(HotError::Full(Full::Refused));
    }
    if !shared.admit_live(n) {
        return Err(HotError::Full(Full::Refused));
    }
    let job = payer.job();
    let charged = jobs.at(|j| {
        j.policy(job, payer.kinds())
            .map_err(|e| e.status())
            .and_then(|()| charge_objects(j, job, n as u64, extra))
    });
    if charged.is_err() {
        shared.unadmit(n);
        return Err(HotError::Full(Full::Refused));
    }
    let Some(koid) = shared.take_koids(n) else {
        jobs.at(|j| uncharge_objects(j, job, n as u64, extra));
        shared.unadmit(n);
        return Err(HotError::Full(Full::Refused));
    };
    Ok(koid)
}

/// `channel_create(job)` with no `OBJ0` (OSP5): the two ends made in the room's slots (with its queues), charged to `payer` (admitted by the caller,
/// `Jobs::admit`), joined and their words settled in one take of the pair's locks, and their handles inserted, all in the caller's `HT` and one epoch
/// section (SW1: an object is made and its handle inserted in the same pin, so a sweep's start, which waits out pins, finds it in the table). The
/// refusals are [`create_admit`]'s.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was made by `create_admit` under the caller's `HT`
pub fn channel_create(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<(Handle, Handle), HotError> {
    if !room.has(2) || room.queues.iter().any(Option::is_none) {
        return Err(HotError::Full(Full::Refused));
    }
    let koid = create_admit(
        v,
        table,
        (payer, abi::deny::CHANNEL, super::CHANNEL_RECORD_BYTES),
        2,
        jobs,
    )?;
    let job = Some(payer.job());
    let a = place_made(v.shared(), room, job, koid, |r| {
        r.queues
            .first_mut()
            .and_then(Option::take)
            .map(channel_body)
    });
    let b = place_made(v.shared(), room, job, koid.saturating_add(1), |r| {
        r.queues.get_mut(1).and_then(Option::take).map(channel_body)
    });
    v.shared().set_peer_hints(a, b);
    // (the two ends joined and their words settled in one take)
    v.with_pair_settled(a, Some(b), |_, x, y| {
        if let (Some(KObj::Channel(x)), Some(KObj::Channel(y))) =
            (x.obj.as_mut(), y.and_then(|y| y.obj.as_mut()))
        {
            x.peer = Some(b);
            y.peer = Some(a);
        }
        Settled {
            out: (),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    });
    let ha = table.insert(v, a, Rights::CHANNEL).expect("room was made");
    let hb = table.insert(v, b, Rights::CHANNEL).expect("room was made");
    Ok((ha, hb))
}

/// The body `make` takes from the room (`None`: a caller's mistake, checked before anything changed) placed in the room's next slot as `koid`,
/// charged to `job`. A frame of its own (KT13: a body is large).
#[inline(never)]
#[allow(clippy::expect_used)] // INVARIANT: the callers checked the room's slots and what `make` takes from it before the admission
fn place_made(
    shared: &crate::object::Shared<KObj>,
    room: &mut CreateRoom<'_>,
    job: Option<JobId>,
    koid: u64,
    make: impl FnOnce(&mut CreateRoom<'_>) -> Option<KObj>,
) -> ObjId {
    let body = make(room).expect("checked by the caller");
    let slot = room.take_slot().expect("checked by the caller");
    shared.place_new(slot, body, job, koid)
}

/// One object made in the room's slot with the body `make` builds, charged to `payer` for `kind` (with `extra` record bytes), and its handle with
/// `rights` (`event_create`, `vmo_object_create`, `port_create`, `timer_create`; [`channel_create`]'s rules). `then` runs on the new object before its
/// handle is inserted.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was made by `create_admit` under the caller's `HT`
fn create_one(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    (payer, kind, extra): (Payer, u64, u64),
    jobs: &mut dyn JobsAt,
    (make, rights): (impl FnOnce(&mut CreateRoom<'_>) -> Option<KObj>, Rights),
    then: impl FnOnce(&View<'_, KObj>, ObjId),
) -> Result<Handle, HotError> {
    if !room.has(1) {
        return Err(HotError::Full(Full::Refused));
    }
    let koid = create_admit(v, table, (payer, kind, extra), 1, jobs)?;
    let id = place_made(v.shared(), room, Some(payer.job()), koid, make);
    then(v, id);
    Ok(table.insert(v, id, rights).expect("room was made"))
}

/// `event_create(job)` with no `OBJ0` (OSP5; [`channel_create`]'s rules).
pub fn event_create(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<Handle, HotError> {
    create_one(
        v,
        table,
        room,
        (payer, abi::deny::EVENT, 0),
        jobs,
        (|_| Some(KObj::Event(Event { signals: 0 })), Rights::EVENT),
        |_, _| {},
    )
}

/// The object of a new VMO `id` (its store half made by the caller, `ksys::vmo_create_store`) and the caller's handle with `rights`, with no `OBJ0`
/// (OSP5; [`channel_create`]'s rules). On `Err` the caller releases the VMO.
pub fn vmo_object_create(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    (id, rights): (crate::aspace::VmoRef, Rights),
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<Handle, HotError> {
    vmo_object_create_flags(v, table, room, (id, 0, rights), payer, jobs)
}

/// [`vmo_object_create`] for a VMO object with flags (`ipc::vmo_obj`).
pub fn vmo_object_create_flags(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    (id, flags, rights): (crate::aspace::VmoRef, u8, Rights),
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<Handle, HotError> {
    create_one(
        v,
        table,
        room,
        (payer, abi::deny::VMO, crate::job::VMO_RECORD_BYTES),
        jobs,
        (move |_| Some(KObj::Vmo(id, flags)), rights),
        |_, _| {},
    )
}

/// `resource_swap`'s object (the swap resource) and the caller's handle (`Rights::RESOURCE`), with no `OBJ0` (OMM3; [`channel_create`]'s rules). Its kind is
/// in no creation policy (the payer is unpoliced: T329).
pub fn swap_object_create(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<Handle, HotError> {
    create_one(
        v,
        table,
        room,
        (payer, NO_KIND, 0),
        jobs,
        (|_| Some(KObj::Swap), Rights::RESOURCE),
        |_, _| {},
    )
}

/// `pager_create`'s pager object (OMM3), which keeps the kernel's end `end` of its request channel (`end_obj` its object) and is listed under `job`, and the
/// caller's handle with `rights`, with no `OBJ0` ([`channel_create`]'s rules): the object's own id is put in its body (`PagerObj::own`) before its handle is
/// inserted. The object's id too.
pub fn pager_object_create(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    ((id, end, end_obj, job), rights): ((u64, Handle, ObjId, JobId), Rights),
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<(Handle, ObjId), HotError> {
    let mut made = ObjId::NONE;
    let h = create_one(
        v,
        table,
        room,
        (payer, abi::deny::PAGER, 0),
        jobs,
        (
            move |_| Some(KObj::Pager(PagerObj::new(id, end, end_obj, job))),
            rights,
        ),
        |v, o| {
            made = o;
            v.with_obj(o, |k| {
                if let KObj::Pager(p) = k {
                    p.own = Some(o);
                }
            });
        },
    )?;
    Ok((h, made))
}

/// `iodomain_create`'s object and the caller's handle, with no `OBJ0` (ODV3; [`channel_create`]'s rules): the body names store domain `domain`, paid for by `job` (a use of
/// whose record the object takes now, before it exists, and gives back with its cleanup: on `Err` it goes back here). The object's id too.
pub fn iodomain_create(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    (domain, job): (u64, JobId),
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<(Handle, ObjId), HotError> {
    jobs.at(|j| j.retain(job));
    let mut made = None;
    let r = create_one(
        v,
        table,
        room,
        (payer, abi::deny::DEVICE_DOMAIN, 0),
        jobs,
        (
            move |_| {
                Some(KObj::IoDomain(IoDomainObj {
                    domain,
                    job,
                    fault: false,
                    fault_seq: 0,
                    destroyed: false,
                    terminated: false,
                }))
            },
            Rights::IODOMAIN,
        ),
        |_, id| made = Some(id),
    );
    finish_irq_made(r, made, || jobs.at(|j| j.release(job)))
}

/// `interrupt_create`'s object for wired source `irq` and the caller's handle, with no `OBJ0` (ODV3; [`channel_create`]'s rules). The object's id too.
pub fn interrupt_create(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    irq: u32,
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<(Handle, ObjId), HotError> {
    interrupt_made(v, table, room, (irq, None), payer, jobs)
}

/// The interrupt object of a vector route `vr` and the caller's handle (`Rights::INTERRUPT`: wait and acknowledge), with no `OBJ0` and no `AIA` (ODV3; [`channel_create`]'s
/// rules). The object's id too.
pub fn vector_create(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    vr: VectorRef,
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<(Handle, ObjId), HotError> {
    interrupt_made(v, table, room, (0, Some(vr)), payer, jobs)
}

/// [`interrupt_create`] and [`vector_create`]: one interrupt object, wired (`vector` none) or a vector's.
fn interrupt_made(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    (irq, vector): (u32, Option<VectorRef>),
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<(Handle, ObjId), HotError> {
    let mut made = None;
    let r = create_one(
        v,
        table,
        room,
        (payer, abi::deny::INTERRUPT, 0),
        jobs,
        (
            move |_| {
                Some(KObj::Interrupt(IrqObj {
                    irq,
                    fired: false,
                    claims: 0,
                    vector,
                }))
            },
            Rights::INTERRUPT,
        ),
        |_, id| made = Some(id),
    );
    finish_irq_made(r, made, || {})
}

/// The handle and the id of what `create_one` made (`then` recorded the id before the handle was inserted); `undo` runs on `Err`.
#[allow(clippy::expect_used)] // INVARIANT: `create_one` runs `then` before it inserts the handle it answers
fn finish_irq_made(
    r: Result<Handle, HotError>,
    made: Option<ObjId>,
    undo: impl FnOnce(),
) -> Result<(Handle, ObjId), HotError> {
    match r {
        Ok(h) => Ok((h, made.expect("then ran"))),
        Err(e) => {
            undo();
            Err(e)
        }
    }
}

/// `port_create(job, flags, limit)` with no `OBJ0` (OSP5; [`channel_create`]'s rules; the limit is in the room, [`CreateRoom::port`]): the room's slab becomes the port's state under its second lock. The answers'
/// room to name it is counted first (`ObsCounters::port_made`: `Full(Refused)` when the registry's answers have none, which the full path makes).
pub fn port_create(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<Handle, HotError> {
    if room.port.is_none() || !room.has(1) {
        return Err(HotError::Full(Full::Refused));
    }
    if !v.shared().obs_counters().port_made() {
        return Err(HotError::Full(Full::Refused));
    }
    let mut port = room.port.take();
    let r = create_one(
        v,
        table,
        room,
        (payer, abi::deny::PORT, port_record_bytes()),
        jobs,
        (
            |_| Some(KObj::Port(crate::name::DisplayName::EMPTY)),
            Rights::PORT,
        ),
        |v, id| open_port(v, id, &mut port),
    );
    if r.is_err() {
        v.shared().obs_counters().port_gone();
    }
    r
}

/// A new port's state under its second lock, stamped as this port's (whatever the slot's last port left there is dropped, OSP4 review finding 3),
/// with the room's slab. A frame of its own (KT13).
#[inline(never)]
fn open_port(v: &View<'_, KObj>, id: ObjId, port: &mut Option<crate::fbox::FBox<PortObj>>) {
    v.shared()
        .port_gate_reset(id, port.as_ref().map_or(0, |p| p.limit));
    v.shared().q_open(
        id,
        PortQ {
            port: port.take(),
            ..PortQ::default()
        },
    );
}

/// `timer_set(timer, ptr, size)` on the monotonic clock with no `OBJ0` (OSP7): the record was read and checked by the caller (its errors are the full
/// path's, which the caller falls back to), `spec.clock` is `CLOCK_MONOTONIC` and the subject 0. The handle's errors are the call's (they come first in
/// the full path too). `Full(Refused)`: the timer is on a CPU clock now (leaving the CPU list is the full path's), nothing changed.
pub fn timer_set(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    env: &crate::timer::Env,
    spec: crate::timer::Spec,
) -> Result<(), HotError> {
    match timer_set_mono_view(v, table, h, env, spec)? {
        Some(_) => Ok(()),
        None => Err(HotError::Full(Full::Refused)),
    }
}

/// `timer_create(job)` with no `OBJ0` (OSP5, OF1; [`channel_create`]'s rules): homed on `env.hart` with `env.slack`, charged its record's bytes
/// (`timer::record_bytes`), and entered in its hart's queue (`OBJ`, then that hart's `TIMERQ`). The caller made the room in every hart's queue
/// **before any lock** (`TimerSet::reserve` on the view's timers) and gives it back on `Err` (`TimerSet::unreserve`). `Full(Refused)` when the view
/// has no queues.
pub fn timer_create(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    room: &mut CreateRoom<'_>,
    env: &crate::timer::Env,
    payer: Payer,
    jobs: &mut dyn JobsAt,
) -> Result<Handle, HotError> {
    let Some(qs) = v.timers().queues() else {
        return Err(HotError::Full(Full::Refused));
    };
    create_one(
        v,
        table,
        room,
        (payer, abi::deny::TIMER, crate::timer::record_bytes()),
        jobs,
        (
            |_| {
                Some(KObj::Timer(TimerObj {
                    timer: crate::timer::Timer::new(env.hart, env.slack),
                    name: crate::name::DisplayName::EMPTY,
                }))
            },
            Rights::TIMER,
        ),
        |v, id| {
            crate::object::with_obj_in(v.cells(), id, |o| {
                if let KObj::Timer(t) = o {
                    t.timer.enter(qs, id);
                }
            });
        },
    )
}

/// What a hot close leaves to its caller (OSP5), to act on **after its locks**: the credit of a destroyed charged object (applied at once,
/// `ipc::apply_credit`: the ledger is taken after `OBJ`, and it is never left owed), a destroyed VMO's store id (its reference released,
/// `vmofam::release_vmo`, as the graveyard's cleanup does), and the destroyed body itself, dropped with this (a queue's messages, a port's slab:
/// freeing is not done under a lock).
#[derive(Default)]
pub struct Closed {
    pub credit: Option<(JobId, usize, u64)>,
    pub vmo: Option<(crate::aspace::VmoRef, u8, ObjId)>,
    gone: Option<crate::object::Destroyed<KObj>>,
}

impl Closed {
    /// Was an object destroyed?
    pub fn destroyed(&self) -> bool {
        self.gone.is_some()
    }
}

/// May a creation or a close run with no `OBJ0` at memory-pressure level `level` (memd's, the kernel's `ledger::PRESSURE`)? Only at NORMAL. At LOW
/// or CRITICAL the full path's section runs the pressure trigger of the collector (SFU7, OD306, `Registry::on_pressure`: a pass asked for when garbage
/// may exist, the collector lifted at CRITICAL), for a creation and for a close alike (a close is an event that can make garbage, and the trigger is
/// whatever the call), and these paths have no `&mut Registry` to ask with: the kernel's `create_hot` and `close_hot` ask this first and hand the
/// call to the full path, before anything changed, when it says no.
pub fn pressure_allows(level: crate::pressure::Level) -> bool {
    level == crate::pressure::Level::Normal
}

/// `handle_close(h)` with no `OBJ0` (OSP5), under the caller's `HT` and in its epoch section: the handle out of the table (BAD_HANDLE, nothing changed,
/// for one it does not hold) and its removal told (the observers registered through it woken; its bindings noted in the answer when the object has any,
/// for the full path to end, `Answer::gone`), then its reference dropped (`object::release_hot`): a count that stays above zero, or the object
/// destroyed here when it is a kind and a state that need nothing of the full path. **The cold cases** hand the reference to the full path in the
/// same call (`Answer::release`, released on the full path by the kernel's `finish_full` before the call returns, bounded as `close_bounded` is, then the
/// reap of closed job channels): an object that holds references (a channel end with queued handles: their release is a cascade the full path pays in
/// slices, T206), one watched for its peer's close or whose peer is (KSC4: the log of watches is the registry's, and the reap of job exception
/// channels reads it), a timer on a CPU clock (the CPU list is the registry's), and every other kind (a process, a job, a thread, an interrupt, a
/// domain, an exception, a pager, a resource: their going is the owner's work, the graveyard's, a kill or a tracked list).
///
/// What the close leaves is written to `out` (the caller's, `Closed::default()`: KT13, a body is large).
pub fn close(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    h: Handle,
    out: &mut Closed,
) -> Result<(), HotError> {
    let entry = table.close_entry(v, h)?;
    match crate::object::release_hot(v, entry.obj, &mut out.gone) {
        crate::object::HotRelease::Dropped => {}
        crate::object::HotRelease::Cold => v.answer().push_release(entry.obj),
        crate::object::HotRelease::Destroyed => {
            if let Some(d) = out.gone.as_ref() {
                out.credit = d.credit;
                out.vmo = match d.body {
                    KObj::Vmo(id, f) | KObj::File(id, f) => Some((id, f, d.id)),
                    _ => None,
                };
            }
        }
    }
    Ok(())
}
