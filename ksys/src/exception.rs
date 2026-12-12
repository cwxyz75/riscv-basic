//! Exceptions (EX2, KERNEL-V1-SPEC 3.6): a thread's fault offered to a handler on a channel, level by level (the process's own channel, then its
//! job's, then each ancestor's), and what the handler does about it. Pure: the kernel stops the thread and wakes it; this decides where the
//! exception goes and who resolves it, exactly once.

use crate::{AsProcCx, ProcCx, Process, Shared, UserState};
use abi::rights::{ProcessRights, Rights};
use abi::status::Status;
use abi::Handle;
use alloc::vec::Vec;
use kcore::chunkvec::ChunkVec;
use kcore::fbox::FBox;
use kcore::handle::{Entry, HandleTable};
use kcore::ipc::{self, ExcLevel, ExceptionObj, Kobjs, Quota};
#[allow(unused_imports)]
use kcore::job::JobsAt;
use kcore::job::{JobId, Payer, Resource};
use kcore::object::ObjId;
use kcore::sched::Tid;

/// What a thread took: the `abi::arch::fault` kind, the pc, the address and the architecture's raw cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault {
    pub kind: u32,
    pub pc: u64,
    pub address: u64,
    pub cause: u64,
}

/// What `exception_resume` (or the close of the last exception handle) decided.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolved {
    /// RETRY: the thread goes on; `wake` says it is parked and must be woken.
    Retry { tid: Tid, wake: bool },
    /// NEXT: the next level took it; the thread stays stopped.
    Passed,
    /// KILL, or NEXT with no level left: the process ends with `code`.
    Kill { pid: u64, code: i32 },
}

/// The level after `l`: a process's channel is followed by its job's, a job's by its parent's; none of the job levels when no job has a channel. JBO2:
/// the parent is the job's head's (no lock, and no ledger: there is no `JobsAt` here): process `pid`, while it is in the table, is counted in its
/// job's `direct`, so its job's object lives, and each job object keeps its parent's (JBO1's reader rule).
pub fn next_level(us: &Shared, pid: u64, l: ExcLevel) -> Option<ExcLevel> {
    let p = us.procs.get(&pid)?;
    if !us.job_heads.any_channel() {
        return None;
    }
    match l {
        ExcLevel::Process => Some(ExcLevel::Job(p.job)),
        ExcLevel::Job(j) => us.job_heads.parent(j).map(ExcLevel::Job),
    }
}

/// Offer thread `tid` of `pid`'s fault to the first level at or after `from` (`None`: the process's own) that has a channel that takes it. True when
/// one did: the exception object and the thread handle are in a message there, and the caller stops the thread. False: nobody wants it, and
/// the process ends as it always did.
pub fn deliver(
    us: &mut impl AsProcCx,
    jobs: &mut dyn JobsAt,
    pid: u64,
    tid: Tid,
    f: &Fault,
    from: Option<ExcLevel>,
) -> bool {
    let us = &mut us.proc_cx();
    let mut level = match from {
        None => Some(ExcLevel::Process),
        Some(l) => next_level(us.shared, pid, l),
    };
    while let Some(l) = level {
        if offer(us, jobs, pid, tid, f, l) {
            return true;
        }
        level = next_level(us.shared, pid, l);
    }
    false
}

/// The channel a level's handler reads, if there is one and its reader is still there (a frame of its own: KT13). A job's is its object's (JBO2): a
/// level whose head says it has none is skipped with no lock; otherwise the object (the head's, alive while process `pid` is: `next_level`) is taken
/// once to copy the end out and let go before the channel's object is looked at (one object's lock at a time, never two; no ledger lock).
#[inline(never)]
fn level_channel(us: &Shared, pid: u64, l: ExcLevel) -> Option<abi::Handle> {
    let p = us.procs.get(&pid)?;
    let chan = match l {
        ExcLevel::Process => p.lock().exc_channel,
        ExcLevel::Job(j) if us.job_heads.has_channel(j) => {
            ipc::job_exc(&us.reg, us.job_heads.obj(j)?)
        }
        ExcLevel::Job(_) => None,
    }?;
    if ipc::channel_peer_closed(&us.reg, &us.ktable, chan) {
        return None; // (nobody reads it any more)
    }
    Some(chan)
}

/// Offer it at one level. Nothing is left behind when the level does not take it. With the thread's room ready (made when the thread was covered,
/// `room_make`, a level deep for each level that covers it), this allocates nothing and charges nothing but the message's queued bytes to the receiving end's job (T257, OD155 (4)); a thread
/// with no room ready gets one first, which may allocate and may be refused (the level does not take it then).
fn offer(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    pid: u64,
    tid: Tid,
    f: &Fault,
    l: ExcLevel,
) -> bool {
    let Some(chan) = level_channel(us.shared, pid, l) else {
        return false;
    };
    if !room_ready(us.shared, tid) && !(room_ensure(us, jobs, tid) && room_refill(us, jobs, tid)) {
        return false;
    }
    send_offer(us, jobs, chan, (pid, tid), f, l)
}

/// What one delivery takes from the thread's room: its slot and its paid object, with the job charged and the kernel's handle to the thread.
struct Taken {
    job: JobId,
    th: Handle,
    slot: Slot,
    ticket: kcore::object::SlotTicket,
}

/// The send of `offer`, from the thread's room to `chan` (a frame of its own: KT13). In **one hold** of the thread's lock (OLF2: a delivery takes no
/// global lock): the thread is stopped for the exception (P26: before the send, so a handler that resolves it the moment it is queued finds the stop),
/// the serial is taken, the pending exception recorded, and the room's slot and object taken (the room itself stays on the thread, so that a
/// `NEXT`'s delivery or a refill made meanwhile finds it). The send runs with no thread lock (it takes the channel's `OBJ`, and the kernel's `HT`).
#[inline(never)]
fn send_offer(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    chan: abi::Handle,
    (pid, tid): (u64, Tid),
    f: &Fault,
    l: ExcLevel,
) -> bool {
    let next = &us.shared.next_exc;
    let taken = us.shared.with_thread(tid, |t| {
        let room = t.exc_room.as_deref_mut()?;
        let th = room.th?;
        if room.slots.is_empty() || room.paid.is_empty() {
            return None;
        }
        let taken = Taken {
            job: room.job,
            th,
            slot: room.slots.pop()?,
            ticket: room.paid.pop()?,
        };
        let _ = t.suspend_entry().stop_for_exception(false);
        let serial = next.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        t.exc_pending = Some(serial);
        Some((taken, serial))
    });
    let Some(Some((taken, serial))) = taken else {
        return false;
    };
    let job = taken.job;
    match send_from_room(us, jobs, chan, (pid, tid), (f, l, serial), taken) {
        // (the room's exception object is the message's now, and its charge with it, and the slot's buffers: the room is made whole again when this
        // exception is resolved or its object goes, `room_refill`; what is left of it serves a NEXT)
        Ok(()) => true,
        // (a refused send: the pending exception is taken back, and what was taken goes back into the room)
        Err((slot, ticket)) => {
            us.shared.with_thread(tid, |t| t.exc_pending = None);
            room_give_back(us, jobs, (tid, job), slot, ticket);
            false
        }
    }
}

/// Put back the slot and the paid object a refused send did not use. A room that has been filled up meanwhile (a refill), or a thread with none (it
/// ended, or a cover's rollback took the room), does not take them: the buffers are freed and the object's charge given back to `job`, the job the
/// room they came from was charged to.
fn room_give_back(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    (tid, job): (Tid, JobId),
    slot: Option<Slot>,
    ticket: Option<kcore::object::SlotTicket>,
) {
    let mut slot = slot;
    let mut ticket = ticket;
    us.shared.with_thread(tid, |t| {
        if let Some(room) = t.exc_room.as_deref_mut() {
            room_push_slot(room, &mut slot);
            room_push_paid(room, &mut ticket);
        }
    });
    if let Some(t) = ticket {
        unpay_object(&mut us.objs(), jobs, job, t);
    }
    drop(slot); // (freed with no lock held)
}

