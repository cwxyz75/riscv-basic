//! The blocking syscalls, without the blocking (TS3d): what a wait checks before it sleeps, the test that ends the sleep, and how it reports when it
//! wakes. The kernel does the sleeping between the two halves (it registers the thread, blocks, and forgets the registration), so these run on the host.
//!
//! Every function takes `me`, the calling process, and the state it acts on; `interrupted` and `killed` are the kernel's facts about the calling
//! thread (a pending `thread_interrupt`, a kill), which the caller reads under the same lock.

use crate::{Reply, UserState};
use abi::limits::{MAX_MSG_BYTES, MAX_MSG_HANDLES};
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use alloc::vec::Vec;
use kcore::futex::{Buckets, FutexTable};
use kcore::ipc::{self, ReadError};
use kcore::job::Jobs;
use kcore::pagetable::PhysMem;
use kcore::usercopy::{copy_from_user_in, copy_to_user_verified, verify_writable_in};
use kcore::vmofam::MemAccess;

fn fail(s: Status) -> Reply {
    Err((s, None, None))
}

// ---- object_wait ----

/// What `object_wait` checks before it may sleep.
#[derive(Debug, PartialEq, Eq)]
pub struct ObjectWait {
    pub handle: Handle,
    pub mask: u32,
    pub deadline: u64,
}

/// `object_wait(handle, mask, deadline)`: the handle carries WAIT, and the mask is a non-empty set of waitable signals.
pub fn object_wait_check(us: &UserState, me: u64, a: [u64; 6]) -> Result<ObjectWait, Status> {
    let (handle, deadline) = (Handle(a[0]), a[2]);
    let p = us.procs.get(&me).ok_or(Status::BadState)?;
    if !p.handles.get(handle)?.rights.contains(Rights::WAIT) {
        return Err(Status::AccessDenied);
    }
    if a[1] > u64::from(u32::MAX) || a[1] == 0 || (a[1] as u32) & !abi::signals::WAITABLE != 0 {
        return Err(Status::InvalidArgs);
    }
    Ok(ObjectWait {
        handle,
        mask: a[1] as u32,
        deadline,
    })
}

/// The signal word of the process's handle (the error is BAD_HANDLE, WRONG_TYPE... as `signals_of` says; a handle that names nothing).
pub fn signals_of(us: &UserState, me: u64, h: Handle) -> Result<u32, Status> {
    let p = us.procs.get(&me).ok_or(Status::BadState)?;
    ipc::signals_of(&us.objs, &p.handles, h)
}

/// How `object_wait` reports once the sleep is over: the signals seen (an error if the handle went away), whether the thread was interrupted
/// (and took the flag), and the wait it made.
pub fn object_wait_report(
    seen: Result<u32, Status>,
    w: &ObjectWait,
    take_interrupt: impl FnOnce() -> bool,
) -> Reply {
    let seen = seen.map_err(|e| (e, None, None))?;
    if seen & w.mask != 0 {
        Ok((Some(u64::from(seen)), None))
    } else if w.deadline != 0 && take_interrupt() {
        Err((Status::Interrupted, Some(u64::from(seen)), None))
    } else {
        Err((Status::TimedOut, Some(u64::from(seen)), None))
    }
}

// ---- port_wait_many (`port_wait` is the system library's wrapper of it, OD158 (3)) ----

/// `port_wait_many(port, buffer, capacity, deadline, record_size)` (AB4, OF3): the handle, the buffer, the capacity (1 to `PORT_PACKETS_MAX`), the deadline and the
/// record size (`PORT_PACKET_MIN` to `PORT_PACKET_MAX_RECORD`: the versioned record's size, the stride of the records in the buffer), after the capacity and the size
/// are checked (INVALID_ARGS).
pub fn port_wait_many_check(a: [u64; 6]) -> Result<(Handle, u64, usize, u64, usize), Status> {
    let cap = usize::try_from(a[2]).map_err(|_| Status::InvalidArgs)?;
    if cap == 0 || cap > abi::limits::PORT_PACKETS_MAX {
        return Err(Status::InvalidArgs);
    }
    let rec = usize::try_from(a[4]).map_err(|_| Status::InvalidArgs)?;
    if !(abi::limits::PORT_PACKET_MIN..=abi::limits::PORT_PACKET_MAX_RECORD).contains(&rec) {
        return Err(Status::InvalidArgs);
    }
    Ok((Handle(a[0]), a[1], cap, a[3], rec))
}

