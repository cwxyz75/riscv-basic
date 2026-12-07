//! The hot calls with no `&mut Registry` (OSP4 part 3; SCHED-SMP-SPEC amendment of 2026-12-04 (b)): `channel_write`, `channel_call`'s request and
//! its wait, `channel_read` (and by transaction id), the socket calls, `event_signal`, `port_queue`, `port_wait`'s poll and the registration of a
//! wait, each over a [`View`]: the slot cells (each slot under its own lock, `OBJ`; a port's queue under `PORTQ`), the registry's shared part, and an
//! answer of the caller's ([`crate::observe::Answer`], fitted before any lock). The caller holds its handle table (`HT`) and passes the ledger
//! (`JobsAt`, taken a charge at a time, `JOBS` after `OBJ`).
//!
//! **One implementation.** The `&mut Kobjs` entry points of `kcore::ipc` run the same code over the registry's own view (`Registry::view`): a write
//! (`channel_write_from` → `enqueue_staged`), `event_signal`, `socket_write_in`, `socket_shutdown`, `socket_commit`, `port_queue_in` and `channel_read_in` / `channel_read_txid_in` (`read_now`). The kernel's deferred read (`channel_claim` /
//! `channel_commit_with`) and `port_poll_many_in` still run their own code, under `OBJ0`. The registry's
//! view may allocate under a lock (it is the full path, under `OBJ0`) and applies the credits first (`settle`), so it never needs the full path.
//!
//! **No allocation and no user copy under an object lock (K6).** Bytes come in staged (a `Vec` the caller allocated and filled before any lock) and are
//! moved into the message or the socket's buffer; a read moves the message's bytes and handle entries out under the end's lock and the caller copies
//! them after; a port poll unlinks what it takes under `PORTQ`, the caller copies, and the poll commits or puts everything back. What would need an
//! allocation under a lock (a queue, a call map, a socket buffer or a port's slab full to its capacity) answers [`HotError::Full`] before anything
//! changed, and the kernel runs the call on the full path, which makes the room.
//!
//! **No hot call destroys an object.** References only move: a write moves the sender's handles into the message (detach, queue, finish: the slot is
//! freed, the reference goes with the message), a read moves them from the message into the reader's table, a refused write restores them, a failed
//! read's copy puts them back. The one place a reference could be left over (a failed copy whose channel end was destroyed meanwhile, so the message
//! is gone) does not release it here: it is put in the answer (`Answer::release`) for the full path to release, as the removed handles whose bindings
//! must end are (`Answer::gone`). The credits of destroyed objects (`Registry::credits`) are only applied by the full path: a hot call that a job's
//! quota refuses while credits are owed answers `Full(CreditsOwed)`.
//!
//! **The full-path cases** ([`Full`]): `NotObserving` (a registration with the registry not observing), `QueueRoom` (a channel end's queue full to its
//! capacity), `CallRoom` (a channel end's call map with no room made for a call's entry), `SocketRoom` (a socket buffer that holds bytes and has no room
//! for the write's), `PortRoom` (a port's slab full to its capacity), `Prune` (a port with bindings of destroyed objects to prune) and `CreditsOwed`.
//! Each is answered before the call changed anything; each is cured by one run of the full path.

use super::*;
use crate::observe::{ObsKind, Refused, Via};

/// What a staged write brings: room for its `n` handle entries and their objects (allocated before any lock), and the bytes. A frame of its own (KT13).
#[inline(never)]
fn stage_handles(data: Vec<u8>, n: usize) -> Result<StagedMsg, Status> {
    let mut entries: Vec<Entry> = Vec::new();
    entries.try_reserve_exact(n).map_err(|_| Status::NoMemory)?;
    let mut gone: Vec<ObjId> = Vec::new();
    gone.try_reserve_exact(n).map_err(|_| Status::NoMemory)?;
    Ok((data, entries, gone))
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
    caller: Option<(u64, u64)>,
) -> Result<(), HotError> {
    let route = channel_write_checks(v.cells(), &*table, ch, &data, handles)?;
    match stage_handles(data, handles.len()) {
        Ok(staged) => enqueue_staged(v, table, &route, staged, handles, jobs, caller),
        Err(st) => Err(st.into()),
    }
}