/// `slot` into the room, if it has a place for one (within the capacity made when the room was, so nothing is allocated).
fn room_push_slot(room: &mut ExcRoom, slot: &mut Option<Slot>) {
    if room.slots.len() < room.depth as usize && room.slots.len() < room.slots.capacity() {
        if let Some(s) = slot.take() {
            room.slots.push(s);
        }
    }
}

/// `ticket` into the room, as `room_push_slot`.
fn room_push_paid(room: &mut ExcRoom, ticket: &mut Option<kcore::object::SlotTicket>) {
    if room.paid.len() < room.depth as usize && room.paid.len() < room.paid.capacity() {
        if let Some(t) = ticket.take() {
            room.paid.push(t);
        }
    }
}

/// `send_offer`'s send, from what was taken out of the thread's room (a frame of its own: KT13). `Err` gives back what the message did not use.
#[inline(never)]
fn send_from_room(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    chan: abi::Handle,
    who: (u64, Tid),
    fault: (&Fault, ExcLevel, u64),
    taken: Taken,
) -> Result<(), (Option<Slot>, Option<kcore::object::SlotTicket>)> {
    let Taken {
        job,
        th,
        mut slot,
        ticket,
    } = taken;
    let shared = us.shared;
    let sent = send_locked(
        &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec),
        &shared.ktable,
        chan,
        (who, fault, (th, job, ticket)),
        (&mut slot.data, &mut slot.entries),
        jobs,
    );
    sent.map_err(|unused| (Some(slot), unused))
}

/// What `send_locked` sends: the thread, the fault with its level and serial, and the room's handle, job and promised slot.
type Offer<'a> = (
    (u64, Tid),
    (&'a Fault, ExcLevel, u64),
    (Handle, JobId, kcore::object::SlotTicket),
);

/// `ipc::exception_send` of the fault's message under the kernel's table (its own frame: KT13). `Err` gives back the promised slot the message did
/// not use.
#[inline(never)]
fn send_locked(
    objs: &mut kcore::ipc::Kobjs,
    ktable: &klock::htcell::HtCell,
    chan: abi::Handle,
    ((pid, tid), (f, l, serial), (th, job, ticket)): Offer<'_>,
    bufs: (&mut Vec<u8>, &mut Vec<kcore::handle::Entry>),
    jobs: &mut dyn JobsAt,
) -> Result<(), Option<kcore::object::SlotTicket>> {
    let words = message_words(f, tid);
    let m = ipc::ExceptionMessage {
        words: &words,
        thread: th,
        exception: ExceptionObj {
            pid,
            tid,
            kind: f.kind,
            pc: f.pc,
            address: f.address,
            cause: f.cause,
            level: l,
            serial,
            resolved: false,
        },
        job: Some(job),
        ticket: core::cell::Cell::new(Some(ticket)),
    };
    ipc::exception_send(objs, &*ktable.lock(), chan, &m, bufs, jobs)
        .map(|_| ())
        .map_err(|_| m.ticket.take())
}

/// The exception message's five little-endian words: kind, tid, pc, address, cause (an array: nothing is allocated).
fn message_words(f: &Fault, tid: Tid) -> [u8; 40] {
    let mut msg = [0u8; 40];
    for (chunk, w) in
        msg.as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip([f.kind as u64, tid, f.pc, f.address, f.cause])
    {
        *chunk = w.to_le_bytes();
    }
    msg
}

/// The kernel bytes of a room's record.
pub const ROOM_BYTES: u64 = kcore::job::charged_bytes(core::mem::size_of::<ExcRoom>() as u64);

/// The kernel bytes of each of a room's slots: the message's bytes and its two handle entries, each at the allocator's size for it, and its place
/// in the room's list.
pub const SLOT_BYTES: u64 = kcore::job::charged_bytes(abi::exception::MESSAGE_BYTES as u64)
    .saturating_add(kcore::job::charged_bytes(
        2 * core::mem::size_of::<Entry>() as u64,
    ))
    .saturating_add(kcore::job::charged_bytes(
        core::mem::size_of::<Slot>() as u64
    ));

/// What a thread covered by exception channels holds so that its fault is delivered with nothing allocated and nothing charged (OD155 (4),
/// T257): for each level that covers it (its process's channel, its job's, each ancestor's) one exception object (its count and its bytes charged
/// to the thread's job, its room promised by the registry) and one message's two buffers, so that a NEXT finds the next level's with nothing
/// allocated too; and the kernel's handle to the thread's object (a reference of its own, so the object is there when the fault comes). Made when
/// the thread is covered, and deepened when another level covers it (the channel calls, or the thread's creation in a covered process: QUOTA or
/// NO_MEMORY with nothing changed), given back when the thread ends (J2: once). A delivery takes one object and one slot with the message; the
/// room is made whole again when that exception is resolved or its object goes (`room_refill`, which may be refused: the next delivery then uses
/// what is left, and a thread with nothing left has its fault taken by no level).
#[derive(Debug, PartialEq, Eq)]
pub struct ExcRoom {
    /// The job charged for the room: the thread's process's.
    job: JobId,
    /// The kernel's handle to the thread's object (`None` until the room is installed on its thread, or when there was no object to hold).
    th: Option<Handle>,
    /// The levels it is made for: as many slots charged (`SLOT_BYTES` each), and as many objects to keep paid for.
    depth: u32,
    /// The exception objects promised and charged now, each with the slot its promise holds (ORG2, K1: at most `depth`; a delivery takes one with its
    /// message, and the object is made in that slot).
    paid: Vec<kcore::object::SlotTicket>,
    /// A thread object is promised and charged, to be made in this slot when the room is installed (a thread that has none: a process's first, a detached one).
    thread_obj: Option<kcore::object::SlotTicket>,
    /// The message buffers ready (at most `depth`, the list's capacity: a delivery takes one).
    slots: Vec<Slot>,
}

/// One message's buffers: its bytes and its two handle entries.
#[derive(Debug, PartialEq, Eq)]
struct Slot {
    data: Vec<u8>,
    entries: Vec<Entry>,
}

/// A slot's buffers, allocated (NO_MEMORY).
fn slot_new() -> Result<Slot, Status> {
    let mut data = Vec::new();
    data.try_reserve_exact(abi::exception::MESSAGE_BYTES)
        .map_err(|_| Status::NoMemory)?;
    let mut entries = Vec::new();
    entries.try_reserve_exact(2).map_err(|_| Status::NoMemory)?;
    Ok(Slot { data, entries })
}

/// Is a thread of process `pid` covered by an exception channel (its process's, or its job's or an ancestor's)? A channel whose user end has closed
/// still counts until it is replaced or reaped.
pub fn covered(us: &Shared, pid: u64) -> bool {
    levels(us, pid, None) > 0
}

/// How many levels cover a thread of process `pid`: its process's channel, its job's and each ancestor's, counting a channel about to be made on
/// `adding` (a process, or a job) as there. A channel whose user end has closed still counts until it is replaced or reaped. JBO2: the job levels are
/// read from the heads' mirror bits and parents with no lock at all (no job object's `OBJ`, no ledger: a spawn in a covered process takes neither).
fn levels(us: &Shared, pid: u64, adding: Option<Result<u64, JobId>>) -> u32 {
    let Some(p) = us.procs.get(&pid) else {
        return 0;
    };
    let mut n = u32::from(p.has_exc_channel() || adding == Some(Ok(pid)));
    let heads = &*us.job_heads;
    if !heads.any_channel() && !matches!(adding, Some(Err(_))) {
        return n;
    }
    let mut j = Some(p.job);
    while let Some(x) = j {
        if heads.has_channel(x) || adding == Some(Err(x)) {
            n = n.saturating_add(1);
        }
        j = heads.parent(x);
    }
    n
}