/// One poll of the port for up to `cap` items, written as records of `rec` bytes at `buf` (`abi::port_packet`: the key, the signals observed, the kind and the
/// payload; the 48 bytes the kernel knows, then zeros up to `rec`). A record shorter than a user packet's (below `PORT_PACKET_BYTES`) has no room for its payload:
/// the call takes the signal packets before it and stops at a user packet, which stays queued (BUFFER_TOO_SMALL when it is the first). The buffer is verified
/// writable before anything is dequeued (INVALID_ARGS, nothing changes), and the records are written in the same locked step that dequeues them, so a packet
/// is never taken and then lost. The number of records written (0: nothing ready).
#[allow(clippy::too_many_arguments, clippy::arithmetic_side_effects)] // INVARIANT: cap is at most PORT_PACKETS_MAX and rec at most PORT_PACKET_MAX_RECORD (checked by `port_wait_many_check`)
pub fn port_poll_many<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    h: Handle,
    buf: u64,
    cap: usize,
    rec: usize,
) -> Result<usize, Status> {
    let p = us.procs.get_mut(&me).ok_or(Status::BadState)?;
    let len = cap * rec;
    verify_writable_in(p.aspace.held_mut(), mem, buf, len).map_err(|e| match e {
        // (MM9) a page of a pager's VMO that is not there: the kernel waits for it and the call says RETRY
        Status::Retry => Status::Retry,
        _ => Status::InvalidArgs,
    })?;
    // (one record, the system library's `port_wait`: no allocation, so never NO_MEMORY; T313)
    if cap == 1 {
        port_poll_one(us, mem, me, h, buf, rec)
    } else {
        port_poll_records(us, mem, me, h, buf, cap, rec)
    }
}

/// `port_poll_many` of more than one record, after the buffer was verified (a frame of its own: KT13).
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: cap records of rec bytes, as above
fn port_poll_records<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    h: Handle,
    buf: u64,
    cap: usize,
    rec: usize,
) -> Result<usize, Status> {
    let UserState { objs, procs, .. } = us;
    let p = procs.get_mut(&me).ok_or(Status::BadState)?;
    // (the buffer is reserved before the poll takes anything: NO_MEMORY consumes no packet, T248)
    let mut bytes: Vec<u8> = Vec::new();
    bytes
        .try_reserve_exact(
            cap.min(ipc::port_listed_in(objs, &p.handles, h)?)
                .saturating_mul(rec),
        )
        .map_err(|_| Status::NoMemory)?;
    let got = ipc::port_poll_many_in(
        objs,
        &p.handles,
        h,
        mem.jobs(),
        cap,
        rec >= abi::limits::PORT_PACKET_BYTES,
    )?;
    packet_records(&mut bytes, &got, rec);
    copy_to_user_verified(p.aspace.held_mut(), mem.mm(), buf, &bytes)?;
    Ok(got.len())
}

/// `port_poll_many` of one record (the system library's `port_wait`, T313), after the buffer was verified: `port_poll_one_in` gives what a poll of one would, and
/// the record is written from the stack, so nothing is allocated and the call is never NO_MEMORY (a frame of its own: KT13).
#[inline(never)]
fn port_poll_one<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    h: Handle,
    buf: u64,
    rec: usize,
) -> Result<usize, Status> {
    let UserState { objs, procs, .. } = us;
    let p = procs.get_mut(&me).ok_or(Status::BadState)?;
    let Some(item) = ipc::port_poll_one_in(
        objs,
        &p.handles,
        h,
        mem.jobs(),
        rec >= abi::limits::PORT_PACKET_BYTES,
    )?
    else {
        return Ok(0);
    };
    let mut bytes = [0u8; abi::limits::PORT_PACKET_BYTES];
    encode_record(&mut bytes, &item);
    // (the known part, or the first `rec` bytes of it; a longer record's tail is written as zeros from a fixed buffer, which allocates nothing)
    let known = rec.min(abi::limits::PORT_PACKET_BYTES);
    copy_to_user_verified(
        p.aspace.held_mut(),
        mem.mm(),
        buf,
        bytes.get(..known).unwrap_or(&bytes),
    )?;
    zero_tail(us, mem, me, buf, known, rec)?;
    Ok(1)
}