/// `channel_call`'s request (L22: it carries `caller`, the thread and its call number) and the caller's wait for the reply with `txid`, by its wait
/// record `rec` (`Registry::obs_rec_of`): the request is queued and the `Call` registered on the caller's own end **in one take** of the pair's locks,
/// so the reply, which can only follow the request, finds it (PK1). An earlier registration of the record's goes first. Whether the wait was registered
/// (false: a reply with `txid` was already queued and counted; the caller reads it). The errors are the write's, then `Full`.
#[allow(clippy::too_many_arguments)] // (a write's arguments, and the call's two)
pub fn channel_call(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    ch: Handle,
    data: Vec<u8>,
    handles: &[Handle],
    jobs: &mut dyn JobsAt,
    caller: (u64, u64),
    (rec, txid): (u32, u32),
) -> Result<bool, HotError> {
    if !v.observing() {
        return Err(HotError::Full(Full::NotObserving));
    }
    let route = channel_write_checks(v.cells(), &*table, ch, &data, handles)?;
    call_enqueue(
        v,
        table,
        (ch, &route, data, handles),
        jobs,
        caller,
        (rec, txid),
    )
}

/// `channel_call`'s queueing: the record's earlier registration forgotten, the `Call` handed to the enqueue's take through the answer
/// (`Answer::call`), the request queued. Whether the `Call` was registered. A frame of its own (KT13).
#[inline(never)]
fn call_enqueue(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    (ch, route, data, handles): (Handle, &PairTo, Vec<u8>, &[Handle]),
    jobs: &mut dyn JobsAt,
    caller: (u64, u64),
    (rec, txid): (u32, u32),
) -> Result<bool, HotError> {
    let staged = stage_handles(data, handles.len())?;
    v.forget(rec);
    let via = Via {
        table: Lookup::id(&*table),
        handle: ch.0,
    };
    v.answer().call = Some((rec, txid, via));
    v.answer().call_registered = false;
    let r = enqueue_staged(v, table, route, staged, handles, jobs, Some(caller));
    v.answer().call = None;
    r.map(|()| v.answer().call_registered)
}

/// What a hot read took out of a message, under the end's lock.
struct Took {
    serial: u64,
    peer: Option<ObjId>,
    data: Vec<u8>,
    list: Vec<Entry>,
    txid: Option<u32>,
    lent: Option<(u64, u64)>,
}

/// `channel_read` / `channel_read_txid` (`txid`): the oldest message (or the oldest whose first four bytes are `txid`) is taken out of the queue's
/// reach under the end's lock (its bytes and handle entries moved out, the message marked held: every other read skips it), its handles inserted into
/// `table` **after** the lock is let go (`HT` is never taken under `OBJ`), then `copy` (the caller's copy of the bytes and the handle numbers to user
/// memory, with no lock of the registry held) runs. A copy that succeeds commits: the message leaves the queue in one take of the pair's locks, its
/// charge is credited, the pair settled, and, if it was a `channel_call` request, `donate` runs **under the channel's lock** with the caller's thread
/// and call number (DC1: the kernel makes the donation edge there, `PI` after `OBJ`). A copy that fails puts everything back (the handles out of the
/// table, the bytes and entries into the message) and answers its error; if the end was destroyed meanwhile the references go to the answer
/// (`Answer::release`) for the full path. The errors before the copy are `ipc::channel_read_in`'s (with `TooSmall` for BUFFER_TOO_SMALL and its sizes).
#[allow(clippy::too_many_arguments)]
pub fn channel_read(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    ch: Handle,
    txid: Option<u32>,
    (max_bytes, max_handles): (usize, usize),
    jobs: &mut dyn JobsAt,
    copy: impl FnOnce(&[u8], &[Handle]) -> Result<(), Status>,
    donate: &mut dyn FnMut((u64, u64)),
) -> Result<Received, HotError> {
    // (matches, not `?`: the frame keeps one copy of what each step hands on, KT13)
    match read_prepare(v.cells(), table, ch, max_handles) {
        Ok((me, room, handles)) => read_rest(
            v,
            table,
            (me, room, handles),
            (txid, max_bytes, max_handles),
            jobs,
            copy,
            donate,
        ),
        Err(e) => Err(e),
    }
}