/// Charge one object (its count and its body) to `job`, with its room promised: all or nothing (QUOTA, NO_MEMORY). The charge holds a use of the job,
/// as a charged object does. It pays for the exception object (and the thread object) the kernel makes when a thread faults, which no creating call
/// makes: an unpoliced charge (T329, SYSCALLS.md "Creation policies").
fn pay_object(
    objs: &mut ipc::Kobjs,
    jobs: &mut dyn JobsAt,
    job: JobId,
) -> Result<kcore::object::SlotTicket, Status> {
    Quota::new(jobs, Payer::unpoliced(job)).pay_promised(objs)
}

/// Give back what `pay_object` took.
fn unpay_object(
    objs: &mut ipc::Kobjs,
    jobs: &mut dyn JobsAt,
    job: JobId,
    ticket: kcore::object::SlotTicket,
) {
    ipc::unpay_promised(objs, jobs, job, ticket);
}

/// Make the room of a thread of process `pid` (see `ExcRoom`), as deep as the levels that cover it now, with a thread object to make when it is
/// installed if `with_object` (the thread will have none of its own). QUOTA or NO_MEMORY with nothing changed.
pub fn room_make(
    us: &mut impl AsProcCx,
    jobs: &mut dyn JobsAt,
    pid: u64,
    with_object: bool,
) -> Result<FBox<ExcRoom>, Status> {
    let us = &mut us.proc_cx();
    let depth = levels(us, pid, None).max(1);
    room_new(us, jobs, (pid, depth), with_object)
}

/// A room's empty record (a frame of its own: KT13, the record is large).
#[inline(never)]
fn room_record(job: JobId) -> Result<FBox<ExcRoom>, Status> {
    FBox::try_new(ExcRoom {
        job,
        th: None,
        depth: 0,
        paid: Vec::new(),
        thread_obj: None,
        slots: Vec::new(),
    })
    .map_err(|_| Status::NoMemory)
}

/// `room_make` with `depth` levels: its record, room for the kernel's handle, its slots, and the charges and promises. QUOTA or NO_MEMORY with
/// nothing changed. A frame of its own (KT13).
#[inline(never)]
fn room_new(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    (pid, depth): (u64, u32),
    with_object: bool,
) -> Result<FBox<ExcRoom>, Status> {
    let job = us.procs.get(&pid).ok_or(Status::BadState)?.job;
    // (capacity only: the handle is inserted when the room is installed, and a capacity made and not used is the table's, not a charge)
    us.ktable.with_table_mut(|t| t.reserve(1))?;
    let mut room = room_record(job)?;
    jobs.at(|j| j.charge(job, Resource::KernelBytes, ROOM_BYTES))
        .map_err(|e| e.status())?;
    if with_object {
        match pay_object(&mut us.objs(), jobs, job) {
            Ok(t) => room.thread_obj = Some(t),
            Err(e) => {
                jobs.at(|j| j.credit(job, Resource::KernelBytes, ROOM_BYTES));
                return Err(e);
            }
        }
    }
    if let Err(e) = room_grow(
        &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut *us.sec),
        jobs,
        &mut room,
        depth,
    ) {
        room_release(
            &mut kcore::ipc::Kobjs::new(&us.shared.reg, us.sec),
            &us.shared.ktable,
            jobs,
            room,
        );
        return Err(e);
    }
    Ok(room)
}

/// Deepen a room to `to` levels (nothing when it is that deep already): a slot and a paid object for each level more. QUOTA or NO_MEMORY with
/// nothing changed.
fn room_grow(
    objs: &mut ipc::Kobjs,
    jobs: &mut dyn JobsAt,
    room: &mut ExcRoom,
    to: u32,
) -> Result<(), Status> {
    let from = room.depth;
    if to <= from {
        return Ok(());
    }
    // (the list's room for every level first: a slot made again later is put back with nothing allocated for the list)
    let more = (to as usize).saturating_sub(room.slots.len());
    room.slots
        .try_reserve_exact(more)
        .map_err(|_| Status::NoMemory)?;
    let more_paid = (to as usize).saturating_sub(room.paid.len());
    room.paid
        .try_reserve_exact(more_paid)
        .map_err(|_| Status::NoMemory)?;
    while room.depth < to {
        if let Err(e) = room_add(objs, jobs, room) {
            room_shrink(objs, jobs, room, from);
            return Err(e);
        }
    }
    Ok(())
}

/// One level more for a room whose list has room for it: its slot, its bytes and its object paid. Nothing changes on `Err`.
fn room_add(
    objs: &mut ipc::Kobjs,
    jobs: &mut dyn JobsAt,
    room: &mut ExcRoom,
) -> Result<(), Status> {
    if room.slots.len() >= room.slots.capacity() || room.paid.len() >= room.paid.capacity() {
        return Err(Status::NoMemory); // (not reached: `room_grow` made the lists' room)
    }
    let slot = slot_new()?;
    jobs.at(|j| j.charge(room.job, Resource::KernelBytes, SLOT_BYTES))
        .map_err(|e| e.status())?;
    let ticket = match pay_object(objs, jobs, room.job) {
        Ok(t) => t,
        Err(e) => {
            jobs.at(|j| j.credit(room.job, Resource::KernelBytes, SLOT_BYTES));
            return Err(e);
        }
    };
    room.slots.push(slot); // (within the capacity checked above)
    room.paid.push(ticket);
    room.depth = room.depth.saturating_add(1);
    Ok(())
}

/// Undo `room_grow`'s levels down to `to` (each a slot it pushed and an object it paid).
fn room_shrink(objs: &mut ipc::Kobjs, jobs: &mut dyn JobsAt, room: &mut ExcRoom, to: u32) {
    while room.depth > to {
        room.depth = room.depth.saturating_sub(1);
        jobs.at(|j| j.credit(room.job, Resource::KernelBytes, SLOT_BYTES));
        let _ = room.slots.pop();
        if let Some(t) = room.paid.pop() {
            unpay_object(objs, jobs, room.job, t);
        }
    }
}

/// Put a room made by `room_make` on thread `tid` of `pid` (nothing can fail): the kernel's handle to the thread's object `obj` (a reference of its
/// own), or to an object made now in the room promised for it. The thread's record then names that object.
#[inline(never)]
pub fn room_install(
    us: &mut impl AsProcCx,
    tid: Tid,
    mut room: FBox<ExcRoom>,
    obj: Option<ObjId>,
) -> Option<FBox<ExcRoom>> {
    let us = &mut us.proc_cx();
    let Some(pid) = us.pid_of(tid) else {
        // (OLF3: the thread ended since the room was reserved, which a cover or a delivery beside its end can meet: the room goes back to the
        // caller, which releases it)
        return Some(room);
    };
    let mut new_obj = None;
    // (the handles and the object are made with the thread's lock let go: `HT` and `OBJ` are before it; the part takes the result)
    {
        let shared = us.shared;
        let ktable = &shared.ktable;
        let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
        // (the kernel's table, held by the spawner when the room was made under an address-space section, or locked here)
        ktable.with_table_mut(|ktable| {
            if let Some(ticket) = room.thread_obj.take() {
                if let Some((h, o)) =
                    ipc::thread_object_promised(objs, ktable, (pid, tid), (Some(room.job), ticket))
                {
                    room.th = Some(h);
                    new_obj = Some(o);
                }
            } else if let Some(o) = obj.filter(|&o| objs.retain(o)) {
                match ktable.insert(objs, o, Rights::THREAD) {
                    Ok(h) => room.th = Some(h),
                    Err(_) => objs.release(o),
                }
            }
        });
    }
    let mut room = Some(room);
    let mut stray = None;
    let shared = us.shared;
    let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
    shared.with_thread(tid, |t| {
        if let Some(o) = new_obj {
            if !adopt(objs, t, o) {
                // (another maker gave the thread its object first: the handle made here names one nobody else will see)
                stray = room.as_mut().and_then(|r| r.th.take());
            }
        }
        // (a second room can be there: the thread's own delivery makes one when it has none, beside a cover under `OBJ0`. The deeper one stays)
        match (
            t.exc_room.as_deref().map(|r| r.depth),
            room.as_deref().map(|r| r.depth),
        ) {
            (Some(have), Some(new)) if have >= new => {}
            _ => room = core::mem::replace(&mut t.exc_room, room.take()),
        }
    });
    if let Some(h) = stray {
        let _ = shared.ktable.with_table_mut(|t| t.close(objs, h));
        give_handle(us, tid);
    }
    room
}