/// A record longer than the 48 bytes the kernel knows: its tail is written as zeros, from a fixed buffer (nothing is allocated; a frame of its own: KT13).
#[inline(never)]
fn zero_tail<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    buf: u64,
    known: usize,
    rec: usize,
) -> Result<(), Status> {
    let p = us.procs.get_mut(&me).ok_or(Status::BadState)?;
    let zeros = [0u8; 64];
    let mut at = known;
    while at < rec {
        let n = rec.saturating_sub(at).min(zeros.len());
        copy_to_user_verified(
            p.aspace.held_mut(),
            mem.mm(),
            buf.wrapping_add(at as u64),
            zeros.get(..n).unwrap_or(&zeros),
        )?;
        at = at.saturating_add(n);
    }
    Ok(())
}

/// One item as the 48-byte record the kernel knows (`abi::port_packet`).
#[allow(clippy::indexing_slicing)] // INVARIANT: the fields are constant ranges of the 48 bytes
fn encode_record(out: &mut [u8; abi::limits::PORT_PACKET_BYTES], item: &ipc::PortItem) {
    use abi::port_packet as pp;
    match item {
        ipc::PortItem::Signal { key, observed } => {
            out[pp::OFF_KEY..pp::OFF_KEY + 8].copy_from_slice(&key.to_le_bytes());
            out[pp::OFF_OBSERVED..pp::OFF_OBSERVED + 4].copy_from_slice(&observed.to_le_bytes());
            out[pp::OFF_KIND..pp::OFF_KIND + 4].copy_from_slice(&pp::SIGNAL.to_le_bytes());
        }
        ipc::PortItem::User { key, payload } => {
            out[pp::OFF_KEY..pp::OFF_KEY + 8].copy_from_slice(&key.to_le_bytes());
            out[pp::OFF_KIND..pp::OFF_KIND + 4].copy_from_slice(&pp::USER.to_le_bytes());
            out[pp::OFF_PAYLOAD..pp::OFF_PAYLOAD + pp::PAYLOAD_BYTES].copy_from_slice(payload);
        }
    }
}

/// `port_poll_many`'s records, into `bytes` (room for them was reserved): each `rec` bytes, the 48 the kernel knows and zeros after (or the first `rec` of them,
/// for a record below 48: only signal packets are written to one, and their payload is zero).
#[inline(never)]
fn packet_records(bytes: &mut Vec<u8>, got: &[ipc::PortItem], rec: usize) {
    for item in got {
        let mut one = [0u8; abi::limits::PORT_PACKET_BYTES];
        encode_record(&mut one, item);
        let n = rec.min(one.len());
        bytes.extend_from_slice(one.get(..n).unwrap_or(&one));
        bytes.resize(bytes.len().saturating_add(rec.saturating_sub(n)), 0);
    }
}

/// How `port_wait_many` reports: the count, else INTERRUPTED if the interrupt flag was taken, else TIMED_OUT.
pub fn port_wait_many_report(
    count: usize,
    deadline: u64,
    take_interrupt: impl FnOnce() -> bool,
) -> Reply {
    if count > 0 {
        return Ok((Some(count as u64), None));
    }
    if deadline != 0 && take_interrupt() {
        return fail(Status::Interrupted);
    }
    fail(Status::TimedOut)
}

// ---- futex_wait and futex_wake ----

/// What `futex_wait` decided before sleeping.
#[derive(Debug, PartialEq, Eq)]
pub enum FutexCheck {
    /// The thread is on the futex's queue: sleep until it is removed, a kill, an interrupt or the deadline.
    Sleep,
    /// Do not sleep: the call's result.
    Done(Status),
}