/// `channel_read` from the take on: the take under the end's lock, the handles into the table after it, then the copy and the commit or the
/// put-back. A frame of its own (KT13).
#[inline(never)]
fn read_rest(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    (me, room, mut handles): (ObjId, usize, Vec<Handle>),
    (txid, max_bytes, max_handles): (Option<u32>, usize, usize),
    jobs: &mut dyn JobsAt,
    copy: impl FnOnce(&[u8], &[Handle]) -> Result<(), Status>,
    donate: &mut dyn FnMut((u64, u64)),
) -> Result<Received, HotError> {
    match read_take(v, me, txid, (max_bytes, max_handles), room) {
        Ok(t) => {
            read_insert(v, table, &t.list, &mut handles);
            read_finish(v, table, me, t, handles, jobs, copy, donate)
        }
        Err(e) => Err(e),
    }
}

/// `channel_read`'s look-up and the room for the handles, in the table and in the list of their numbers, before any object lock: the end, the room,
/// the list. A frame of its own (KT13).
#[inline(never)]
fn read_prepare(
    cells: &dyn SlotCells<KObj>,
    table: &mut HandleTable,
    ch: Handle,
    max_handles: usize,
) -> Result<(ObjId, usize, Vec<Handle>), HotError> {
    let me = resolve_in(
        cells,
        &*table,
        ch,
        Some(abi::info::kind::CHANNEL),
        Rights::READ,
        |_, _| (),
    )?
    .0
    .id;
    let room = max_handles.min(MAX_MSG_HANDLES).min(table.room());
    if room > 0 {
        table.reserve(room)?;
    }
    let mut handles: Vec<Handle> = Vec::new();
    handles
        .try_reserve_exact(room)
        .map_err(|_| Status::NoMemory)?;
    Ok((me, room, handles))
}

/// `channel_read` after the take: the caller's copy, then the commit or the put-back. A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::too_many_arguments)] // (the read's state, and the caller's hooks)
fn read_finish(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    me: ObjId,
    t: Took,
    handles: Vec<Handle>,
    jobs: &mut dyn JobsAt,
    copy: impl FnOnce(&[u8], &[Handle]) -> Result<(), Status>,
    donate: &mut dyn FnMut((u64, u64)),
) -> Result<Received, HotError> {
    match copy(&t.data, &handles) {
        Ok(()) => {
            read_commit(v, (me, t.peer), (t.serial, t.txid), jobs, donate);
            Ok(Received {
                data: t.data,
                handles,
                lent: t.lent,
            })
        }
        Err(st) => {
            read_abort(v, table, me, t, &handles);
            Err(st.into())
        }
    }
}

/// `channel_read`'s take under the end's lock: the message picked (as `channel_claim` picks it), the sizes checked (TOO_SMALL, then QUOTA for the
/// table's room), its objects shaded (SW1: in flight from here to the reader's table), its bytes and entries moved out and the message marked held. A
/// frame of its own (KT13).
#[inline(never)]
fn read_take(
    v: &View<'_, KObj>,
    me: ObjId,
    txid: Option<u32>,
    (max_bytes, max_handles): (usize, usize),
    room: usize,
) -> Result<Took, HotError> {
    let shared = v.shared();
    v.with_obj(me, |o| {
        let KObj::Channel(c) = o else {
            return Err(Status::WrongType.into());
        };
        let i = read_pick(c, txid, (max_bytes, max_handles), room)?;
        let peer = c.peer;
        let m = c.queue.get_mut(i).ok_or(Status::BadState)?;
        Ok(read_out(shared, m, peer))
    })
    .ok_or(Status::BadHandle)?
}