/// Thread `t`'s object is `o`, made now, unless it has a living one already (one object per thread: its signals and its handles name the same one).
/// Whether `o` is the thread's object. The thread's lock is held.
fn adopt(objs: &mut ipc::Kobjs, t: &mut crate::part::Locked<'_>, o: ObjId) -> bool {
    if t.obj.is_none_or(|have| !objs.is_alive(have)) {
        t.obj = Some(o);
    }
    t.obj == Some(o)
}

/// A new kernel handle to the living object `o`, with a reference of its own.
fn handle_to(
    objs: &mut ipc::Kobjs,
    ktable: &mut kcore::handle::HandleTable,
    o: ObjId,
) -> Option<Handle> {
    if !objs.retain(o) {
        return None;
    }
    match ktable.insert(objs, o, Rights::THREAD) {
        Ok(h) => Some(h),
        Err(_) => {
            objs.release(o);
            None
        }
    }
}

/// Thread `tid`'s room, if it has no handle, gets one to the object the thread has (best effort). A frame of its own (KT13).
#[inline(never)]
fn give_handle(us: &mut ProcCx<'_>, tid: Tid) {
    let shared = us.shared;
    let Some(Some(o)) = shared.with_thread(tid, |t| {
        t.exc_room.as_deref().filter(|r| r.th.is_none())?;
        t.obj
    }) else {
        return;
    };
    let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
    let mut handle = shared.ktable.with_table_mut(|t| handle_to(objs, t, o));
    shared.with_thread(tid, |t| {
        if let Some(room) = t.exc_room.as_deref_mut() {
            if room.th.is_none() {
                room.th = handle.take();
            }
        }
    });
    if let Some(h) = handle {
        let _ = shared.ktable.with_table_mut(|t| t.close(objs, h));
    }
}

/// Give back everything a room holds (its thread ends, or the call that made it is undone): the promises and the charges of the objects it still
/// holds (and of a thread object it was to make), its own bytes and its slots', and the kernel's handle to the thread's object.
pub fn room_release(
    objs: &mut ipc::Kobjs,
    ktable: &klock::htcell::HtCell,
    jobs: &mut dyn JobsAt,
    mut room: FBox<ExcRoom>,
) {
    while let Some(t) = room.paid.pop() {
        unpay_object(objs, jobs, room.job, t);
    }
    if let Some(t) = room.thread_obj.take() {
        unpay_object(objs, jobs, room.job, t);
    }
    jobs.at(|j| {
        j.credit(
            room.job,
            Resource::KernelBytes,
            ROOM_BYTES.saturating_add(SLOT_BYTES.saturating_mul(u64::from(room.depth))),
        )
    });
    if let Some(th) = room.th {
        // (the kernel's table, locked here unless the call holds it: a room with no handle yet, the one a refused spawn undoes, needs none, so the call
        // that is inside an address-space section takes nothing)
        let _ = ktable.with_table_mut(|t| t.close(objs, th));
    }
}

/// Is thread `tid`'s room there and ready for a delivery (an object paid for, a slot, the handle to its thread)?
#[inline(never)]
fn room_ready(us: &Shared, tid: Tid) -> bool {
    us.with_thread(tid, |t| t.exc_room.as_deref().is_some_and(ready))
        .unwrap_or(false)
}

/// Thread `tid` has a room, made now if it had none (best effort: false when it could not be made).
#[inline(never)]
fn room_ensure(us: &mut ProcCx<'_>, jobs: &mut dyn JobsAt, tid: Tid) -> bool {
    let Some((pid, obj, has)) = us
        .shared
        .with_thread(tid, |t| (t.part().pid(), t.obj, t.exc_room.is_some()))
    else {
        return false;
    };
    if has {
        return true;
    }
    let obj = obj.filter(|&o| us.objs().is_alive(o));
    match room_make(us, jobs, pid, obj.is_none()) {
        Ok(room) => {
            if let Some(spare) = room_install(us, tid, room, obj) {
                let shared = us.shared;
                room_release(&mut us.objs(), &shared.ktable, jobs, spare);
            }
            true
        }
        Err(_) => false,
    }
}

/// Make thread `tid`'s room whole again after exceptions used it (best effort: a slot's buffers and an object's charge may be refused, and then the
/// next delivery uses what is left): called when an exception of the thread is resolved and when one's object goes, so the room is ready before
/// the thread can fault again (T257). Whether it is ready for a delivery. The room **stays on the thread** (OLF2: the thread's own delivery runs
/// beside this with no global lock and must find it): each piece is made with no lock held and put into the room in a hold of its own.
pub fn room_refill(us: &mut impl AsProcCx, jobs: &mut dyn JobsAt, tid: Tid) -> bool {
    let us = &mut us.proc_cx();
    refill_slots(us.shared, tid);
    refill_paid(us, jobs, tid);
    refill_handle(us, jobs, tid);
    room_ready(us.shared, tid)
}

/// A room's slots put back, as many as their buffers can be had (best effort; the list kept its room for every level, so only the buffers are
/// allocated). A frame of its own (KT13).
#[inline(never)]
fn refill_slots(us: &Shared, tid: Tid) {
    let missing = |r: &ExcRoom| r.slots.len() < r.depth as usize;
    while us.with_thread(tid, |t| t.exc_room.as_deref().is_some_and(missing)) == Some(true) {
        let Ok(s) = slot_new() else {
            break;
        };
        let mut slot = Some(s);
        us.with_thread(tid, |t| {
            if let Some(room) = t.exc_room.as_deref_mut() {
                room_push_slot(room, &mut slot);
            }
        });
        if slot.is_some() {
            break;
        }
    }
}

/// A room's exception objects paid for again (best effort). A frame of its own (KT13).
#[inline(never)]
fn refill_paid(us: &mut ProcCx<'_>, jobs: &mut dyn JobsAt, tid: Tid) {
    let missing = |r: &ExcRoom| (r.paid.len() < r.depth as usize).then_some(r.job);
    while let Some(job) = us
        .shared
        .with_thread(tid, |t| t.exc_room.as_deref().and_then(missing))
        .flatten()
    {
        let Ok(t) = pay_object(&mut us.objs(), jobs, job) else {
            break;
        };
        let mut ticket = Some(t);
        us.shared.with_thread(tid, |t| {
            if let Some(room) = t.exc_room.as_deref_mut() {
                room_push_paid(room, &mut ticket);
            }
        });
        if let Some(t) = ticket {
            unpay_object(&mut us.objs(), jobs, job, t);
            break;
        }
    }
}

/// A kernel handle to thread `tid`'s object `tobj`, or (it has none) to an object made now and charged to `job`, which is returned beside it. A frame of
/// its own (KT13).
#[inline(never)]
fn new_handle(
    us: &mut ProcCx<'_>,
    jobs: &mut dyn JobsAt,
    (pid, tid): (u64, Tid),
    (tobj, job): (Option<ObjId>, JobId),
) -> Option<(Handle, Option<ObjId>)> {
    let shared = us.shared;
    let mut ktable_g = shared.ktable.lock();
    let ktable: &mut kcore::handle::HandleTable = &mut ktable_g;
    let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
    match tobj.filter(|&o| objs.is_alive(o)) {
        // (the thread has an object, made since the room was installed: the kernel's handle is to it, never to a second one)
        Some(o) => handle_to(objs, ktable, o).map(|h| (h, None)),
        // (it has none: one is made now, charged as any)
        None => {
            let (h, o) = ipc::thread_object_create_in(
                objs,
                ktable,
                pid,
                &mut Quota::new(jobs, Payer::unpoliced(job)),
            )
            .ok()?;
            ipc::thread_set_tid(objs, o, tid);
            Some((h, Some(o)))
        }
    }
}