/// The word `futex_wait` is about: where it is in physical memory, resolved and made resident (L14).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct FutexWord {
    /// The user address (the futex's key, with the process).
    pub addr: u64,
    /// The physical address of the word's 32 bits.
    pub pa: u64,
    pub expected: u32,
    pub deadline: u64,
}

/// First half of `futex_wait(addr, expected, deadline)` (the big kernel lock held, and the memory locks, which are let go before the second
/// half): validate the arguments and translate the word, committing a lazily backed page, so that the word is in a frame. The frame cannot
/// go while the big lock is held (every unmap, decommit and teardown takes it), which is what keeps it from the second half's read.
pub fn futex_wait_resolve<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<FutexWord, Status> {
    let p = us.procs.get_mut(&me).ok_or(Status::BadState)?;
    futex_wait_resolve_in(p.aspace.held_mut(), mem, a)
}

/// `futex_wait_resolve` on an address space the caller holds the lock of (the quiet path of L19 has no `UserState`: it reaches the space through
/// the hart's record of its running process).
pub fn futex_wait_resolve_in<M: PhysMem>(
    space: &mut kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
) -> Result<FutexWord, Status> {
    let (addr, expected, deadline) = (a[0], a[1], a[2]);
    if expected > u64::from(u32::MAX) {
        return Err(Status::InvalidArgs);
    }
    let pa = kcore::usercopy::resolve_user_word_in(space, mem, addr)?;
    Ok(FutexWord {
        addr,
        pa,
        expected: expected as u32,
        deadline,
    })
}

/// Read the 32-bit word at physical address `pa` with one aligned 64-bit load (as `read_user_u32`: a store by another hart is seen whole).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: (pa & 4) * 8 is 0 or 32, below the shift width of a u64
fn read_word<M: PhysMem>(mem: &M, pa: u64) -> u32 {
    (mem.read_u64(pa & !7) >> ((pa & 4) * 8)) as u32
}

/// Second half: under the key's bucket lock (no memory lock held: `FUTEX` is before them), compare the word with `expected` and queue the
/// thread, one step, so that a wake after a user-mode store (which takes the same lock) is never lost. `who` is the thread's id.
pub fn futex_wait_enqueue<M: PhysMem, B: Buckets>(
    table: &FutexTable<B>,
    mem: &M,
    me: u64,
    who: u64,
    w: &FutexWord,
) -> FutexCheck {
    if w.deadline == 0 {
        // a poll: equal, and no time to wait (not queued)
        return FutexCheck::Done(
            if u64::from(read_word(mem, w.pa)) != u64::from(w.expected) {
                Status::ShouldWait
            } else {
                Status::TimedOut
            },
        );
    }
    match table.wait_if((me, w.addr), who, || read_word(mem, w.pa) == w.expected) {
        Ok(true) => FutexCheck::Sleep,
        Ok(false) => FutexCheck::Done(Status::ShouldWait), // the word changed: do not sleep
        // (KT9: the queue entry could not be made, so the thread is not asleep: a call that decides to sleep is where running out is reported)
        Err(_) => FutexCheck::Done(Status::NoMemory),
    }
}

/// `futex_wait` in one call, for the host tests (the kernel calls the halves, letting go of the memory locks between them).
#[allow(clippy::too_many_arguments)]
pub fn futex_wait_check<M: PhysMem, B: Buckets>(
    us: &mut UserState,
    table: &FutexTable<B>,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    who: u64,
    a: [u64; 6],
) -> Result<FutexCheck, Status> {
    let w = futex_wait_resolve(us, mem, me, a)?;
    Ok(futex_wait_enqueue(table, &mem.mm().mem, me, who, &w))
}

/// How `futex_wait` reports once the sleep is over: still in the table means the deadline (or a kill or an interrupt) ended it.
pub fn futex_wait_report<B: Buckets>(
    table: &FutexTable<B>,
    key: (u64, u64),
    who: u64,
    take_interrupt: impl FnOnce() -> bool,
) -> Reply {
    let timed_out = table.forget(key, who);
    if timed_out && take_interrupt() {
        fail(Status::Interrupted)
    } else if timed_out {
        fail(Status::TimedOut)
    } else {
        Ok((None, None))
    }
}