/// The message a read takes, under the end's lock (as `channel_claim` picks it), and its sizes checked: TOO_SMALL, then QUOTA for the table's room. A
/// frame of its own (KT13).
#[inline(never)]
fn read_pick(
    c: &Channel,
    txid: Option<u32>,
    (max_bytes, max_handles): (usize, usize),
    room: usize,
) -> Result<usize, HotError> {
    let serial = txid.and_then(|t| crate::observe::call_serial_in(Some(&c.calls), t));
    let Some(i) = pick_at(serial, &c.queue, txid) else {
        return Err(if c.peer_closed {
            Status::PeerClosed
        } else {
            Status::ShouldWait
        }
        .into());
    };
    let m = c.queue.get(i).ok_or(Status::BadState)?;
    if m.data.len() > max_bytes || m.handles.len() > max_handles {
        return Err(HotError::TooSmall {
            bytes: m.data.len(),
            handles: m.handles.len(),
        });
    }
    if m.handles.len() > room {
        return Err(Status::Quota.into());
    }
    Ok(i)
}

/// The picked message's bytes and entries moved out under the end's lock, its objects shaded (SW1: in flight from here to the reader's table), the
/// message marked held. A frame of its own (KT13).
#[inline(never)]
fn read_out(shared: &crate::object::Shared<KObj>, m: &mut Message, peer: Option<ObjId>) -> Took {
    for e in &m.handles {
        shared.shade(e.obj);
    }
    let data = core::mem::take(&mut m.data);
    let list = core::mem::take(&mut m.handles);
    m.taken = data.len();
    m.out = list.len();
    m.held = true;
    Took {
        serial: m.serial,
        peer,
        txid: txid_of(&data),
        data,
        list,
        lent: m.caller,
    }
}

/// The taken entries into the reader's table (the room was made before the take), their numbers into `handles`. A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::expect_used)] // INVARIANT: the table's room for them was made, and looked at under the end's lock (`read_take`)
fn read_insert(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    list: &[Entry],
    handles: &mut Vec<Handle>,
) {
    for e in list {
        handles.push(table.insert(v, e.obj, e.rights).expect("room was made"));
    }
}