/// The kernel's handle to thread `tid`'s object, for a room that has none (best effort). A frame of its own (KT13).
#[inline(never)]
fn refill_handle(us: &mut ProcCx<'_>, jobs: &mut dyn JobsAt, tid: Tid) {
    let wanted = us.shared.with_thread(tid, |t| {
        let job = t.exc_room.as_deref().filter(|r| r.th.is_none())?.job;
        Some((t.part().pid(), t.obj, job))
    });
    let Some(Some((pid, tobj, job))) = wanted else {
        return;
    };
    let shared = us.shared;
    let made = new_handle(us, jobs, (pid, tid), (tobj, job));
    let Some((h, new_obj)) = made else {
        return;
    };
    let mut handle = Some(h);
    let mut lost = false;
    let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, &mut *us.sec);
    shared.with_thread(tid, |t| {
        if let Some(o) = new_obj {
            if !adopt(objs, t, o) {
                lost = true;
                return;
            }
        }
        if let Some(room) = t.exc_room.as_deref_mut() {
            if room.th.is_none() {
                room.th = handle.take();
            }
        }
    });
    if let Some(h) = handle {
        let _ = shared.ktable.with_table_mut(|t| t.close(objs, h));
    }
    if lost {
        give_handle(us, tid);
    }
}

/// The room has an object paid for, a slot, and the handle to its thread.
fn ready(r: &ExcRoom) -> bool {
    !r.paid.is_empty() && r.th.is_some() && !r.slots.is_empty()
}

/// Rooms for every live thread a new channel on `target` covers (the process `Ok(pid)`, or every process below job `Err(j)`), made or deepened to
/// the levels that will cover it: the threads and how deep their rooms were before (0: none), for `uncover` to undo. QUOTA or NO_MEMORY with
/// nothing changed. A frame of its own (KT13).
#[inline(never)]
fn cover(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    target: Result<u64, kcore::job::JobId>,
) -> Result<ChunkVec<(Tid, u32)>, Status> {
    let tids = in_reach(us, jobs, target)?;
    for (i, &(tid, _)) in tids.iter().enumerate() {
        if let Err(e) = cover_one(us, jobs, tid, target) {
            uncover(us, jobs, tids.iter().take(i));
            return Err(e);
        }
    }
    Ok(tids)
}

/// Thread `tid`'s room made, or deepened, for the levels that cover it with a channel on `target` too. Nothing changes on `Err`. A frame of its
/// own (KT13).
#[inline(never)]
fn cover_one(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    tid: Tid,
    target: Result<u64, kcore::job::JobId>,
) -> Result<(), Status> {
    let Some((pid, obj, has)) =
        us.with_thread(tid, |t| (t.part().pid(), t.obj, t.exc_room.is_some()))
    else {
        return Ok(());
    };
    let obj = obj.filter(|&o| us.objs().is_alive(o));
    let want = levels(us, pid, Some(target)).max(1);
    if !has {
        let room = room_new(&mut us.proc_cx(), jobs, (pid, want), obj.is_none())?;
        if let Some(spare) = room_install(us, tid, room, obj) {
            let shared = alloc::sync::Arc::clone(&us.shared);
            room_release(&mut us.objs(), &shared.ktable, jobs, spare);
        }
        return Ok(());
    }
    room_deepen(us, jobs, tid, want)
}

/// Deepen the room on thread `tid` to `to` levels **where it is** (OLF2: the thread's own delivery runs beside this and must find it): the new levels
/// are made apart, then moved in under one hold. QUOTA or NO_MEMORY with nothing changed. A frame of its own (KT13).
#[inline(never)]
fn room_deepen(us: &mut UserState, jobs: &mut dyn JobsAt, tid: Tid, to: u32) -> Result<(), Status> {
    let Some((job, from)) = us
        .with_thread(tid, |t| t.exc_room.as_deref().map(|r| (r.job, r.depth)))
        .flatten()
    else {
        return Ok(());
    };
    if to <= from {
        return Ok(());
    }
    let mut more = room_record(job)?;
    room_grow(&mut us.objs(), jobs, &mut more, to.saturating_sub(from))?;
    let moved = us.with_thread(tid, |t| {
        let Some(room) = t.exc_room.as_deref_mut() else {
            return Ok(false);
        };
        let levels = (room.depth as usize).saturating_add(more.depth as usize);
        room.slots
            .try_reserve_exact(levels.saturating_sub(room.slots.len()))
            .and_then(|()| {
                room.paid
                    .try_reserve_exact(levels.saturating_sub(room.paid.len()))
            })
            .map_err(|_| Status::NoMemory)?;
        room.slots.append(&mut more.slots);
        room.paid.append(&mut more.paid);
        room.depth = room.depth.saturating_add(more.depth);
        Ok(true)
    });
    if moved != Some(Ok(true)) {
        room_shrink(&mut us.objs(), jobs, &mut more, 0);
    }
    moved.map_or(Ok(()), |r| r.map(|_| ()))
}

/// Undo `room_deepen`: the room on thread `tid` is `to` levels deep again, one level a hold.
fn room_shrink_on(us: &mut UserState, jobs: &mut dyn JobsAt, tid: Tid, to: u32) {
    loop {
        let taken = us.with_thread(tid, |t| {
            let room = t.exc_room.as_deref_mut()?;
            if room.depth <= to {
                return None;
            }
            room.depth = room.depth.saturating_sub(1);
            let depth = room.depth as usize;
            // (a level a delivery has used has no slot or object left to take)
            let slot = (room.slots.len() > depth)
                .then(|| room.slots.pop())
                .flatten();
            let ticket = (room.paid.len() > depth).then(|| room.paid.pop()).flatten();
            Some((room.job, slot, ticket))
        });
        let Some(Some((job, slot, ticket))) = taken else {
            return;
        };
        jobs.at(|j| j.credit(job, Resource::KernelBytes, SLOT_BYTES));
        if let Some(t) = ticket {
            unpay_object(&mut us.objs(), jobs, job, t);
        }
        drop(slot); // (freed with no lock held)
    }
}

/// The live threads a new channel on `target` covers, each with its room's depth now (0: none) (a list made with room for every live thread
/// there: NO_MEMORY). A frame of its own (KT13).
#[inline(never)]
fn in_reach(
    us: &UserState,
    jobs: &mut dyn JobsAt,
    target: Result<u64, kcore::job::JobId>,
) -> Result<ChunkVec<(Tid, u32)>, Status> {
    let n = reach_count(us, jobs, target);
    // (one per thread in reach: in blocks of at most the stated order, OD227 point 7)
    let mut tids: ChunkVec<(Tid, u32)> = ChunkVec::new();
    tids.try_reserve(n).map_err(|_| Status::NoMemory)?;
    let mut cur = Reach::new(jobs, target);
    while let Some((_, p)) = next_reach(us, jobs, &mut cur) {
        for t in p.lock().live_tids.iter() {
            if let Some(depth) =
                us.with_thread(*t, |r| r.exc_room.as_deref().map_or(0, |r| r.depth))
            {
                if tids.len() < n {
                    tids.push((*t, depth));
                }
            }
        }
    }
    Ok(tids)
}

/// A cursor over the processes a new channel on `target` covers (LGS3): the process `Ok(pid)` itself, once, or a walk of job `Err(j)`'s subtree
/// (`kcore::job::Walk`: pre-order of the jobs, by id in each, a job's lock per step; it holds a use of the job it stands on until its end).
enum Reach {
    One(Option<u64>),
    Sub(kcore::job::Walk),
}