/// The lock word of a PI futex, resolved and made resident for writing (L23).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct PiWord {
    pub addr: u64,
    pub pa: u64,
}

/// First half of `futex_lock_pi` and `futex_unlock_pi` (the big kernel lock held, and the caller's `AS` lock and the memory locks, which are let go
/// before the second half): translate the word for writing, committing a page that is lazily backed or copy-on-write. The frame cannot go while
/// the big lock is held.
pub fn futex_pi_resolve<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    addr: u64,
) -> Result<PiWord, Status> {
    let p = us.procs.get_mut(&me).ok_or(Status::BadState)?;
    let pa = kcore::usercopy::resolve_user_word_for_write_in(p.aspace.held_mut(), mem, addr)?;
    Ok(PiWord { addr, pa })
}

/// `futex_pi_resolve` for a word whose page is mapped and writable now, or `None`: a lookup that allocates nothing and faults nothing in (T257: the
/// death of a PI futex's owner, which cannot be refused, tries this first).
pub fn futex_pi_word_present<M: PhysMem>(
    us: &UserState,
    mm: &kcore::Mm<M>,
    me: u64,
    addr: u64,
) -> Option<PiWord> {
    let p = us.procs.get(&me)?;
    let pa = kcore::usercopy::resolve_user_word_present(p.aspace.held_ref(), mm, addr)?;
    Some(PiWord { addr, pa })
}

/// The arguments of `futex_wake(addr, count)`, checked: the word's address and how many to wake. Nothing here touches shared state (L14: the
/// call runs without the big kernel lock).
pub fn futex_wake_args(a: [u64; 6]) -> Result<(u64, u64), Status> {
    let (addr, count) = (a[0], a[1]);
    if addr & 3 != 0 || addr < abi::user::BASE || addr.saturating_add(4) > abi::user::TOP {
        return Err(Status::InvalidArgs);
    }
    Ok((addr, count))
}

/// `futex_wake(addr, count)`: wake up to `count` sleepers on `addr` in process `me`, oldest first. `wake` is run on the thread ids taken from the
/// queue with the bucket lock still held. Returns how many.
pub fn futex_wake<B: Buckets>(
    table: &FutexTable<B>,
    me: u64,
    a: [u64; 6],
    wake: impl FnMut(&[u64]),
) -> Result<usize, Status> {
    let (addr, count) = futex_wake_args(a)?;
    table
        .wake_with((me, addr), count, wake)
        .map_err(|_| Status::NoMemory)
}

// ---- channel_call ----

/// What `channel_call` keeps between its request and its reply.
#[derive(Debug, PartialEq, Eq)]
pub struct Call {
    pub ch: Handle,
    pub txid: u32,
    pub rd_bytes: u64,
    pub rd_handles: u64,
    pub rd_max_bytes: usize,
    pub rd_max_handles: usize,
    pub deadline: u64,
}

#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: every caller passes a constant offset whose four or eight bytes lie inside the fixed-size record it just copied in (the longest, offset 48, is in a record of 56 bytes)
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as `le32`
fn le64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// `channel_call(channel, record)`, the request half (`caller` is the calling thread's id): read the record, check it, and send the request. `Err` is the call's result (nothing was
/// sent unless the error came after the send, which none does). `interrupted` is whether a `thread_interrupt` is pending (it ends the call before
/// anything is sent, so a retry sends one request, not two) and is taken here.
#[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)] // INVARIANT: nhandles <= MAX_MSG_HANDLES was checked first, so nhandles * 4 is small; the record read is of fixed size
pub fn channel_call_send<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    caller: u64,
    a: [u64; 6],
    take_interrupt: impl FnOnce(&mut crate::state::Threads, &mut usize) -> bool,
) -> Result<Call, Status> {
    channel_call_send_staged(us, mem, me, caller, a, None, take_interrupt)
}