/// `channel_read`'s commit, in one take of the end's and its peer's locks: the held message leaves the queue (its vectors are empty: nothing is freed
/// under the lock), its bytes off the end's count, the meter and its job's charge, a call's entry for it complete, the pair settled, and a call
/// request's donation made (`donate`, DC1). An end destroyed since the take has nothing to remove (its destruction credited the message). A frame of
/// its own (KT13).
#[inline(never)]
fn read_commit(
    v: &mut View<'_, KObj>,
    (me, peer): (ObjId, Option<ObjId>),
    (serial, txid): (u64, Option<u32>),
    jobs: &mut dyn JobsAt,
    donate: &mut dyn FnMut((u64, u64)),
) {
    v.with_pair_settled(me, peer, |cx, ms, _| {
        let job = ms.job();
        let Some(KObj::Channel(c)) = ms.obj.as_mut() else {
            return refused(());
        };
        let Some(i) = c.queue.iter().position(|m| m.serial == serial && m.held) else {
            return refused(());
        };
        let Some(m) = c.queue.remove(i) else {
            return refused(());
        };
        c.queued = c.queued.saturating_sub(m.len());
        if let Some(t) = txid {
            crate::observe::call_taken_in(&mut c.calls, t, m.serial);
        }
        let cost = m.cost();
        cx.shared.meter_sub(cost);
        if let Some(j) = job {
            jobs.at(|jl| jl.credit(j, Resource::IpcBytes, cost as u64));
        }
        if let Some(lent) = m.caller {
            donate(lent);
        }
        Settled {
            out: (),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    });
}

/// A failed copy: the handles out of the reader's table, then the bytes and entries back into the held message (shaded as they go back, SW1), which
/// other reads may take again. A message gone with its end leaves its references to the full path (`Answer::release`). A frame of its own (KT13).
#[inline(never)]
fn read_abort(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    me: ObjId,
    t: Took,
    handles: &[Handle],
) {
    for &h in handles {
        let _ = table.take_back(v, h);
    }
    let shared = v.shared();
    let mut back = Some((t.data, t.list));
    v.with_obj(me, |o| {
        let KObj::Channel(c) = o else { return };
        let Some(m) = c.queue.iter_mut().find(|m| m.serial == t.serial && m.held) else {
            return;
        };
        if let Some((data, list)) = back.take() {
            for e in &list {
                shared.shade(e.obj);
            }
            m.data = data;
            m.handles = list;
            m.taken = 0;
            m.out = 0;
            m.held = false;
        }
    });
    if let Some((_data, list)) = back {
        for e in list {
            v.answer().push_release(e.obj);
        }
    }
}

/// `event_signal(ev, clear, set)` (`ipc::event_signal`'s code over the view).
pub fn event_signal(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    ev: Handle,
    clear: u32,
    set: u32,
) -> Result<(), HotError> {
    Ok(event_signal_in(v, table, ev, clear, set)?)
}

/// `socket_shutdown(h)` (`ipc::socket_shutdown`'s code over the view).
pub fn socket_shutdown(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
) -> Result<(), HotError> {
    Ok(socket_shutdown_in(v, table, h)?)
}

/// `socket_write(h, data)`: as much of `data` (staged by the caller before any lock) as fits appended to the peer's buffer, **moved** in when the
/// buffer is empty. How many bytes went. The errors are `ipc::socket_write_in`'s; `Full(SocketRoom)` when the buffer holds bytes and has no room for
/// these (growing it is the full path's). What is left of the staged bytes, or the empty buffer they replaced, is dropped after the locks.
pub fn socket_write(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    data: Vec<u8>,
    jobs: &mut dyn JobsAt,
) -> Result<usize, HotError> {
    let route = socket_route(v.cells(), table, h, data.len())?;
    let (n, left) = socket_append(v, jobs, &route, data)?;
    drop(left);
    Ok(n)
}

/// `socket_read(h, max)`: up to `max` bytes, copied under the end's lock into `buf` (made roomy here, before the lock), then given to `copy` (the
/// caller's copy to user memory, with no lock held), then taken from the buffer (credited and the pair settled) if no other read took from it since
/// (else the read starts again, OD161). How many bytes. A failed copy takes nothing. The errors are `ipc::socket_read_in`'s.
pub fn socket_read(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
    buf: &mut Vec<u8>,
    jobs: &mut dyn JobsAt,
    mut copy: impl FnMut(&[u8]) -> Result<(), Status>,
) -> Result<usize, HotError> {
    loop {
        let (claim, n) = socket_claim_in(v.cells(), table, h, max)?;
        buf.clear();
        buf.try_reserve_exact(n).map_err(|_| Status::NoMemory)?;
        let looked = claimed_stream_in(v.cells(), &claim, n, |a, b| {
            buf.extend_from_slice(a);
            buf.extend_from_slice(b);
        });
        if looked.is_none() {
            continue; // (another read took from the end since the claim)
        }
        copy(buf)?;
        match socket_commit_in(v, table, h, &claim, n, jobs) {
            Ok(old) => {
                drop(old);
                return Ok(n);
            }
            Err(CommitError::Moved) => continue,
            Err(CommitError::Status(st)) => return Err(st.into()),
        }
    }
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
    if !v.shared().meter_try_add(PACKET_COST) {
        return Err(Status::NoMemory.into());
    }
    let r = port_queue_in_view(v, jobs, port_obj, key, payload);
    if r.is_err() {
        v.shared().meter_sub(PACKET_COST);
    }
    r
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
    /// A binding reported: what it was before (armed, pending).
    Binding {
        slot: u32,
        armed: bool,
        pending: u32,
    },
}

/// `port_wait`'s poll (`port_wait_many`, AB4): up to `max` items, the oldest first, as `ipc::port_poll_many_in` takes them, **taken out under
/// `PORTQ`** (a packet unlinked, its slot kept; a binding reported as the poll reports it), into `out` (made roomy here, before any lock); then `copy`
/// (the caller's copy of the records to user memory, no lock held); then the commit (the packets' slots freed and credited) or, on a failed copy, the
/// put-back (everything relinked at the head in its order, the bindings' state restored; a level binding put back is reported with its signals as
/// they are at the next poll). How many items. A user packet the record has no room for (`user_ok`) stops the poll (BUFFER_TOO_SMALL if it is the
/// first). `Full(Prune)` when the port has dead bindings.
pub fn port_poll(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    port: Handle,
    jobs: &mut dyn JobsAt,
    (max, user_ok): (usize, bool),
    out: &mut Vec<PortItem>,
    copy: impl FnOnce(&[PortItem]) -> Result<(), Status>,
) -> Result<usize, HotError> {
    let (port_obj, n, mut undo) = poll_prepare(v, table, port, max, out)?;
    poll_all(v, port_obj, (n, user_ok), out, &mut undo)?;
    if out.is_empty() {
        return Ok(0);
    }
    v.settle_port(port_obj);
    poll_finish(v, port_obj, &undo, jobs, out, copy)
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
        match poll_take(v, port_obj, user_ok) {
            Ok(Some((item, u))) => {
                out.push(item);
                undo.push(u);
            }
            Ok(None) => break,
            Err(Status::BufferTooSmall) if !out.is_empty() => break,
            Err(e) => {
                poll_put_back(v, port_obj, undo);
                return Err(e.into());
            }
        }
    }
    Ok(())
}