impl Reach {
    fn new(jobs: &mut dyn JobsAt, target: Result<u64, kcore::job::JobId>) -> Reach {
        match target {
            Ok(t) => Reach::One(Some(t)),
            Err(j) => Reach::Sub(jobs.at(|l| l.walk(j))),
        }
    }
}

/// The next process the cursor reaches that is in the table (a member that is not, a process mid-teardown, is skipped).
fn next_reach<'a>(
    us: &'a UserState,
    jobs: &mut dyn JobsAt,
    cur: &mut Reach,
) -> Option<(u64, &'a Process)> {
    match cur {
        Reach::One(t) => t.take().and_then(|t| us.procs.get(&t).map(|p| (t, p))),
        Reach::Sub(w) => {
            while let Some(pid) = jobs.at(|l| l.walk_next(w)) {
                if let Some(p) = us.procs.get(&pid) {
                    return Some((pid, p));
                }
            }
            None
        }
    }
}

/// How many live threads a new channel on `target` covers. A frame of its own (KT13).
#[inline(never)]
fn reach_count(
    us: &UserState,
    jobs: &mut dyn JobsAt,
    target: Result<u64, kcore::job::JobId>,
) -> usize {
    let mut n = 0usize;
    let mut cur = Reach::new(jobs, target);
    while let Some((_, p)) = next_reach(us, jobs, &mut cur) {
        n = n.saturating_add(p.threads_alive());
    }
    n
}

/// Undo `cover`: a room it made goes again (and the thread object it made with it: the record forgets it), a room it deepened is as deep as before.
fn uncover<'a>(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    tids: impl Iterator<Item = &'a (Tid, u32)>,
) {
    for &(tid, before) in tids {
        if before == 0 {
            if let Some(Some(room)) = us.with_thread(tid, |t| t.exc_room.take()) {
                room_release(
                    &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut us.sec),
                    &us.shared.ktable,
                    jobs,
                    room,
                );
            }
            let objs = &us.reg;
            us.with_thread(tid, |t| {
                if t.obj.is_some_and(|o| !objs.is_alive(o)) {
                    t.obj = None;
                }
            });
        } else {
            room_shrink_on(us, jobs, tid, before);
        }
    }
}

/// The thread of an exception is stopped (its suspend count goes up and SUSPENDED is raised when it parks): the faulting thread calls this
/// **before** `deliver` sends the exception (P26).
pub fn stop_thread(us: &Shared, tid: Tid) {
    us.with_thread(tid, |t| {
        let _ = t.suspend_entry().stop_for_exception(false);
    });
}

/// `stop_thread` undone: no handler took the exception (the thread is about to end).
pub fn unstop_thread(us: &Shared, tid: Tid) {
    us.with_thread(tid, |t| {
        let released = t.suspend_mut().and_then(|s| s.release_exception());
        if released.is_some() && !t.suspend().is_some_and(|s| s.active()) {
            t.suspend_remove();
        }
    });
}

/// Let the thread of a retried exception go: its suspend count falls; returns whether it is parked and to be woken. SUSPENDED falls through the thread's
/// object's own lock inside the same `THREAD` hold (`THREAD` before `OBJ`: legal), so the word and the state change as one.
fn release_thread(us: &mut UserState, pid: u64, tid: Tid) -> bool {
    let parts = us.parts;
    let objs = &mut us.objs();
    // (SUSPENDED falls inside the thread's own hold, as `part_resume`'s does)
    let r = crate::part::with_thread(parts, tid, |t| {
        t.exc_pending = None;
        let s = t.suspend_mut()?;
        match s.release_exception() {
            Some(kcore::suspend::Resumed::Running { clear, wake }) => {
                t.suspend_remove();
                if clear {
                    if let Some(obj) = t.obj.filter(|_| t.part().pid() == pid) {
                        ipc::thread_set_suspended(objs, obj, false);
                    }
                }
                Some(wake)
            }
            _ => None,
        }
    });
    r.flatten().unwrap_or(false)
}

fn alive(p: Option<&Process>) -> bool {
    p.is_some_and(|p| p.exit_code().is_none() && p.killed().is_none())
}

/// Is `e` the exception its thread is stopped for, in a process that lives?
fn current(us: &UserState, e: &ExceptionObj) -> bool {
    alive(us.procs.get(&e.pid))
        && us.with_thread(e.tid, |t| t.exc_pending).flatten() == Some(e.serial)
}

/// Act on a decision for exception `e` (not yet resolved, its process alive).
fn resolve(us: &mut UserState, jobs: &mut dyn JobsAt, e: &ExceptionObj, how: u64) -> Resolved {
    let fault = Fault {
        kind: e.kind,
        pc: e.pc,
        address: e.address,
        cause: e.cause,
    };
    let kill = Resolved::Kill {
        pid: e.pid,
        code: abi::arch::fault::exit_code(e.kind),
    };
    match how {
        abi::exception::RETRY => {
            let wake = release_thread(us, e.pid, e.tid);
            // (the room the delivery used is made whole before the thread can fault again: T257)
            room_refill(us, jobs, e.tid);
            Resolved::Retry { tid: e.tid, wake }
        }
        abi::exception::NEXT => {
            room_refill(us, jobs, e.tid);
            if deliver(us, jobs, e.pid, e.tid, &fault, Some(e.level)) {
                Resolved::Passed
            } else {
                kill
            }
        }
        _ => kill,
    }
}

/// `exception_resume(exception, how)` (MANAGE on the exception): INVALID_ARGS for another `how`; BAD_STATE when it was resolved already or its
/// process has ended.
pub fn exception_resume(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    me: u64,
    h: u64,
    how: u64,
) -> Result<Resolved, Status> {
    if !matches!(
        how,
        abi::exception::RETRY | abi::exception::NEXT | abi::exception::KILL
    ) {
        return Err(Status::InvalidArgs);
    }
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let (obj, e) = ipc::exception_of(&us.reg, &caller.handles, Handle(h), Rights::MANAGE)?;
    if e.resolved || !current(us, &e) {
        return Err(Status::BadState);
    }
    ipc::exception_set_resolved(&mut us.objs(), obj);
    Ok(resolve(us, jobs, &e, how))
}

/// The last handle to an exception was closed without a decision: it is NEXT. `None` when it was resolved already or its process is gone.
pub fn exception_dropped(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    e: &ExceptionObj,
) -> Option<Resolved> {
    if e.resolved || !current(us, e) {
        return None;
    }
    Some(resolve(us, jobs, e, abi::exception::NEXT))
}

/// An exception object has gone (its last handle closed, or it was destroyed with what held it): without a decision it is NEXT
/// (`exception_dropped`); either way its thread's room, which it used, is made whole again (best effort, T257).
pub fn exception_gone(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    e: &ExceptionObj,
) -> Option<Resolved> {
    let r = exception_dropped(us, jobs, e);
    room_refill(us, jobs, e.tid);
    r
}

/// Which exception channel a call is about.
pub enum Target {
    Process(u64),
    Job(u64),
}

/// `process_exception_channel` / `job_exception_channel`: make the channel and give the caller its user end (a new handle, returned). A second
/// call while the first channel's user end is open is BAD_STATE; one whose user end has closed replaces it.
pub fn exception_channel(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    me: u64,
    target: Target,
) -> Result<u64, Status> {
    let (existing, job, serves) = exc_target(us, me, target)?;
    // (AC4: the channel's job may forbid channels: ACCESS_DENIED before any room is charged, so nothing is charged and undone; the channel is charged to the
    // payer it gives, T329)
    let payer = jobs
        .at(|j| j.admit(job, abi::deny::CHANNEL))
        .map_err(crate::job_status)?;
    // (every thread the channel covers holds the room for its exception from now on: made first, undone if the channel cannot be made, T257)
    cover_and_make(us, jobs, me, (existing, payer, serves))
}