/// `channel_call_send` with the request's bytes and handle words already copied in by the caller before it took the object lock (T215): `staged` is used in place
/// of the two copies (the record is read here as always, so every check and its order are unchanged).
#[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)] // INVARIANT: as `channel_call_send`
pub fn channel_call_send_staged<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    caller: u64,
    a: [u64; 6],
    staged: Option<crate::Staged>,
    take_interrupt: impl FnOnce(&mut crate::state::Threads, &mut usize) -> bool,
) -> Result<Call, Status> {
    let ch = Handle(a[0]);
    let UserState {
        objs,
        procs,
        threads,
        next_call,
        n_interrupts,
        ..
    } = us;
    let p = procs.get_mut(&me).ok_or(Status::BadState)?;
    let r = call_record(p, mem, a[1])?;
    // An interrupt already pending ends the call before anything is sent (a retry then sends one request, not two).
    if r.deadline != 0 && take_interrupt(threads, n_interrupts) {
        return Err(Status::Interrupted);
    }
    call_send((objs, threads, next_call), p, mem, (ch, caller), &r, staged)
}

/// Send `channel_call`'s request (after the record and the interrupt check): the rights, the bytes and handle words, the call's id, and the
/// write; then the caller is marked in a call. A frame of its own (KT13).
#[inline(never)]
fn call_send<M: PhysMem>(
    (objs, threads, next_call): (&mut ipc::Kobjs, &mut crate::state::Threads, &mut u64),
    p: &mut crate::Process,
    mem: &mut dyn MemAccess<M>,
    (ch, caller): (Handle, u64),
    r: &CallRecord,
    staged: Option<crate::Staged>,
) -> Result<Call, Status> {
    call_rights(objs, &p.handles, ch)?;
    let (call, txid) = call_write(objs, p, mem, (ch, caller), r, staged, next_call)?;
    // (from here until the call ends, a server that reads the request lends it the caller's priority: L22)
    if let Some(t) = threads.get_mut(&caller) {
        t.call = Some(call);
    }
    Ok(call_of(ch, txid, r))
}

/// The request of `call_send`, made (`call_message`) and written on `ch` (`send_call`): the call's id and its transaction id (the request's
/// first four bytes). A frame of its own (KT13).
#[inline(never)]
fn call_write<M: PhysMem>(
    objs: &mut ipc::Kobjs,
    p: &mut crate::Process,
    mem: &mut dyn MemAccess<M>,
    (ch, caller): (Handle, u64),
    r: &CallRecord,
    staged: Option<crate::Staged>,
    next_call: &mut u64,
) -> Result<(u64, u32), Status> {
    let (data, raw, call) = call_message(p, mem, r, staged, next_call)?;
    send_call(objs, p, mem.jobs(), ch, (&data, &raw), (caller, call))?;
    Ok((call, le32(&data, 0)))
}

/// The call a sent request waits on: its channel, its transaction id and where its reply goes.
#[inline(never)]
fn call_of(ch: Handle, txid: u32, r: &CallRecord) -> Call {
    Call {
        ch,
        txid,
        rd_bytes: r.rd_bytes,
        rd_handles: r.rd_handles,
        rd_max_bytes: r.rd_max_bytes,
        rd_max_handles: r.rd_max_handles,
        deadline: r.deadline,
    }
}

/// A `channel_call` record, read (`call_record`).
struct CallRecord {
    req_bytes: u64,
    req_handles: u64,
    nbytes: usize,
    nhandles: usize,
    rd_bytes: u64,
    rd_handles: u64,
    rd_max_bytes: usize,
    rd_max_handles: usize,
    deadline: u64,
}

/// The `channel_call` record at `ptr` (a bad pointer is the first error), with its sizes checked. A frame of its own (KT13).
#[inline(never)]
fn call_record<M: PhysMem>(
    p: &mut crate::Process,
    mem: &mut dyn MemAccess<M>,
    ptr: u64,
) -> Result<CallRecord, Status> {
    let rec = copy_from_user_in(p.aspace.held_mut(), mem, ptr, abi::CHANNEL_CALL_ARGS_BYTES)?;
    let r = CallRecord {
        req_bytes: le64(&rec, 0),
        req_handles: le64(&rec, 8),
        nbytes: le32(&rec, 16) as usize,
        nhandles: le32(&rec, 20) as usize,
        rd_bytes: le64(&rec, 24),
        rd_handles: le64(&rec, 32),
        rd_max_bytes: (le32(&rec, 40) as usize).min(MAX_MSG_BYTES),
        rd_max_handles: (le32(&rec, 44) as usize).min(MAX_MSG_HANDLES),
        deadline: le64(&rec, 48),
    };
    if r.nbytes > MAX_MSG_BYTES || r.nhandles > MAX_MSG_HANDLES {
        return Err(Status::TooBig);
    }
    if r.nbytes < 4 {
        return Err(Status::InvalidArgs);
    }
    Ok(r)
}