/// The poll after its take: the caller's copy, then the commit or the put-back. A frame of its own (KT13).
#[inline(never)]
fn poll_finish(
    v: &mut View<'_, KObj>,
    port_obj: ObjId,
    undo: &[Undo],
    jobs: &mut dyn JobsAt,
    out: &mut Vec<PortItem>,
    copy: impl FnOnce(&[PortItem]) -> Result<(), Status>,
) -> Result<usize, HotError> {
    match copy(out) {
        Ok(()) => {
            poll_commit(v, port_obj, undo, jobs);
            Ok(out.len())
        }
        Err(st) => {
            poll_put_back(v, port_obj, undo);
            out.clear();
            Err(st.into())
        }
    }
}

/// One item of the poll: the head of the ready list taken out (a packet in one take of `PORTQ`; a binding read, its object's signals looked at with
/// the port's lock let go, and reported in a second take if it is still the head, else the step starts again). A frame of its own (KT13).
#[inline(never)]
fn poll_take(
    v: &View<'_, KObj>,
    port: ObjId,
    user_ok: bool,
) -> Result<Option<(PortItem, Undo)>, Status> {
    loop {
        // (matches, not `?`: the frame keeps one copy of an item, KT13)
        let (slot, obj) = match poll_head_in(v, port, user_ok) {
            Ok(Head::Empty) => return Ok(None),
            Ok(Head::Packet(item, slot)) => {
                v.shared().port_units_add(1);
                return Ok(Some((item, Undo::Packet(slot))));
            }
            Ok(Head::Binding(slot, obj)) => (slot, obj),
            Err(e) => return Err(e),
        };
        match poll_report_in(v, port, slot, obj) {
            Ok(Some(r)) => {
                v.shared().port_units_add(1);
                return Ok(Some(r));
            }
            Ok(None) => {}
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

/// A binding at the head: its object's signals looked at with the port's lock let go, then reported in a second take of `PORTQ` if it is still the
/// head (`None`: another poll took it). A frame of its own (KT13).
#[inline(never)]
fn poll_report_in(
    v: &View<'_, KObj>,
    port: ObjId,
    slot: u32,
    obj: ObjId,
) -> Result<Option<(PortItem, Undo)>, Status> {
    let signals = crate::observe::derived_word_in(v.cells(), obj);
    v.with_q(port, |q| {
        q.port.as_mut().map(|p| poll_report(p, slot, signals))
    })
    .flatten()
    .ok_or(Status::BadHandle)
}

/// What is at the head of a port's ready list.
enum Head {
    Empty,
    Packet(PortItem, u32),
    Binding(u32, ObjId),
}

/// The head looked at under `PORTQ`: a packet is unlinked and returned (its slot kept); a binding is named.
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
        Some(Item::Binding(b)) => Ok(Head::Binding(head, b.obj)),
        _ => Err(Status::BadState), // (a free slot in the list: the audit names this)
    }
}

/// The binding in `slot` reported under `PORTQ` (as `report_binding`), if it is still the head; `None` if another poll took it meanwhile.
fn poll_report(p: &mut PortObj, slot: u32, signals: Option<u32>) -> Option<(PortItem, Undo)> {
    if p.head != slot {
        return None;
    }
    let b = p.binding_mut(slot)?;
    let undo = Undo::Binding {
        slot,
        armed: b.armed,
        pending: b.pending,
    };
    let observed = if b.edge {
        b.pending
    } else {
        signals.map_or(0, |s| s & b.mask)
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

/// The poll's commit: the taken packets' slots freed (one take of `PORTQ`), their charge credited and the meter given back. A port destroyed since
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
        v.shared().meter_sub(bytes);
        // (the negative control `fault-port-no-credit`: the charge is not given back)
        if let Some(j) = job.filter(|_| !cfg!(feature = "fault-port-no-credit")) {
            jobs.at(|jl| jl.credit(j, Resource::IpcBytes, bytes as u64));
        }
    }
}

/// The poll's put-back: what it took relinked at the head of the ready list in its order, the bindings' state restored, and the port settled. A
/// frame of its own (KT13).
#[inline(never)]
fn poll_put_back(v: &mut View<'_, KObj>, port: ObjId, undo: &[Undo]) {
    if undo.is_empty() {
        return;
    }
    v.with_port_settled(port, |q| {
        let Some(p) = q.port.as_mut() else { return };
        for u in undo.iter().rev() {
            match *u {
                Undo::Packet(slot) => p.list_push_front(slot),
                Undo::Binding {
                    slot,
                    armed,
                    pending,
                } => {
                    if let Some(b) = p.binding_mut(slot) {
                        b.armed = armed;
                        b.pending |= pending;
                    }
                    p.list_remove(slot);
                    p.list_push_front(slot);
                }
            }
        }
    });
}

/// A wait's registration (`object_wait`, `port_wait`'s `Poller`, a call's `Call`): record `rec` (`Registry::obs_rec_of`) waits for `kind` on the
/// object `h` names in `table`, through that handle, the predicate looked at under the object's lock in the take that appends it (PK1:
/// `View::register`). `Ok(true)`: registered, sleep; `Ok(false)`: the predicate holds or the object went, look again. BAD_HANDLE for a handle that
/// names nothing; `Full(NotObserving)`, and `Full(CallRoom)` for a call whose end's map has no room made.
pub fn wait_register(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    rec: u32,
    kind: ObsKind,
) -> Result<bool, HotError> {
    if !v.observing() {
        return Err(HotError::Full(Full::NotObserving));
    }
    let entry = table.get(h)?;
    let via = Via {
        table: table.id(),
        handle: h.0,
    };
    v.register(rec, entry.obj, kind, via).map_err(|e| match e {
        Refused::Full => HotError::Full(Full::CallRoom),
        Refused::NoMem => HotError::Full(Full::NotObserving),
    })
}