/// The rooms, the channel, then the rooms of the threads that started meanwhile. A frame of its own (KT13).
#[inline(never)]
fn cover_and_make(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    me: u64,
    (existing, payer, serves): (Option<Handle>, Payer, Serves),
) -> Result<u64, Status> {
    let target = serves.map_err(|(j, _)| j);
    let made = cover(us, jobs, target)?;
    let end = exc_make(us, jobs, me, (existing, payer, serves))
        .inspect_err(|_| uncover(us, jobs, made.iter()))?;
    cover_late(us, jobs, target);
    Ok(end)
}

/// The threads that started between the first pass and the channel's install (OLF1: `thread_spawn` runs under its process's `PROC`, beside this
/// call): a spawn that took `PROC` before the install saw no channel and made no room, and is in the set this pass lists under the same lock; one that
/// takes it after sees the channel and makes its own. A refused room leaves that one thread's exceptions to the levels it has room for, and takes
/// nothing from the others. A frame of its own (KT13).
#[inline(never)]
fn cover_late(us: &mut UserState, jobs: &mut dyn JobsAt, target: Result<u64, kcore::job::JobId>) {
    let Ok(tids) = in_reach(us, jobs, target) else {
        return;
    };
    for &(tid, _) in tids.iter() {
        let _ = cover_one(us, jobs, tid, target);
    }
}

/// What an exception channel serves: a process (`Ok`), or a job and its one object (`Err`, JBO2: the job's end is the object's).
type Serves = Result<u64, (kcore::job::JobId, ObjId)>;

/// What an exception channel is made for: the target's current channel (whose user end must have closed), the job the channel is charged to,
/// and the process or the job it serves; with room made for the caller's handle first, so that the insert of `exc_make` cannot fail and strand the
/// user end (T248; a job's end is a field of the job's object, which needs no room). A frame of its own (KT13).
#[inline(never)]
fn exc_target(
    us: &mut UserState,
    me: u64,
    target: Target,
) -> Result<(Option<Handle>, kcore::job::JobId, Serves), Status> {
    let (existing, job, serves) = exc_of(us, me, target)?;
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    if caller.handles.held_ref().room() < 1 {
        return Err(Status::Quota);
    }
    if let Some(old) = existing {
        if !ipc::channel_peer_closed(&us.reg, &us.ktable, old) {
            return Err(Status::BadState);
        }
    }
    // (room for the handle is made first, so that the insert below cannot fail and strand the user end: T248)
    us.procs
        .get(&me)
        .ok_or(Status::BadState)?
        .handles
        .held_mut()
        .reserve(1)
        .map_err(|_| Status::NoMemory)?;
    Ok((existing, job, serves))
}

/// The target of an exception channel call (a process with EXCEPTION or a job with MANAGE; a process that is ending is BAD_STATE): its current channel, its job,
/// and the process (`Ok`) or the job and its object (`Err`): a job's end is read under its object's `OBJ` in the take that resolves the handle (JBO2).
fn exc_of(
    us: &UserState,
    me: u64,
    target: Target,
) -> Result<(Option<Handle>, kcore::job::JobId, Serves), Status> {
    match target {
        Target::Process(h) => exc_of_process(us, me, h),
        Target::Job(h) => exc_of_job(us, me, h),
    }
}

/// `exc_of` for a process (a frame of its own: KT13).
#[inline(never)]
fn exc_of_process(
    us: &UserState,
    me: u64,
    h: u64,
) -> Result<(Option<Handle>, kcore::job::JobId, Serves), Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let (_, tpid, terminated, _) = ipc::process_of(
        &us.reg,
        &caller.handles,
        Handle(h),
        ProcessRights::EXCEPTION,
    )?;
    let p = us.procs.get(&tpid).ok_or(Status::BadState)?;
    if terminated || p.exit_code().is_some() || p.killed().is_some() {
        return Err(Status::BadState);
    }
    let channel = p.lock().exc_channel;
    Ok((channel, p.job, Ok(tpid)))
}

/// `exc_of` for a job: its end read under its object's `OBJ` in the take that resolves the handle (a frame of its own: KT13).
#[inline(never)]
fn exc_of_job(
    us: &UserState,
    me: u64,
    h: u64,
) -> Result<(Option<Handle>, kcore::job::JobId, Serves), Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let (job, obj, exc) = ipc::job_exc_of(&us.reg, &caller.handles, Handle(h), Rights::MANAGE)?;
    Ok((exc, job, Err((job, obj))))
}

/// The exception channel, made: the caller gets its user end (a new handle, returned), the old channel's kernel end goes, and the target takes the
/// new one. A frame of its own (KT13).
#[inline(never)]
fn exc_make(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    me: u64,
    (existing, payer, serves): (Option<Handle>, Payer, Serves),
) -> Result<u64, Status> {
    let UserState {
        shared,
        sec: objs_sec,
        ..
    } = us;
    let crate::Shared {
        reg: objs_reg,
        ktable,
        procs,
        ..
    } = &**shared;
    let mut ktable_g = ktable.lock();
    let ktable: &mut kcore::handle::HandleTable = &mut ktable_g;
    let objs = &mut kcore::ipc::Kobjs::new(objs_reg, objs_sec);
    let (kernel_end, user_end) = exc_pair(objs, ktable, jobs, payer)?;
    if let Err((job, _)) = serves {
        watch_job_end(objs, ktable, (kernel_end, user_end), job)?;
    }
    let handle = exc_user_end(objs, ktable, procs, me, (kernel_end, user_end))?;
    exc_install(
        objs,
        (ktable, procs, jobs),
        (me, handle),
        (serves, existing, kernel_end),
    )?;
    Ok(handle.0)
}

/// `exc_make`'s install of the kernel's end: on the target process, or on its job (`job_install`); the old end it replaces goes after, now that the new one is in
/// place. A frame of its own (KT13).
#[inline(never)]
fn exc_install(
    objs: &mut Kobjs,
    (ktable, procs, jobs): (&mut HandleTable, &crate::ProcTable, &mut dyn JobsAt),
    (me, handle): (u64, Handle),
    (serves, existing, kernel_end): (Serves, Option<Handle>, Handle),
) -> Result<(), Status> {
    let old = match serves {
        Ok(tpid) => process_install(objs, ktable, procs, me, (tpid, handle, kernel_end))?,
        Err((_, obj)) => job_install(
            objs,
            ktable,
            procs,
            jobs,
            (me, handle),
            (obj, existing, kernel_end),
        )?,
    };
    // (the old channel's kernel end goes now that the new one is in place, after the target's lock is let go)
    if let Some(old) = old {
        let _ = ktable.close(objs, old);
    }
    Ok(())
}

/// `exc_make`'s install on a process: the new end stored under its `PROC`, the old one returned for the caller to close once that lock is let go. A
/// process whose teardown has begun since the handle was resolved (OLF3: a teardown takes no `OBJ0`; `-> Dead` under `PROC` comes before it takes the
/// ends) is BAD_STATE and undoes the channel: the kernel's end and the caller's new handle go. A frame of its own (KT13).
#[inline(never)]
fn process_install(
    objs: &mut Kobjs,
    ktable: &mut HandleTable,
    procs: &crate::ProcTable,
    me: u64,
    (tpid, handle, kernel_end): (u64, Handle, Handle),
) -> Result<Option<Handle>, Status> {
    if let Some(p) = procs.get(&tpid) {
        let mut g = p.lock();
        if p.aspace.life().state() != kcore::procstate::DEAD {
            return Ok(p.set_exc_channel(&mut g, Some(kernel_end)));
        }
    }
    let _ = ktable.close(objs, kernel_end);
    if let Some(p) = procs.get(&me) {
        let _ = p.handles.held_mut().close(objs, handle);
    }
    Err(Status::BadState)
}