/// The call's channel handle carries READ and WRITE (a non-channel handle still reports WRONG_TYPE first).
#[inline(never)]
fn call_rights(
    objs: &ipc::Kobjs,
    handles: &kcore::handle::HandleTable,
    ch: Handle,
) -> Result<(), Status> {
    let entry = handles.get(ch)?;
    if !(entry.rights.contains(Rights::READ) && entry.rights.contains(Rights::WRITE)) {
        if !matches!(objs.get(entry.obj), Some(ipc::KObj::Channel(_))) {
            return Err(Status::WrongType);
        }
        return Err(Status::AccessDenied);
    }
    Ok(())
}

/// The request's bytes and handle words (`call_bytes`, `call_handle_words`), and the call's id, taken between them. A frame of its own (KT13).
#[inline(never)]
fn call_message<M: PhysMem>(
    p: &mut crate::Process,
    mem: &mut dyn MemAccess<M>,
    r: &CallRecord,
    staged: Option<crate::Staged>,
    next_call: &mut u64,
) -> Result<(Vec<u8>, Vec<u8>, u64), Status> {
    let (data, raw) = call_bytes(p, mem, r, staged)?;
    let call = *next_call;
    *next_call = next_call.wrapping_add(1);
    let raw = call_handle_words(p, mem, r, raw)?;
    Ok((data, raw, call))
}

/// The request's bytes, and its handle words when the caller staged them (T215: used when they are what the record says), else copied in now
/// (the handle words then empty: `call_handle_words` copies them). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: nhandles <= MAX_MSG_HANDLES was checked by `call_record`
#[inline(never)]
fn call_bytes<M: PhysMem>(
    p: &mut crate::Process,
    mem: &mut dyn MemAccess<M>,
    r: &CallRecord,
    staged: Option<crate::Staged>,
) -> Result<(Vec<u8>, Vec<u8>), Status> {
    Ok(match staged {
        Some(st) if st.data.len() == r.nbytes && st.handles.len() == r.nhandles * 8 => {
            (st.data, st.handles)
        }
        _ => (
            copy_from_user_in(p.aspace.held_mut(), mem, r.req_bytes, r.nbytes)?,
            Vec::new(),
        ),
    })
}

/// The request's handle words: `raw` when it has them, else copied in now.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: nhandles <= MAX_MSG_HANDLES was checked by `call_record`
#[inline(never)]
fn call_handle_words<M: PhysMem>(
    p: &mut crate::Process,
    mem: &mut dyn MemAccess<M>,
    r: &CallRecord,
    raw: Vec<u8>,
) -> Result<Vec<u8>, Status> {
    if raw.is_empty() && r.nhandles != 0 {
        copy_from_user_in(p.aspace.held_mut(), mem, r.req_handles, r.nhandles * 8)
    } else {
        Ok(raw)
    }
}

/// Write the call's request on `ch`, as call `call` of thread `caller`.
#[inline(never)]
fn send_call(
    objs: &mut ipc::Kobjs,
    p: &mut crate::Process,
    jobs: &mut Jobs,
    ch: Handle,
    (data, raw): (&[u8], &[u8]),
    (caller, call): (kcore::sched::Tid, u64),
) -> Result<(), Status> {
    ipc::channel_write_from(
        objs,
        &mut p.handles,
        ch,
        data,
        &crate::handle_list(raw)?,
        jobs,
        Some((caller, call)),
    )?;
    Ok(())
}

/// The test that ends a call's sleep: the thread was killed or interrupted, or a reply with its transaction id (or the peer closing) is there.
/// A thread that is not a user thread, or a process that is gone, ends it too.
pub fn channel_call_ready(us: &UserState, me: u64, c: &Call, interrupted: bool) -> bool {
    let Some(p) = us.procs.get(&me) else {
        return true;
    };
    if p.killed.is_some() || interrupted {
        return true;
    }
    !matches!(
        ipc::channel_peek(
            &us.objs,
            &p.handles,
            c.ch,
            Some(c.txid),
            c.rd_max_bytes,
            c.rd_max_handles
        ),
        Err(ReadError::Status(Status::ShouldWait))
    )
}

/// `channel_call`, the reply half: copy out the reply with the call's transaction id and then take it (peek, copy, commit, OD161: the destinations
/// are checked first and a failed copy takes nothing, so the reply stays queued), or report TIMED_OUT, BUFFER_TOO_SMALL... An interrupt that ended
/// the wait reports INTERRUPTED (the request stays queued).
pub fn channel_call_reply<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    c: &Call,
    take_interrupt: impl FnOnce(&mut crate::state::Threads, &mut usize) -> bool,
) -> Reply {
    channel_call_reply_deferred(us, mem, me, c, &mut None, false, take_interrupt)
}

/// `channel_call_reply` that, when `defer_out` is set and the reply is `OUTSIDE_COPY_MIN` bytes or more, leaves the reply claimed in `deferred`
/// for the caller to copy out after it let the object lock go and then commit (T215, OD161): the destinations were checked and the bytes
/// copied, nothing is taken yet.
#[allow(clippy::too_many_arguments)]
pub fn channel_call_reply_deferred<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    c: &Call,
    deferred: &mut Option<crate::Deferred>,
    defer_out: bool,
    take_interrupt: impl FnOnce(&mut crate::state::Threads, &mut usize) -> bool,
) -> Reply {
    let UserState {
        objs,
        procs,
        threads,
        n_interrupts,
        ..
    } = us;
    objs.clear_dequeued_calls(); // (the reply is read here, not by a server: a note an earlier read left must not be attributed to a later one, L22)
    let Some(p) = procs.get_mut(&me) else {
        return fail(Status::BadState);
    };
    let out = call_reply_read(objs, p, mem, c, deferred, defer_out);
    match out {
        Err((Status::TimedOut, ..)) if c.deadline != 0 && take_interrupt(threads, n_interrupts) => {
            fail(Status::Interrupted)
        }
        other => other,
    }
}

/// `channel_call_reply_deferred`'s peek and read of the reply (peek, copy, commit, OD161: a copy that fails leaves the reply queued, and the call
/// reports the copy's status; nothing there yet is TIMED_OUT). A frame of its own (KT13).
#[inline(never)]
fn call_reply_read<M: PhysMem>(
    objs: &mut ipc::Kobjs,
    p: &mut crate::Process,
    mem: &mut dyn MemAccess<M>,
    c: &Call,
    deferred: &mut Option<crate::Deferred>,
    defer_out: bool,
) -> Reply {
    let crate::Process {
        handles: ph,
        aspace: pa,
        ..
    } = p;
    match ipc::channel_peek(
        objs,
        ph,
        c.ch,
        Some(c.txid),
        c.rd_max_bytes,
        c.rd_max_handles,
    ) {
        // (peek, copy, commit, OD161: a copy that fails leaves the reply queued, and the call reports the copy's status)
        Ok(_) => crate::read_message(
            objs,
            ph,
            pa.held_mut(),
            mem,
            c.ch,
            Some(c.txid),
            c.rd_bytes,
            c.rd_max_bytes,
            c.rd_handles,
            c.rd_max_handles,
            defer_out,
            deferred,
        ),
        Err(ReadError::TooSmall { bytes, handles }) => Err((
            Status::BufferTooSmall,
            Some(bytes as u64),
            Some(handles as u64),
        )),
        Err(ReadError::Status(Status::ShouldWait)) => Err((Status::TimedOut, None, None)),
        Err(ReadError::Status(st)) => Err((st, None, None)),
    }
}