/// `exc_make`'s install on a job (JBO2): the job's end is its object's, the new one stored in place of `existing` (the end `exc_target` tested, whose
/// user end closed, or none) in one take of the object's `OBJ`, the head's bit with it (a field, so nothing is allocated); the old end returned, for
/// the caller to close once that lock is let go. An object gone since the handle was resolved, or an end installed by another call since the test
/// (neither reached while the channel calls hold `OBJ0`), is BAD_STATE and undoes the channel: the kernel's end and the caller's new handle go. A frame
/// of its own (KT13).
#[inline(never)]
fn job_install(
    objs: &mut Kobjs,
    ktable: &mut HandleTable,
    procs: &crate::ProcTable,
    jobs: &mut dyn JobsAt,
    (me, handle): (u64, Handle),
    (obj, existing, kernel_end): (ObjId, Option<Handle>, Handle),
) -> Result<Option<Handle>, Status> {
    ipc::job_set_exc(objs, jobs.heads(), obj, (existing, Some(kernel_end))).inspect_err(|_| {
        let _ = ktable.close(objs, kernel_end);
        if let Some(p) = procs.get(&me) {
            let _ = p.handles.held_mut().close(objs, handle);
        }
    })
}

/// `exc_make`'s user end moved into the caller's table: its handle. The kernel's end goes on a refusal. A frame of its own (KT13).
#[inline(never)]
fn exc_user_end(
    objs: &mut Kobjs,
    ktable: &mut HandleTable,
    procs: &crate::ProcTable,
    me: u64,
    (kernel_end, user_end): (Handle, Handle),
) -> Result<Handle, Status> {
    let entry = ktable
        .remove_for_transfer(objs, user_end)
        .map_err(|_| Status::BadState)?;
    match procs
        .get(&me)
        .ok_or(Status::BadState)?
        .handles
        .held_mut()
        .insert(objs, entry.obj, entry.rights)
    {
        Ok(h) => Ok(h),
        Err(e) => {
            let _ = ktable.close(objs, kernel_end);
            Err(e)
        }
    }
}

/// KSC4: the job's exception channel is logged when its user end's last handle goes, so `reap_closed_job_channels` finds it without a look at every job's. Both
/// ends are closed on an error. A frame of its own (KT13).
#[inline(never)]
fn watch_job_end(
    objs: &mut ipc::Kobjs,
    ktable: &mut kcore::handle::HandleTable,
    (kernel_end, user_end): (Handle, Handle),
    job: kcore::job::JobId,
) -> Result<(), Status> {
    ipc::channel_watch_peer_close(
        objs,
        ktable,
        kernel_end,
        kcore::object::CLOSE_JOB_EXC,
        u64::from(job.index()),
    )
    .inspect_err(|_| {
        let _ = ktable.close(objs, kernel_end);
        let _ = ktable.close(objs, user_end);
    })
}

/// The new channel's two ends in the kernel's table, charged to `job`, the user end's queue keeping room for a full queue of messages so that an
/// exception is queued with nothing allocated (T257). Nothing is left on `Err`. A frame of its own (KT13).
#[inline(never)]
fn exc_pair(
    objs: &mut ipc::Kobjs,
    ktable: &mut kcore::handle::HandleTable,
    jobs: &mut dyn JobsAt,
    payer: Payer,
) -> Result<(Handle, Handle), Status> {
    // (AC4: the channel is charged to the job of the object it belongs to, through the payer its CHANNEL policy admitted: the charge asks it again, T329)
    let (kernel_end, user_end) =
        ipc::channel_create_in(objs, ktable, &mut Quota::new(jobs, payer))?;
    if let Err(e) = ipc::channel_reserve_queue(objs, ktable, user_end, jobs) {
        let _ = ktable.close(objs, kernel_end);
        let _ = ktable.close(objs, user_end);
        return Err(e);
    }
    Ok((kernel_end, user_end))
}

/// Is `obj` an exception object? (the kernel's cleanup of dead objects)
pub fn is_exception(us: &UserState, obj: ObjId) -> bool {
    ipc::is_kind(&us.reg, obj, abi::info::kind::EXCEPTION)
}

/// The job exception channels whose kernel end has lost its reader, as the scan finds them: every job with a channel whose user end is gone (KSC4: the
/// index `reap_closed_job_channels` takes them from replaced this look at every job; it stays as the oracle of the tests, and as the fallback should the log
/// have lost an entry).
pub fn closed_job_channels_scan(us: &UserState, jobs: &mut dyn JobsAt) -> Vec<kcore::job::JobId> {
    let mut v: Vec<kcore::job::JobId> = job_channels(us, jobs)
        .into_iter()
        .filter(|(_, h)| ipc::channel_peer_closed(&us.reg, &us.ktable, *h))
        .map(|(j, _)| j)
        .collect();
    v.sort();
    v
}

/// Every job's exception channel (the scan's list and the stall report's), a job at a time through [`job_end`]; the jobs whose head has no channel are
/// not looked at, and none at all when no job has one.
pub fn job_channels(us: &UserState, jobs: &mut dyn JobsAt) -> Vec<(kcore::job::JobId, Handle)> {
    let ids: Vec<kcore::job::JobId> = jobs.heads().with_channels().collect();
    ids.into_iter()
        .filter_map(|j| job_end(us, jobs, j).map(|(_, h)| (j, h)))
        .collect()
}

/// Job `j`'s object and its exception channel end (JBO2), for a caller that holds nothing that keeps the object alive (the reap, the scans): the object
/// read from the head under the ledger's lock (JBO1's scan rule) and let go, then the end under the object's `OBJ` (a dead or reused slot answers
/// nothing). One lock at a time.
fn job_end(us: &UserState, jobs: &mut dyn JobsAt, j: kcore::job::JobId) -> Option<(ObjId, Handle)> {
    if !jobs.heads().has_channel(j) {
        return None;
    }
    let obj = jobs.at(|l| l.heads().obj(j))?;
    Some((obj, ipc::job_exc(&us.reg, obj)?))
}

/// The job's object and its channel's kernel end, if its reader is gone (read through [`job_end`], the channel looked at after).
fn closed_channel_of(
    us: &UserState,
    jobs: &mut dyn JobsAt,
    j: kcore::job::JobId,
) -> Option<(ObjId, Handle)> {
    job_end(us, jobs, j).filter(|(_, h)| ipc::channel_peer_closed(&us.reg, &us.ktable, *h))
}

/// The kernel ends of job exception channels whose user end has closed: closed, so the channel and the job it is charged to can go (the kernel
/// calls this when objects have been destroyed). A process's own channel goes with the process. What a close leaves owed is paid by the caller's
/// installed dying list (ORG1, KW1). The registry counts the deaths of watched peers (`Shared::dead_peers_take`): one swap when none died, a look at
/// every job with a channel when some did.
pub fn reap_closed_job_channels(us: &mut UserState, jobs: &mut dyn JobsAt) {
    if us
        .objs()
        .shared()
        .dead_peers_take(kcore::object::CLOSE_JOB_EXC)
        == 0
    {
        return;
    }
    // (one job at a time, so that no list is made: this runs where nothing may be refused)
    let mut after: Option<kcore::job::JobId> = None;
    loop {
        let from = after.map_or(0, |a| a.index().saturating_add(1));
        let Some(j) = jobs.heads().next_with_channel(from) else {
            return;
        };
        after = Some(j);
        let Some((obj, h)) = closed_channel_of(us, jobs, j) else {
            continue;
        };
        let UserState {
            shared,
            sec: objs_sec,
            ..
        } = us;
        let crate::Shared {
            reg: objs_reg,
            ktable,
            ..
        } = &**shared;
        let mut ktable_g = ktable.lock();
        let ktable: &mut kcore::handle::HandleTable = &mut ktable_g;
        let objs = &mut kcore::ipc::Kobjs::new(objs_reg, objs_sec);
        // (JBO2: the end taken out of the job's object under its `OBJ` only if it is still the end whose peer closed (a replaced end is left), the head's
        // bit with it; closed after that lock is let go: the close takes the channel's own and credits the job)
        if ipc::job_take_exc(objs, jobs.heads(), obj, h) {
            // (KW1: a kernel end whose channel still queues messages frees them in bounded slices, which the caller pays: the installed list)
            let _ = ktable.close_bounded(objs, h);
        }
    }
}
