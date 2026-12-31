//! The blocking syscalls, without the blocking (TS3d): what a wait checks before it sleeps, the test that ends the sleep, and how it reports when it
//! wakes. The kernel does the sleeping between the two halves (it registers the thread, blocks, and forgets the registration), so these run on the host.
//!
//! Every function takes `me`, the calling process, and the state it acts on; `interrupted` and `killed` are the kernel's facts about the calling
//! thread (a pending `thread_interrupt`, a kill), which the caller reads under the same lock.

use crate::{Handles, Reply, Shared};
use abi::limits::{MAX_MSG_BYTES, MAX_MSG_HANDLES};
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use alloc::vec::Vec;
use kcore::futex::{Buckets, FutexTable, Key, Mapped};
use kcore::ipc::{self, ReadError};
#[allow(unused_imports)]
use kcore::job::JobsAt;
use kcore::pagetable::PhysMem;
use kcore::usercopy::{copy_from_user_in, copy_to_user_verified_in, verify_writable_in};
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
    /// The byte count the wait carries (D32, `object_wait_bytes`; 0: none, `object_wait`): READABLE in `mask` means at least this many bytes are queued.
    pub min: u64,
}

/// `object_wait(handle, mask, deadline)`: the handle carries WAIT, and the mask is a non-empty set of waitable signals.
pub fn object_wait_check(
    handles: &dyn kcore::hview::Lookup,
    a: [u64; 6],
) -> Result<ObjectWait, Status> {
    let (handle, deadline) = (Handle(a[0]), a[2]);
    ipc::resolve_entry(handles, handle, Rights::WAIT)?;
    if a[1] > u64::from(u32::MAX) || a[1] == 0 || (a[1] as u32) & !abi::signals::WAITABLE != 0 {
        return Err(Status::InvalidArgs);
    }
    Ok(ObjectWait {
        handle,
        mask: a[1] as u32,
        deadline,
        min: 0,
    })
}

/// `object_wait_bytes(handle, mask, deadline, bytes)` (D32): `object_wait`'s checks, then `bytes` (1 to `u32::MAX`) and READABLE in the mask (INVALID_ARGS). That the object is a
/// socket end is the kernel's look at the object (WRONG_TYPE).
pub fn object_wait_bytes_check(
    handles: &dyn kcore::hview::Lookup,
    a: [u64; 6],
) -> Result<ObjectWait, Status> {
    let w = object_wait_check(handles, a)?;
    // (a count says how many bytes are queued, which the SOCKET topic reports to INSPECT: READ as well as WAIT, as `socket_set_watermark` needs READ)
    ipc::resolve_entry(handles, w.handle, Rights::READ)?;
    let min = u32::try_from(a[3]).map_err(|_| Status::InvalidArgs)?;
    if min == 0 || w.mask & abi::signals::READABLE == 0 || a[4] & !abi::wait_flags::ALL != 0 {
        return Err(Status::InvalidArgs);
    }
    let capped = if a[4] & abi::wait_flags::CAPPED != 0 {
        kcore::object::CAPPED
    } else {
        0
    };
    Ok(ObjectWait {
        min: u64::from(min) | capped,
        ..w
    })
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

/// `channel_reply_wait`'s record (IPF1, OD364, `abi::reply_wait`) as the arguments of its two halves: a `channel_write`'s and a `port_wait_many`'s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyWait {
    /// `channel_write(ch, bytes, nbytes, handles, nhandles)`.
    pub write: [u64; 6],
    /// The reply id of the V2 record (CALL2): non-zero, the write half is `channel_reply(ch, reply_id, bytes, nbytes, handles, nhandles)` (`reply_args`); zero
    /// (and always for a V1 record, whose tail the kernel reads as zero), a `channel_write`.
    pub reply_id: u64,
    /// `port_wait_many(port, buffer, capacity, deadline, record_size)`.
    pub wait: [u64; 6],
}

/// The write half of a record whose `reply_id` is not zero, as `channel_reply`'s arguments.
impl ReplyWait {
    pub fn reply_args(&self) -> [u64; 6] {
        let w = self.write;
        [w[0], self.reply_id, w[1], w[2], w[3], w[4]]
    }
}

/// The record's bytes `raw` (at least `reply_wait::BYTES_V2` of them: `versioned_finish` made them that long) as [`ReplyWait`].
pub fn reply_wait_args(raw: &[u8]) -> ReplyWait {
    use abi::reply_wait as r;
    let word = |i: usize| {
        raw.get(i.saturating_mul(8)..)
            .and_then(|t| t.first_chunk::<8>())
            .map_or(0, |b| u64::from_le_bytes(*b))
    };
    ReplyWait {
        write: [
            word(r::CHANNEL),
            word(r::BYTES),
            word(r::NBYTES),
            word(r::HANDLES),
            word(r::NHANDLES),
            0,
        ],
        reply_id: word(r::REPLY_ID),
        wait: [
            word(r::PORT),
            word(r::BUFFER),
            word(r::CAPACITY),
            word(r::DEADLINE),
            word(r::RECORD_SIZE),
            0,
        ],
    }
}

/// The record read from the caller's memory (a versioned `(ptr, size)` record: INVALID_ARGS for a bad size or pointer, NOT_SUPPORTED for a tail that is
/// not zero).
pub fn reply_wait_record<M: PhysMem>(
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    ptr: u64,
    size: u64,
) -> Result<ReplyWait, Status> {
    let raw = kcore::usercopy::read_versioned_in(
        space,
        mem,
        ptr,
        size,
        abi::reply_wait::BYTES_V1,
        abi::reply_wait::BYTES_V2,
    )?;
    Ok(reply_wait_args(&raw))
}

/// One poll of the port for up to `cap` items, written as records of `rec` bytes at `buf` (`abi::port_packet`: the key, the signals observed, the kind and the
/// payload; the 48 bytes the kernel knows, then zeros up to `rec`). A record shorter than a user packet's (below `PORT_PACKET_BYTES`) has no room for its payload:
/// the call takes the signal packets before it and stops at a user packet, which stays queued (BUFFER_TOO_SMALL when it is the first). The buffer is verified
/// writable before anything is taken (INVALID_ARGS, nothing changes), and the poll (`ipc::port_poll_with`, the hot poll over the registry's own view) takes the
/// items out, the records are written, and only then are the items taken for good: a write that fails puts them back, so a packet is never taken and lost. The
/// caller's handle table is only looked at (no `HT`). The number of records written (0: nothing ready).
#[allow(clippy::too_many_arguments, clippy::arithmetic_side_effects)] // INVARIANT: cap is at most PORT_PACKETS_MAX and rec at most PORT_PACKET_MAX_RECORD (checked by `port_wait_many_check`), and a round is at most POLL_ROUND records
pub fn port_poll_many<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    handles: &dyn kcore::hview::Lookup,
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    h: Handle,
    buf: u64,
    cap: usize,
    rec: usize,
) -> Result<usize, Status> {
    let len = cap * rec;
    verify_writable_in(space, mem, buf, len).map_err(|e| match e {
        // (MM9) a page of a pager's VMO that is not there: its need is posted, and the kernel waits for it and makes the call again
        e if e == crate::refuse() => e,
        _ => Status::InvalidArgs,
    })?;
    ipc::port_poll_with(
        objs,
        handles,
        h,
        (cap, rec >= abi::limits::PORT_PACKET_BYTES),
        mem,
        |items, done, mem| {
            write_records(items, rec, &mut |at, bytes| {
                let to = buf + (done * rec + at) as u64;
                copy_to_user_verified_in(space, mem, to, bytes)
            })
        },
        |mem| mem.ledger(),
    )
}

/// Where a round's records go: `put(at, bytes)` writes `bytes` at `at` from the round's first record.
pub type Put<'a> = dyn FnMut(usize, &[u8]) -> Result<(), Status> + 'a;

/// One round of a poll's records, from the stack (WN4): each `rec` bytes, the 48 the kernel knows and zeros after (or the first `rec` of them, for a
/// record below 48: only signal packets are written to one, and their payload is zero). Records of up to 48 bytes go in one piece; a longer one is its
/// 48 bytes and then its zeros. A round holds at most `POLL_ROUND` items. Public for the kernel's hot `port_wait`.
pub fn write_records(items: &[ipc::PortItem], rec: usize, put: &mut Put<'_>) -> Result<(), Status> {
    if rec <= abi::limits::PORT_PACKET_BYTES {
        write_short(items, rec, put)
    } else {
        write_long(items, rec, put)
    }
}

/// [`write_records`] of records of up to 48 bytes (a frame of its own: KT13).
#[inline(never)]
fn write_short(items: &[ipc::PortItem], rec: usize, put: &mut Put<'_>) -> Result<(), Status> {
    let mut bytes = [0u8; ipc::hot::POLL_ROUND * abi::limits::PORT_PACKET_BYTES];
    let len = fill_short(items, rec, &mut bytes);
    put(0, bytes.get(..len).unwrap_or(&bytes))
}

/// The records of [`write_short`] encoded into `bytes`: how many bytes they take.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: at most POLL_ROUND records of at most 48 bytes
#[inline(never)]
fn fill_short(items: &[ipc::PortItem], rec: usize, bytes: &mut [u8]) -> usize {
    let mut len = 0;
    for item in items {
        let mut one = [0u8; abi::limits::PORT_PACKET_BYTES];
        encode_record(&mut one, item);
        if let (Some(to), Some(from)) = (bytes.get_mut(len..len + rec), one.get(..rec)) {
            to.copy_from_slice(from);
            len += rec;
        }
    }
    len
}

/// The zeros of a long record's tail.
static ZEROS: [u8; abi::limits::PORT_PACKET_MAX_RECORD] = [0; abi::limits::PORT_PACKET_MAX_RECORD];

/// [`write_records`] of records above 48 bytes (a frame of its own: KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: at most POLL_ROUND records of at most PORT_PACKET_MAX_RECORD bytes, above 48
#[inline(never)]
fn write_long(items: &[ipc::PortItem], rec: usize, put: &mut Put<'_>) -> Result<(), Status> {
    for (i, item) in items.iter().enumerate() {
        let mut one = [0u8; abi::limits::PORT_PACKET_BYTES];
        encode_record(&mut one, item);
        let at = i * rec;
        put(at, &one)?;
        let tail = rec - one.len();
        put(at + one.len(), ZEROS.get(..tail).unwrap_or(&ZEROS))?;
    }
    Ok(())
}

/// One item as the 48-byte record the kernel knows (`abi::port_packet`). Public for the kernel's hot `port_wait` (OSP4 part 3), which writes the same records.
#[allow(clippy::indexing_slicing)] // INVARIANT: the fields are constant ranges of the 48 bytes
pub fn encode_record(out: &mut [u8; abi::limits::PORT_PACKET_BYTES], item: &ipc::PortItem) {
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
    /// The thread is on the futex's queue: sleep until it is removed, a kill, an interrupt or the deadline. The key is what `futex_wait_report` and the
    /// sleep's test need (a requeue may have moved the thread to another futex: its node says where it is, and the key it queued on says whether it moved).
    Sleep { key: Key },
    /// Do not sleep: the call's result.
    Done(Status),
}

/// The flags word of a futex call, parsed (`abi::futex_flags`).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct FutexFlags {
    /// SHARED: the futex is the VMO and the offset, not the process and the address.
    pub shared: bool,
    /// The bitset: every bit unless the call said BITSET.
    pub mask: u32,
}

/// Parse a flags word. A bit that is not defined (or BITSET where the call has no bitset) is INVALID_ARGS; with BITSET, `bitset` is a non-zero 32-bit
/// number, else it is not looked at.
pub fn futex_flags(flags: u64, bitset: u64, bitset_allowed: bool) -> Result<FutexFlags, Status> {
    use abi::futex_flags as f;
    if flags & !f::ALL != 0 || (!bitset_allowed && flags & f::BITSET != 0) {
        return Err(Status::InvalidArgs);
    }
    let shared = flags & f::SHARED != 0;
    if flags & f::BITSET == 0 {
        return Ok(FutexFlags {
            shared,
            mask: kcore::futex::ALL_BITS,
        });
    }
    if bitset == 0 || bitset > u64::from(u32::MAX) {
        return Err(Status::InvalidArgs);
    }
    Ok(FutexFlags {
        shared,
        mask: bitset as u32,
    })
}

/// The word's address is 4-aligned and in the user range (every futex call).
fn check_word_addr(addr: u64) -> Result<(), Status> {
    if addr & 3 != 0 || addr < abi::user::BASE || addr.saturating_add(4) > abi::user::TOP {
        return Err(Status::InvalidArgs);
    }
    Ok(())
}

/// What a call needs of the mapping of a **shared** futex word (OF4).
#[derive(Clone, Copy)]
struct Need {
    /// The word is read by the call (INVALID_ARGS if it cannot be).
    read: bool,
    /// The word may be written by the caller: a wake, a requeue, a PI lock or unlock (ACCESS_DENIED: only a process that can write the word may wake the
    /// sleepers of it, OD151).
    write: bool,
    /// The call compares or stores the word through its frame: the VMO's pages must be its own (BAD_STATE: a private, SNAPSHOT or copy-on-write mapping can
    /// have a frame replaced under the word, so that a sleeper and a waker would be on two words). A wake names the sleepers by the key and needs no frame, so
    /// a child made of the VMO after a sleeper queued can never strand it.
    stable: bool,
}

/// The mapping a shared futex word at `addr` lies in: there is one (INVALID_ARGS).
#[inline(never)]
fn shared_region(
    space: &kcore::aspace::AddressSpace,
    addr: u64,
) -> Result<kcore::aspace::FutexMap, Status> {
    check_word_addr(addr)?;
    space.futex_region(addr).ok_or(Status::InvalidArgs)
}

/// The mapping `m` of a shared futex word, checked against what the call `need`s of it, in the order the arguments, the rights, the state.
#[inline(never)] // (a frame of its own: the family's section is held for the one question, and the callers stay within the frame budget)
fn shared_check<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    m: &kcore::aspace::FutexMap,
    need: Need,
) -> Result<(), Status> {
    if need.read && !m.perms.read {
        return Err(Status::InvalidArgs);
    }
    if need.write && !m.perms.write {
        return Err(Status::AccessDenied);
    }
    if need.stable && !mem.fam_keyed(m.vmo, m.fam).vmos.futex_stable(m.vmo.id) {
        return Err(Status::BadState);
    }
    Ok(())
}

fn shared_mapping<M: PhysMem>(
    space: &kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    addr: u64,
    need: Need,
) -> Result<Mapped, Status> {
    let r = shared_region(space, addr)?;
    shared_check(mem, &r, need)?;
    Ok(Mapped {
        vmo: r.vmo,
        vmo_page: r.vmo_page,
        start: r.start,
    })
}

/// The word `futex_wait` is about: where it is in physical memory, resolved and made resident (L14).
#[derive(Debug, Clone)]
pub struct FutexWord {
    /// The user address.
    pub addr: u64,
    /// The futex: the process and the address, or (SHARED) the VMO and the offset.
    pub key: Key,
    /// The physical address of the word's 32 bits.
    pub pa: u64,
    pub expected: u32,
    pub deadline: u64,
    /// The bits the sleeper answers to (`futex_wake`'s bitset).
    pub mask: u32,
}

/// First half of `futex_wait(addr, expected, deadline, flags, bitset)` (the memory locks, which are let go before the second
/// half): validate the arguments and translate the word, committing a lazily backed page, so that the word is in a frame. The frame cannot
/// go while the caller holds its space's `AS` (every removal or change of a translation takes it), which is what keeps it
/// for the second half's read; a SNAPSHOT made meanwhile fences the source's writes until its walk has had this `AS`, so no new frame is written first. A shared key needs no lock beyond that and the VMO's family's (IPF3): the region names the VMO, whose id is never used
/// again (CNT1), and `futex_stable` answers for the call's own instant (OD270: a child made after does not unmake a sleeper).
pub fn futex_wait_resolve<M: PhysMem>(
    us: &Shared,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<FutexWord, Status> {
    if !us.procs.contains_key(&me) {
        return Err(Status::BadState);
    }
    futex_wait_resolve_in(spaces.get_mut(me), mem, me, a)
}

/// The futex a wait is on: a shared wait's key is made from its mapping (readable, stable), a private one's from the process and the address. A frame of its
/// own (KT13).
#[inline(never)]
fn wait_key<M: PhysMem>(
    space: &mut kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    addr: u64,
    shared: bool,
) -> Result<Key, Status> {
    let mapped = if shared {
        shared_mapping(
            space,
            mem,
            addr,
            Need {
                read: true,
                write: false,
                stable: true,
            },
        )?
    } else {
        Mapped {
            vmo: kcore::aspace::VmoRef::NONE,
            vmo_page: 0,
            start: 0,
        }
    };
    Ok(kcore::futex::key_of(shared, me, addr, &mapped))
}

/// `futex_wait_resolve` on an address space the caller holds the lock of (the quiet path of L19 has no `UserState`: it reaches the space through
/// the hart's record of its running process).
pub fn futex_wait_resolve_in<M: PhysMem>(
    space: &mut kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<FutexWord, Status> {
    let (addr, expected, deadline) = (a[0], a[1], a[2]);
    let fl = futex_flags(a[3], a[4], true)?;
    if expected > u64::from(u32::MAX) {
        return Err(Status::InvalidArgs);
    }
    let key = wait_key(space, mem, me, addr, fl.shared)?;
    let pa = kcore::usercopy::resolve_user_word_in(space, mem, addr)?;
    Ok(FutexWord {
        addr,
        key,
        pa,
        expected: expected as u32,
        deadline,
        mask: fl.mask,
    })
}

/// Read the 32-bit word at physical address `pa` with one aligned 64-bit load (as `read_user_u32`: a store by another hart is seen whole).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: (pa & 4) * 8 is 0 or 32, below the shift width of a u64
fn read_word<M: PhysMem>(mem: &M, pa: u64) -> u32 {
    (mem.read_u64(pa & !7) >> ((pa & 4) * 8)) as u32
}

/// Second half: under the key's bucket lock (no memory lock held: `FUTEX` is before them), compare the word with `expected` and queue the
/// thread, one step, so that a wake after a user-mode store (which takes the same lock) is never lost. `node` is the thread's own futex node, **armed** for it
/// (`FutexNode::arm`): queueing allocates nothing, so a wait that decides to sleep is never refused for want of memory (NR10).
pub fn futex_wait_enqueue<M: PhysMem, B: Buckets>(
    table: &FutexTable<B>,
    mem: &M,
    node: &kcore::futex::FutexNode,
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
    if table.enqueue_if(w.key, w.mask, node, || read_word(mem, w.pa) == w.expected) {
        FutexCheck::Sleep { key: w.key }
    } else {
        FutexCheck::Done(Status::ShouldWait) // the word changed: do not sleep
    }
}

/// `futex_wait` in one call, for the host tests (the kernel calls the halves, letting go of the memory locks between them).
#[allow(clippy::too_many_arguments)]
pub fn futex_wait_check<M: PhysMem, B: Buckets>(
    (us, spaces): (&Shared, &mut crate::Spaces),
    table: &FutexTable<B>,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    node: &kcore::futex::FutexNode,
    a: [u64; 6],
) -> Result<FutexCheck, Status> {
    let w = futex_wait_resolve(us, spaces, mem, me, a)?;
    Ok(futex_wait_enqueue(table, &mem.mm().mem, node, &w))
}

/// How `futex_wait` reports once the sleep is over: still in the table means the deadline (or a kill or an interrupt) ended it.
pub fn futex_wait_report<B: Buckets>(
    table: &FutexTable<B>,
    key: Key,
    node: &kcore::futex::FutexNode,
    take_interrupt: impl FnOnce() -> bool,
) -> Reply {
    let timed_out = table.leave(key, node);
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
    /// The futex (the process and the address, or the VMO and the offset of a SHARED one).
    pub key: Key,
}

/// First half of `futex_lock_pi` and `futex_unlock_pi` (the caller's `AS` lock and the memory locks, which are let go
/// before the second half): translate the word for writing, committing a page that is lazily backed or copy-on-write. The frame cannot go while
/// that `AS` is held. `flags` is the call's flags word: only SHARED is defined for it (the word must then be in a writable mapping; a lock, which reads the word through its frame, also needs the VMO's pages to be its own, an unlock, which names
/// its sleepers by the key, does not). `lock` is whether the call is `futex_lock_pi`.
pub fn futex_pi_resolve<M: PhysMem>(
    us: &Shared,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    addr: u64,
    flags: u64,
    lock: bool,
) -> Result<PiWord, Status> {
    let fl = futex_flags(flags, 0, false)?;
    // (OD289: the lock word is 64 bits and 8-byte aligned; the check comes first, so a shared word at a bad address answers the same)
    if addr & 7 != 0 {
        return Err(Status::InvalidArgs);
    }
    if !us.procs.contains_key(&me) {
        return Err(Status::BadState);
    }
    let space = spaces.get_mut(me);
    let mapped = if fl.shared {
        shared_mapping(
            space,
            mem,
            addr,
            Need {
                read: false,
                write: true,
                stable: lock,
            },
        )?
    } else {
        Mapped {
            vmo: kcore::aspace::VmoRef::NONE,
            vmo_page: 0,
            start: 0,
        }
    };
    // (STR4: a PI lock word is written by the kernel where nothing may wait (a dead owner's word is poisoned in exit), so a shared one cannot be in a VMO whose dirtying needs the server's grant)
    if lock && fl.shared && pi_word_trapped(mem, mapped.vmo) {
        return Err(Status::NotSupported);
    }
    let pa = kcore::usercopy::resolve_user_word_for_write_in(space, mem, addr)?;
    Ok(PiWord {
        addr,
        pa,
        key: kcore::futex::key_of(fl.shared, me, addr, &mapped),
    })
}

/// Is the VMO a shared PI word lies in a pager's own (STR4)? A frame of its own (KT13).
#[inline(never)]
fn pi_word_trapped<M: PhysMem>(mem: &mut dyn MemAccess<M>, vmo: kcore::aspace::VmoRef) -> bool {
    let trapped = mem.fam(vmo).vmos.is_pager(vmo.id);
    mem.end();
    trapped
}

/// `futex_pi_resolve` for a word whose page is mapped and writable now, or `None`: a lookup that allocates nothing and faults nothing in (T257: the
/// death of a PI futex's owner, which cannot be refused, tries this first).
pub fn futex_pi_word_present<M: PhysMem>(
    us: &Shared,
    spaces: &crate::Spaces,
    mm: &kcore::Mm<M>,
    me: u64,
    addr: u64,
) -> Option<PiWord> {
    us.procs.get(&me)?;
    let pa = kcore::usercopy::resolve_user_word_present(spaces.get(me), mm, addr)?;
    Some(PiWord {
        addr,
        pa,
        key: Key::private(me, addr),
    })
}

/// The word of PI futex `key` that a thread of process `me` has given up waiting for at `addr` (a timeout, a kill, an interrupt), **translated only**: the
/// page must be mapped and user-writable now, and `addr` must still name the futex (a private one is the process and the address; a shared one is the VMO
/// and the offset of the mapping there now). Nothing is committed, no copy-on-write is broken and no pager need is raised: a thread on its way out of the
/// call does not make pages. `None` for anything else, and the waiter's give-up clears no bit then (`PiFutexes::cancel`). The caller holds `me`'s space
/// (`spaces`: its `AS`), so the frame stays.
pub fn futex_pi_peek<M: PhysMem>(
    spaces: &crate::Spaces,
    mm: &kcore::Mm<M>,
    me: u64,
    addr: u64,
    key: Key,
) -> Option<PiWord> {
    if !spaces.holds(me) {
        return None;
    }
    let space = spaces.get(me);
    let names_it = match key {
        Key::Private { pid, addr: a } => pid == me && a == addr,
        Key::Shared { .. } => space.futex_region(addr).is_some_and(|r| {
            let m = Mapped {
                vmo: r.vmo,
                vmo_page: r.vmo_page,
                start: r.start,
            };
            kcore::futex::key_of(true, me, addr, &m) == key
        }),
    };
    if !names_it {
        return None;
    }
    let pa = kcore::usercopy::resolve_user_word_present(space, mm, addr)?;
    Some(PiWord { addr, pa, key })
}

/// The word of the **shared** PI futex `(vmo, offset)` whose owner, a thread of process `pid`, has ended (T335 slice D, F5): found through `pid`'s own
/// writable mapping of it with its page present (the caller holds `pid`'s space, and no other), or, when `pid` maps it no longer (it unmapped it before
/// the end, or its space is being torn down), in the VMO itself: the page at `offset`, present and **owned by that VMO** (`Vmos::owned_word_frame`,
/// under the family's lock; a child made since the lock may have made the page inherited, and an inherited page is not written). `None`: neither, and
/// the word is not poisoned (the waiters still get BAD_STATE from the record, and the next lock finds the owner gone and poisons it). Nothing is
/// allocated or faulted in.
pub fn futex_pi_word_of_owner<M: PhysMem>(
    spaces: &crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    pid: u64,
    (vmo, offset): (kcore::aspace::VmoRef, u64),
) -> Option<PiWord> {
    let key = Key::shared(vmo, offset);
    if spaces.holds(pid) {
        let space = spaces.get(pid);
        let mapped = space.address_of_writable(vmo, offset).and_then(|addr| {
            kcore::usercopy::resolve_user_word_present(space, mem.mm(), addr).map(|pa| (addr, pa))
        });
        if let Some((addr, pa)) = mapped {
            return Some(PiWord { addr, pa, key });
        }
    }
    let pfn = mem.fam(vmo).vmos.owned_word_frame(vmo.id, offset / 4096)?;
    Some(PiWord {
        addr: 0,
        pa: pfn.saturating_mul(4096) | (offset & 0xfff),
        key,
    })
}

/// The kernel is about to poison the word `w` that `futex_pi_word_of_owner` found **in the VMO** (`w.addr` 0: no mapping): its page is written
/// (`Vmos::word_written`: a write-out of it to swap ends, a pager's page is dirty). A word found through a mapping needs nothing: its translation is
/// writable, so its page was written or made dirty already.
pub fn futex_pi_word_poisoned<M: PhysMem>(mem: &mut dyn MemAccess<M>, w: &PiWord) {
    if let (0, Key::Shared { vmo, offset }) = (w.addr, w.key) {
        mem.fam(vmo).vmos.word_written(vmo.id, offset / 4096);
    }
}

/// The end of a round of a PI call whose step found the word changing under every try (NR7, `kcore::pifutex::PiError::Unsettled`, NR9): the step changed nothing and
/// posted `Need::Settle` (`kcore::aspace::PagerNeed::settle`, with the call's `deadline` in ns, `u64::MAX` for none); the kernel's one remake loop passes a
/// preemption point and asks here, before the call is made again, whether it goes on: INTERRUPTED when `thread_interrupt` named the thread (`interrupted`, taken once),
/// TIMED_OUT when the deadline has passed (`now` is the clock), else `Ok`: make the call again. A kill ends the thread and is the caller's to check first. Each round
/// follows sixteen swaps lost to other threads' stores, so it is progress made by others, not a spin on time.
pub fn settle_verdict(deadline: u64, interrupted: bool, now: u64) -> Result<(), Status> {
    if interrupted {
        return Err(Status::Interrupted);
    }
    if deadline != u64::MAX && now >= deadline {
        return Err(Status::TimedOut);
    }
    Ok(())
}

/// What the remake loop does with a `Settle` need after its preemption point (NR9): the thread was killed (it ends: no status is written), the call is made again, or it
/// ends with this status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleStep {
    Killed,
    Again,
    End(Status),
}

/// The decision of one round of the PI remake loop: a kill first (`killed`: nothing is taken), then [`settle_verdict`] over the interrupt (`interrupted` is asked once, and
/// only for a thread that was not killed) and the clock (`now`, asked only when the call has a deadline).
pub fn settle_step(
    deadline: u64,
    killed: bool,
    interrupted: impl FnOnce() -> bool,
    now: impl FnOnce() -> u64,
) -> SettleStep {
    if killed {
        return SettleStep::Killed;
    }
    let interrupted = interrupted();
    let now = if deadline == u64::MAX { 0 } else { now() };
    match settle_verdict(deadline, interrupted, now) {
        Ok(()) => SettleStep::Again,
        Err(e) => SettleStep::End(e),
    }
}

/// A PI call whose step found the word changing under every try refuses: the need of `deadline` (`None`: no deadline) is for the caller to post, and this is the
/// carrier it answers (`refuse`).
pub fn settle_need(deadline: Option<u64>) -> kcore::aspace::PagerNeed {
    kcore::aspace::PagerNeed::settle(deadline.unwrap_or(u64::MAX))
}

/// Does process `pid` map the word of shared PI futex `(vmo, offset)` writable? (The owner of a shared PI futex is a thread of such a process, F5.) Read from
/// the VMO's list of mappings under the family's lock (NR7: a lookup over `pid`'s mappings of this VMO, no look at `pid`'s space, so no `AS` of the owner's
/// is held and nothing is rechecked). The caller holds the bucket lock of the futex: `FUTEX` is before `VMO` in the order.
pub fn futex_pi_maps_shared<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    pid: u64,
    (vmo, offset): (kcore::aspace::VmoRef, u64),
) -> bool {
    mem.fam(vmo).vmos.maps_writable_by(vmo, pid, offset)
}

/// The arguments of `futex_wake(addr, count, flags, bitset)`, checked. Nothing here touches shared state (L14: the call runs without the big kernel
/// lock when it is private).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct WakeArgs {
    pub addr: u64,
    pub count: u64,
    pub flags: FutexFlags,
}

pub fn futex_wake_args(a: [u64; 6]) -> Result<WakeArgs, Status> {
    let (addr, count) = (a[0], a[1]);
    check_word_addr(addr)?;
    Ok(WakeArgs {
        addr,
        count,
        flags: futex_flags(a[2], a[3], true)?,
    })
}

/// The futex a wake names. A shared one needs the caller's address space (the mapping of the word, which must be writable: OD151).
pub fn futex_wake_key<M: PhysMem>(
    space: &kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    w: &WakeArgs,
) -> Result<Key, Status> {
    if !w.flags.shared {
        return Ok(Key::private(me, w.addr));
    }
    let m = shared_mapping(
        space,
        mem,
        w.addr,
        Need {
            read: false,
            write: true,
            stable: false,
        },
    )?;
    Ok(kcore::futex::key_of(true, me, w.addr, &m))
}

/// `futex_wake(addr, count)` of a private futex: wake up to `count` sleepers on `addr` in process `me` (that answer to the bitset), oldest first. `wake` is
/// run on the thread ids taken from the queue with the bucket lock still held. Returns how many. A SHARED wake needs the address space: `futex_wake_in`.
pub fn futex_wake<B: Buckets>(
    table: &FutexTable<B>,
    me: u64,
    a: [u64; 6],
    wake: impl FnMut(&[u64]),
) -> Result<usize, Status> {
    let w = futex_wake_args(a)?;
    if w.flags.shared {
        return Err(Status::BadState);
    }
    Ok(table.wake_with(Key::private(me, w.addr), w.count, w.flags.mask, wake))
}

/// First half of `futex_wake` of either kind where the space is looked at (the caller's `AS` lock held, no global lock): the arguments and the futex they
/// name. A shared word's key is its mapping's VMO and offset: a wake needs no frame, so it looks at no VMO family.
pub fn futex_wake_resolve<M: PhysMem>(
    space: &kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<(Key, WakeArgs), Status> {
    let w = futex_wake_args(a)?;
    let key = futex_wake_key(space, mem, me, &w)?;
    Ok((key, w))
}

/// Second half: wake up to the call's `count` sleepers of `key` that answer to its bitset, with the bucket lock held while `wake` runs. Returns how many.
pub fn futex_wake_keyed<B: Buckets>(
    table: &FutexTable<B>,
    key: Key,
    w: &WakeArgs,
    wake: impl FnMut(&[u64]),
) -> usize {
    table.wake_with(key, w.count, w.flags.mask, wake)
}

/// `futex_wake` of either kind in one call, for the host tests.
pub fn futex_wake_in<M: PhysMem, B: Buckets>(
    table: &FutexTable<B>,
    space: &kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
    wake: impl FnMut(&[u64]),
) -> Result<usize, Status> {
    let (key, w) = futex_wake_resolve(space, mem, me, a)?;
    Ok(futex_wake_keyed(table, key, &w, wake))
}

/// What `futex_requeue` resolved before it takes the buckets.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct RequeueWord {
    pub keys: (Key, Key),
    /// The physical address of the first word's 32 bits.
    pub pa: u64,
    pub expected: u32,
    pub wake: u64,
    pub requeue: u64,
}

/// The arguments of a `futex_requeue` that name no memory, checked: whether the call is SHARED (the flags word is that or 0), `expected` fits 32 bits, both
/// addresses are words in user memory.
#[inline(never)]
fn requeue_args(a: [u64; 6]) -> Result<bool, Status> {
    let fl = futex_flags(a[5], 0, false)?;
    if a[4] > u64::from(u32::MAX) {
        return Err(Status::InvalidArgs);
    }
    check_word_addr(a[0])?;
    check_word_addr(a[1])?;
    Ok(fl.shared)
}

/// The shared key of the word in the mapping `r` (as a caller `me` at `addr` names it).
#[inline(never)]
fn shared_key_of(me: u64, addr: u64, r: &kcore::aspace::FutexMap) -> Key {
    kcore::futex::key_of(
        true,
        me,
        addr,
        &Mapped {
            vmo: r.vmo,
            vmo_page: r.vmo_page,
            start: r.start,
        },
    )
}

/// What a requeue needs of the first word's mapping (readable, writable, stable) and of the second's (writable: it is only a key).
const FIRST_WORD: Need = Need {
    read: true,
    write: true,
    stable: true,
};
const SECOND_WORD: Need = Need {
    read: false,
    write: true,
    stable: false,
};

/// The two keys of a SHARED requeue: both words are looked up before either is judged (the arguments, then the rights, then the state); the first is
/// compared through its frame (its VMO's pages must be its own), the second is only a key.
#[inline(never)]
fn shared_requeue_keys<M: PhysMem>(
    space: &kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    (addr1, addr2): (u64, u64),
) -> Result<(Key, Key), Status> {
    let r1 = shared_region(space, addr1)?;
    let r2 = shared_region(space, addr2)?;
    let k1 = shared_key_of(me, addr1, &r1);
    let k2 = shared_key_of(me, addr2, &r2);
    if k1 == k2 {
        return Err(Status::InvalidArgs);
    }
    shared_check(mem, &r1, FIRST_WORD)?;
    shared_check(mem, &r2, SECOND_WORD)?;
    Ok((k1, k2))
}

/// The two futexes of a `futex_requeue`: the keys of the two addresses, each checked (a shared one: a writable mapping of a VMO of its own; a private one:
/// the second address is mapped).
#[inline(never)]
fn requeue_keys<M: PhysMem>(
    space: &kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    (addr1, addr2): (u64, u64),
    shared: bool,
) -> Result<(Key, Key), Status> {
    let keys = if shared {
        return shared_requeue_keys(space, mem, me, (addr1, addr2));
    } else {
        if space.futex_region(addr2).is_none() {
            return Err(Status::InvalidArgs);
        }
        (Key::private(me, addr1), Key::private(me, addr2))
    };
    // (one futex twice: two addresses of one process, or two of a VMO that name the same byte)
    if keys.0 == keys.1 {
        return Err(Status::InvalidArgs);
    }
    Ok(keys)
}

/// The physical address of the first word of a requeue, its page made resident (a frame of its own).
#[inline(never)]
fn requeue_word<M: PhysMem>(
    space: &mut kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    addr: u64,
) -> Result<u64, Status> {
    kcore::usercopy::resolve_user_word_in(space, mem, addr)
}

/// First half of `futex_requeue(addr1, addr2, wake, requeue, expected, flags)` (the same locks as `futex_wait_resolve`): the flags (SHARED only: both words
/// then lie in writable mappings of VMOs whose pages are their own, OD151), the two futexes (which must differ: INVALID_ARGS) and the first word's
/// frame. The second word is not read (it must be mapped).
pub fn futex_requeue_resolve<M: PhysMem>(
    us: &Shared,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<RequeueWord, Status> {
    if !us.procs.contains_key(&me) {
        return Err(Status::BadState);
    }
    futex_requeue_resolve_in(spaces.get_mut(me), mem, me, a)
}

/// `futex_requeue_resolve` on an address space the caller holds the lock of.
#[inline(never)]
pub fn futex_requeue_resolve_in<M: PhysMem>(
    space: &mut kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<RequeueWord, Status> {
    let shared = requeue_args(a)?;
    let keys = requeue_keys(space, mem, me, (a[0], a[1]), shared)?;
    let pa = requeue_word(space, mem, a[0])?;
    Ok(RequeueWord {
        keys,
        pa,
        expected: a[4] as u32,
        wake: a[2],
        requeue: a[3],
    })
}

/// Second half: with both buckets locked (in key order), if the first word still holds `expected`, wake up to `wake` sleepers of the first futex and move
/// up to `requeue` of the rest to the second (they keep their bitsets and their places in line). Returns `(woken, requeued)`; SHOULD_WAIT when the word
/// has changed (nothing is done: the caller's view of the futex is out of date). A move allocates nothing, so every sleeper asked for moves and the call is
/// never refused for want of memory (NR10).
pub fn futex_requeue<M: PhysMem, B: Buckets>(
    table: &FutexTable<B>,
    mem: &M,
    w: &RequeueWord,
    wake: impl FnMut(&[u64]),
) -> Result<(usize, usize), Status> {
    table
        .requeue(
            w.keys,
            (w.wake, w.requeue),
            || read_word(mem, w.pa) == w.expected,
            wake,
        )
        .ok_or(Status::ShouldWait)
}

// ---- channel_call ----

/// What `channel_call` keeps between its request and its reply.
pub struct Call {
    pub ch: Handle,
    /// The caller's end of the channel, which holds the call's record (CALL2).
    pub end: kcore::object::ObjId,
    /// The call's reply id: the key of its record, which a read of the reply names.
    pub id: u64,
    pub rd_bytes: u64,
    pub rd_handles: u64,
    pub deadline: u64,
    /// The reply buffers' capacities (already within the message limits, so they fit: KT13 keeps this record, which the hot path carries, at 72 bytes; read them with
    /// [`Call::max_bytes`] and [`Call::max_handles`]).
    pub rd_max_bytes: u32,
    pub rd_max_handles: u16,
    /// Whether the call was **kept** (parked) instead of ended: the thread keeps it in its set of parked calls and answers its id in `a3` (CALL3).
    pub kept: core::cell::Cell<bool>,
    /// Whether the call was **withdrawn**: its handles are back in the slots they left, and the slots are no longer the call's to release.
    pub withdrawn: core::cell::Cell<bool>,
    /// The handles the request carried, whose slots in the caller's table are **held** until the call can no longer be withdrawn (CALL3: `HandleTable::hold_transfer`).
    /// A withdraw puts them back; the call's end (or its parking) frees the slots. Empty for a call with no handles, which pays nothing for any of it.
    pub held: Option<kcore::fbox::FBox<HeldSlots>>,
}

/// The handles a call's request carried, by value (a box of its own, so a call with none is one word: KT13).
#[derive(Debug, PartialEq, Eq, Default)]
pub struct HeldSlots(pub Vec<Handle>);

impl HeldSlots {
    /// The room for the box of a request that carries `n` handles, made **before** the request is sent (the call cannot fail for want of it after): `Ok(None)` for none.
    pub fn room(n: usize) -> Result<Option<kcore::fbox::Room<HeldSlots>>, Status> {
        if n == 0 {
            return Ok(None);
        }
        kcore::fbox::FBox::room().map(Some).ok_or(Status::NoMemory)
    }

    /// The handles of a sent request, in the room made for them (allocates nothing).
    pub fn fill(
        room: Option<kcore::fbox::Room<HeldSlots>>,
        list: Vec<Handle>,
    ) -> Option<kcore::fbox::FBox<HeldSlots>> {
        room.map(|r| r.fill_with(|| HeldSlots(list)))
    }
}

impl PartialEq for Call {
    // (by hand, like `Debug`: field by field, one frame each)
    fn eq(&self, o: &Call) -> bool {
        (self.ch, self.end, self.id, self.deadline) == (o.ch, o.end, o.id, o.deadline)
            && (self.rd_bytes, self.rd_handles) == (o.rd_bytes, o.rd_handles)
            && self.held == o.held
            && self.kept.get() == o.kept.get()
            && (self.rd_max_bytes, self.rd_max_handles) == (o.rd_max_bytes, o.rd_max_handles)
    }
}

impl Eq for Call {}

impl core::fmt::Debug for Call {
    // (by hand: the derived one's frame holds the record's every field at once, over KT13's frame bound)
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Call")
            .field("end", &self.end)
            .field("id", &self.id)
            .field("held", &self.held())
            .field("kept", &self.kept.get())
            .finish_non_exhaustive()
    }
}

impl Call {
    /// The call for the full path to take over (a hot call that goes cold): the same call, its slots to release moved.
    pub fn handed(&mut self) -> Call {
        Call {
            ch: self.ch,
            end: self.end,
            id: self.id,
            rd_bytes: self.rd_bytes,
            rd_handles: self.rd_handles,
            rd_max_bytes: self.rd_max_bytes,
            rd_max_handles: self.rd_max_handles,
            deadline: self.deadline,
            held: core::mem::take(&mut self.held),
            kept: core::cell::Cell::new(false),
            withdrawn: core::cell::Cell::new(false),
        }
    }

    /// A call: its channel (the handle, and the end it names), its reply id, where its reply goes (the capacities within the message limits) and the slots held for its
    /// request's handles.
    pub fn new(
        (ch, end, id): (Handle, kcore::object::ObjId, u64),
        (rd_bytes, rd_handles): (u64, u64),
        (max_bytes, max_handles): (usize, usize),
        (deadline, held): (u64, Option<kcore::fbox::FBox<HeldSlots>>),
    ) -> Call {
        Call {
            ch,
            end,
            id,
            rd_bytes,
            rd_handles,
            deadline,
            rd_max_bytes: u32::try_from(max_bytes).unwrap_or(u32::MAX),
            rd_max_handles: u16::try_from(max_handles).unwrap_or(u16::MAX),
            kept: core::cell::Cell::new(false),
            withdrawn: core::cell::Cell::new(false),
            held,
        }
    }

    /// The slots the request's handles left held (empty for a call with none).
    pub fn held(&self) -> &[Handle] {
        if self.withdrawn.get() {
            return &[];
        }
        self.held.as_deref().map_or(&[], |h| &h.0)
    }

    /// The reply buffer's capacity in bytes.
    pub fn max_bytes(&self) -> usize {
        self.rd_max_bytes as usize
    }

    /// The reply handles buffer's capacity.
    pub fn max_handles(&self) -> usize {
        usize::from(self.rd_max_handles)
    }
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

/// `channel_call(channel, record)`, the request half (`caller` is the calling thread's id, `call` the call's id): read the record, check it, and send the request. `Err`
/// is the call's result (nothing was sent unless the error came after the send, which none does). `interrupted` is whether a `thread_interrupt` is pending (it ends the
/// call before anything is sent, so a retry sends one request, not two) and is taken here. The caller's table is the one the call holds (`HT`).
#[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)] // INVARIANT: nhandles <= MAX_MSG_HANDLES was checked first, so nhandles * 4 is small; the record read is of fixed size
pub fn channel_call_send<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    handles: &mut Handles,
    (space, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    (caller, call, rec): (u64, u64, Option<u32>),
    a: [u64; 6],
    take_interrupt: impl FnOnce() -> bool,
) -> Result<Call, Status> {
    channel_call_send_staged(
        objs,
        handles,
        (space, mem),
        (caller, call, rec),
        a,
        None,
        take_interrupt,
    )
}

/// `channel_call_send` with the request's bytes and handle words already copied in by the caller before it took any object's lock (T215): `staged` is used in place
/// of the two copies (the record is read here as always, so every check and its order are unchanged).
#[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)] // INVARIANT: as `channel_call_send`
pub fn channel_call_send_staged<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    handles: &mut Handles,
    (space, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    (caller, call, rec): (u64, u64, Option<u32>),
    a: [u64; 6],
    staged: Option<crate::Staged>,
    take_interrupt: impl FnOnce() -> bool,
) -> Result<Call, Status> {
    call_send_record(
        (objs, handles),
        (space, mem),
        (caller, call, rec),
        a,
        staged,
        take_interrupt,
    )
}

/// `channel_call_send_staged` once the record is read: the interrupt check, then the send. A frame of its own (KT13).
#[inline(never)]
fn call_send_record<M: PhysMem>(
    (objs, handles): (&mut kcore::ipc::Kobjs, &mut Handles),
    (space, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    (caller, call, rec): (u64, u64, Option<u32>),
    a: [u64; 6],
    staged: Option<crate::Staged>,
    take_interrupt: impl FnOnce() -> bool,
) -> Result<Call, Status> {
    let ch = Handle(a[0]);
    let r = &call_record(space, mem, a[1])?;
    // An interrupt already pending ends the call before anything is sent: nothing happened, which is NOT_DELIVERED (CALL3), so the call may be made again.
    if r.deadline != 0 && take_interrupt() {
        return Err(Status::NotDelivered);
    }
    call_send(
        (objs, handles),
        space,
        mem,
        (ch, caller, call, rec),
        r,
        staged,
    )
}

/// Send `channel_call`'s request (after the record and the interrupt check): the rights, the bytes and handle words, the call's id, and the
/// write; then the caller is marked in a call. A frame of its own (KT13).
#[inline(never)]
fn call_send<M: PhysMem>(
    (objs, handles): (&mut kcore::ipc::Kobjs, &mut Handles),
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    (ch, caller, call, rec): (Handle, u64, u64, Option<u32>),
    r: &CallRecord,
    staged: Option<crate::Staged>,
) -> Result<Call, Status> {
    let end = call_rights(objs, &*handles, ch)?;
    let (id, held) = call_write(
        (objs, handles),
        space,
        mem,
        (ch, caller, call, rec),
        r,
        staged,
    )?;
    // (from here until the call ends, a server that reads the request lends it the caller's priority: L22, by the donation graph's own call record)
    Ok(call_of((ch, end), id, r, held))
}

/// The request of `call_send`, made (`call_message`) and written on `ch` (`send_call`): the call's reply id (CALL2: the kernel's, issued in the take that queues
/// the request; no byte of the request is read for it). A frame of its own (KT13).
#[inline(never)]
fn call_write<M: PhysMem>(
    (objs, handles): (&mut kcore::ipc::Kobjs, &mut Handles),
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    (ch, caller, call, rec): (Handle, u64, u64, Option<u32>),
    r: &CallRecord,
    staged: Option<crate::Staged>,
) -> Result<(u64, Option<kcore::fbox::FBox<HeldSlots>>), Status> {
    let (data, raw) = call_message(space, mem, r, staged)?;
    send_call(
        objs,
        handles,
        mem.ledger(),
        ch,
        (&data, &raw),
        (caller, call, rec),
    )
}

/// The call a sent request waits on: its channel (the handle, and the end it names), its reply id and where its reply goes.
#[inline(never)]
fn call_of(
    (ch, end): (Handle, kcore::object::ObjId),
    id: u64,
    r: &CallRecord,
    held: Option<kcore::fbox::FBox<HeldSlots>>,
) -> Call {
    Call {
        ch,
        end,
        id,
        rd_bytes: r.rd_bytes,
        rd_handles: r.rd_handles,
        rd_max_bytes: u32::try_from(r.rd_max_bytes).unwrap_or(u32::MAX),
        rd_max_handles: u16::try_from(r.rd_max_handles).unwrap_or(u16::MAX),
        deadline: r.deadline,
        held,
        kept: core::cell::Cell::new(false),
        withdrawn: core::cell::Cell::new(false),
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
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    ptr: u64,
) -> Result<CallRecord, Status> {
    call_record_in(space, mem, ptr, true)
}

/// The record read; `request`: the request's sizes are checked against the limits (a resume sends nothing: its request fields are not read for anything, CALL3).
fn call_record_in<M: PhysMem>(
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    ptr: u64,
    request: bool,
) -> Result<CallRecord, Status> {
    // (on the stack: a resume reads the record with the heap refusing, WN8)
    let mut rec = [0u8; abi::CHANNEL_CALL_ARGS_BYTES];
    kcore::usercopy::copy_from_user_into_in(space, mem, ptr, &mut rec)?;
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
    // (a deadline of 0 never waits, so the request would always come back: INVALID_ARGS, for a resume as well, IPK5)
    if r.deadline == 0 {
        return Err(Status::InvalidArgs);
    }
    if request && (r.nbytes > MAX_MSG_BYTES || r.nhandles > MAX_MSG_HANDLES) {
        return Err(Status::TooBig);
    }
    Ok(r)
}

/// The call's channel handle carries READ and WRITE (a non-channel handle still reports WRONG_TYPE first).
#[inline(never)]
fn call_rights(
    objs: &ipc::Kobjs,
    handles: &dyn kcore::hview::Lookup,
    ch: Handle,
) -> Result<kcore::object::ObjId, Status> {
    let (r, code) = ipc::resolve_with(objs, handles, ch, None, Rights::NONE, |o| o.kind_code())?;
    // (WRONG_TYPE comes before ACCESS_DENIED: a socket with READ and WRITE is no channel to resume a call on)
    if code != abi::info::kind::CHANNEL {
        return Err(Status::WrongType);
    }
    if !(r.rights.contains(Rights::READ) && r.rights.contains(Rights::WRITE)) {
        return Err(Status::AccessDenied);
    }
    Ok(r.id)
}

/// The request's bytes and handle words (`call_bytes`, `call_handle_words`). A frame of its own (KT13).
#[inline(never)]
fn call_message<M: PhysMem>(
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    r: &CallRecord,
    staged: Option<crate::Staged>,
) -> Result<(Vec<u8>, Vec<u8>), Status> {
    let (data, raw) = call_bytes(space, mem, r, staged)?;
    let raw = call_handle_words(space, mem, r, raw)?;
    Ok((data, raw))
}

/// The request's bytes, and its handle words when the caller staged them (T215: used when they are what the record says), else copied in now
/// (the handle words then empty: `call_handle_words` copies them). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: nhandles <= MAX_MSG_HANDLES was checked by `call_record`
#[inline(never)]
fn call_bytes<M: PhysMem>(
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    r: &CallRecord,
    staged: Option<crate::Staged>,
) -> Result<(Vec<u8>, Vec<u8>), Status> {
    Ok(match staged {
        Some(st) if st.data.len() == r.nbytes && st.handles.len() == r.nhandles * 8 => {
            (st.data, st.handles)
        }
        _ => (
            copy_from_user_in(space, mem, r.req_bytes, r.nbytes)?,
            Vec::new(),
        ),
    })
}

/// The request's handle words: `raw` when it has them, else copied in now.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: nhandles <= MAX_MSG_HANDLES was checked by `call_record`
#[inline(never)]
fn call_handle_words<M: PhysMem>(
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    r: &CallRecord,
    raw: Vec<u8>,
) -> Result<Vec<u8>, Status> {
    if raw.is_empty() && r.nhandles != 0 {
        copy_from_user_in(space, mem, r.req_handles, r.nhandles * 8)
    } else {
        Ok(raw)
    }
}

/// Write the call's request on `ch`, as call `call` of thread `caller`.
#[inline(never)]
fn send_call(
    objs: &mut ipc::Kobjs,
    handles: &mut Handles,
    jobs: &mut dyn JobsAt,
    ch: Handle,
    (data, raw): (&[u8], &[u8]),
    (caller, call, rec): (kcore::sched::Tid, u64, Option<u32>),
) -> Result<(u64, Option<kcore::fbox::FBox<HeldSlots>>), Status> {
    let via = kcore::observe::Via {
        table: kcore::hview::Lookup::id(&*handles.table()),
        handle: ch.0,
    };
    let list = crate::handle_list(raw)?;
    // (the box that keeps the held slots is made before anything is sent: no allocation after the send)
    let room = HeldSlots::room(list.len())?;
    let id = ipc::channel_write_from(
        objs,
        handles.table(),
        ch,
        data,
        &list,
        jobs,
        Some(kcore::observe::CallStart {
            tid: caller,
            call_no: call,
            rec,
            via,
        }),
    )?;
    Ok((id, HeldSlots::fill(room, list)))
}

/// The test that ends a call's sleep: the thread was killed or interrupted, or a reply with its transaction id (or the peer closing) is there. `table` is the
/// caller's table with its lock held by the look (the peek reads the table's room, which only its writer knows).
pub fn channel_call_ready(
    reg: &kcore::object::Registry<kcore::ipc::KObj>,
    table: &kcore::handle::HandleTable,
    c: &Call,
    ended: bool,
) -> bool {
    if ended {
        return true;
    }
    !matches!(
        ipc::channel_peek(reg, table, c.ch, Some(c.id), c.max_bytes(), c.max_handles()),
        Err(ReadError::Status(Status::ShouldWait))
    )
}

/// `channel_call` is over, whichever way it ended (CALL2): its record is removed from the caller's end, with the wait's registration, and a reply no read took is
/// freed (`ipc::call_end`). Nothing to do for a call whose end went or that ended already.
pub fn channel_call_end<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    mem: &mut dyn MemAccess<M>,
    c: &Call,
) {
    ipc::call_end_owed(objs, c.end, c.id, mem.ledger());
    objs.release_noted();
}

/// `channel_call_resume(channel, id, record)` (CALL3), its first half: the call the thread kept as `id` on `channel` taken off the end's parked list, and the call
/// the reply half waits for again (`keeps` says whether this thread keeps `id` on that end: the thread's own array, which only the kernel can see; BAD_STATE when
/// it does not, or when the end does not hold a parked call of this thread by that id). Nothing is sent and no byte of the record's request fields is read; its
/// reply buffers are the ones the reply goes to. Returns what the donation graph needs (`kcore::ipc::Resumed`) and sets `call` (out of the result, so no frame holds both: KT13).
#[inline(never)]
pub fn channel_call_resume<M: PhysMem>(
    (objs, handles): (&mut kcore::ipc::Kobjs, &mut Handles),
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    (me, ch, id, ptr): (kcore::sched::Tid, Handle, u64, u64),
    keeps: impl FnOnce(kcore::object::ObjId) -> bool,
    call: &mut Option<Call>,
) -> Result<kcore::ipc::Resumed, Status> {
    let end = resume_look((objs, handles), (space, mem), (ch, ptr), keeps, (id, call))?;
    // (the call is the caller's only once it is registered again: a refusal leaves `call` empty and the call parked)
    let via = kcore::observe::Via {
        table: kcore::hview::Lookup::id(&*handles.table()),
        handle: ch.0,
    };
    let resumed = resume_register(objs, (end, via), id, me);
    if resumed.is_err() {
        *call = None;
    }
    resumed
}

/// The call the resume waits on, set (a frame of its own: KT13).
#[inline(never)]
fn resume_call(
    call: &mut Option<Call>,
    chend: (Handle, kcore::object::ObjId),
    id: u64,
    r: &CallRecord,
) {
    *call = Some(call_of(chend, id, r, None));
}

/// `channel_call_resume`'s checks: the record read, the handle's end and whether the thread keeps the call there (a frame of its own: KT13).
#[inline(never)]
fn resume_look<M: PhysMem>(
    (objs, handles): (&mut kcore::ipc::Kobjs, &mut Handles),
    (space, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    (ch, ptr): (Handle, u64),
    keeps: impl FnOnce(kcore::object::ObjId) -> bool,
    (id, call): (u64, &mut Option<Call>),
) -> Result<kcore::object::ObjId, Status> {
    let r = call_record_in(space, mem, ptr, false)?;
    let end = call_rights(objs, &*handles, ch)?;
    if !keeps(end) {
        return Err(Status::BadState);
    }
    resume_call(call, (ch, end), id, &r);
    Ok(end)
}

/// The wait registered again on the parked call (a frame of its own: KT13).
#[inline(never)]
fn resume_register(
    objs: &mut kcore::ipc::Kobjs,
    (end, via): (kcore::object::ObjId, kcore::observe::Via),
    id: u64,
    me: kcore::sched::Tid,
) -> Result<kcore::ipc::Resumed, Status> {
    ipc::call_resume_via(&objs.view(), end, id, me, Some(via))
}

/// Whether `channel_call`'s reply half waits again after reply `r` (OSP4 part 3, review m4 and re-review A1): only for nothing to take (TIMED_OUT from
/// the take, which a held reply or a reply taken between the wait's look and the take also gives) before the deadline, and only while the caller is not killed.
/// A killed or ending process (`killed`, which also ends the wait at once: `channel_call_ready`) gets the TIMED_OUT and leaves the call, as before the review:
/// waiting again would loop for ever with no reply coming.
pub fn channel_call_waits_again(killed: bool, c: &Call, r: &Reply, now_ns: u64) -> bool {
    matches!(r, Err((Status::TimedOut, ..))) && now_ns < c.deadline && !killed
}

/// `channel_call`, the reply half: copy out the reply with the call's transaction id and then take it (peek, copy, commit, OD161: the destinations
/// are checked first and a failed copy takes nothing, so the reply stays queued), or report TIMED_OUT, BUFFER_TOO_SMALL... An interrupt that ended
/// the wait reports NOT_DELIVERED (the request was taken back) or INTERRUPTED (the server read it).
pub fn channel_call_reply<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    handles: &mut Handles,
    (space, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    c: &Call,
    (interrupted, take_interrupt, ends): (
        impl FnOnce() -> bool,
        impl FnOnce() -> bool,
        impl FnOnce() -> bool,
    ),
) -> Reply {
    channel_call_reply_deferred(
        objs,
        handles,
        (space, mem),
        c,
        &mut None,
        false,
        (interrupted, take_interrupt, ends),
    )
}

/// `channel_call_reply` that, when `defer_out` is set and the reply is `OUTSIDE_COPY_MIN` bytes or more, leaves the reply claimed in `deferred`
/// for the caller to copy out with no object's lock held and then commit (T215, OD161): the destinations were checked and the bytes
/// copied, nothing is taken yet.
#[allow(clippy::too_many_arguments)]
pub fn channel_call_reply_deferred<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    handles: &mut Handles,
    (space, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    c: &Call,
    deferred: &mut Option<crate::Deferred>,
    defer_out: bool,
    (interrupted, take_interrupt, ends): (
        impl FnOnce() -> bool,
        impl FnOnce() -> bool,
        impl FnOnce() -> bool,
    ),
) -> Reply {
    let out = call_reply_read(objs, handles, space, mem, c, deferred, defer_out);
    if !matches!(out, Err((Status::TimedOut, ..))) {
        return channel_call_keep_failed(objs, c, timed_out_says(out));
    }
    call_found_nothing(
        objs,
        handles,
        (space, mem),
        c,
        (deferred, defer_out),
        (interrupted, take_interrupt, ends),
    )
}

/// `channel_call_reply_deferred` found nothing to take (a frame of its own: KT13). IPK5: if the call is over, by its deadline or its caller's kill, the request is
/// taken back when the server has not read it; an interrupt does as CALL3 says; else TIMED_OUT, and the caller waits again.
#[inline(never)]
fn call_found_nothing<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    handles: &mut Handles,
    (space, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    c: &Call,
    (deferred, defer_out): (&mut Option<crate::Deferred>, bool),
    (interrupted, take_interrupt, ends): (
        impl FnOnce() -> bool,
        impl FnOnce() -> bool,
        impl FnOnce() -> bool,
    ),
) -> Reply {
    let over = ends();
    let intr = c.deadline != 0 && interrupted();
    if !over && !intr {
        return timed_out_says(Err((Status::TimedOut, None, None)));
    }
    let fate = if intr {
        timed_out_says(call_interrupted(objs, handles, mem, c, take_interrupt))
    } else {
        call_timed_out(objs, handles, mem, c).unwrap_or(Err((Status::TimedOut, None, None)))
    };
    // (a reply that came in between (or the peer's close) is taken once more, which is bounded: it is there or the peer is gone)
    if over && matches!(fate, Err((Status::TimedOut, None | Some(0), None))) {
        return call_taken_again(objs, handles, (space, mem), c, (deferred, defer_out), fate);
    }
    channel_call_keep_failed(objs, c, timed_out_says(fate))
}

/// The one more take of a call that is over (IPK5): its reply if there is one now, else `fate`. A frame of its own (KT13).
#[inline(never)]
fn call_taken_again<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    handles: &mut Handles,
    (space, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    c: &Call,
    (deferred, defer_out): (&mut Option<crate::Deferred>, bool),
    fate: Reply,
) -> Reply {
    let again = call_reply_read(objs, handles, space, mem, c, deferred, defer_out);
    if matches!(again, Err((Status::TimedOut, ..))) {
        return channel_call_keep_failed(objs, c, timed_out_says(fate));
    }
    channel_call_keep_failed(objs, c, timed_out_says(again))
}

/// A TIMED_OUT carries `a1`: 1 when the request was taken back with its handles in their slots, else 0 (IPK5). Every TIMED_OUT sets it, so a caller never reads
/// what it left there.
fn timed_out_says(r: Reply) -> Reply {
    match r {
        Err((Status::TimedOut, None, a3)) => Err((Status::TimedOut, Some(0), a3)),
        other => other,
    }
}

/// A `channel_call` whose deadline passed or whose caller is killed (IPK5): the request is **withdrawn** when its server has not read it (its handles back in the
/// slots held for them: TIMED_OUT with `a1` = 1), else the call is over and the request stays where it is (TIMED_OUT, `a1` = 0), and the caller's end of the call
/// follows. `None` for a reply that is there (or the peer gone): the take is made once more. A frame of its own (KT13).
#[inline(never)]
fn call_timed_out<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    handles: &mut Handles,
    mem: &mut dyn MemAccess<M>,
    c: &Call,
) -> Option<Reply> {
    let fate = ipc::call_interrupt(
        &mut objs.view(),
        Some(handles.table()),
        (c.end, c.id),
        c.held(),
        ipc::Unread::End,
        mem.ledger(),
    );
    objs.release_noted();
    match fate {
        ipc::Interrupt::Withdrawn => {
            c.withdrawn.set(true);
            Some(Err((Status::TimedOut, Some(1), None)))
        }
        ipc::Interrupt::Take => None,
        // (read, or its handles have no slot to go back to; the record is gone already: the call ended)
        ipc::Interrupt::Delivered | ipc::Interrupt::Ended | ipc::Interrupt::Parked => {
            Some(Err((Status::TimedOut, Some(0), None)))
        }
    }
}

/// A `channel_call` interrupted (CALL3, OD421): the call is **withdrawn** when its server has not begun to read the request (its handles back in the slots held
/// for them: NOT_DELIVERED, and nothing happened), and **parked** when it has (INTERRUPTED, the call's id in `a1`: the thread keeps it, and `channel_call_resume`
/// waits for its reply again). The interrupt is consumed only when one of those is the answer: a reply that came (or the peer's close) is taken as it always was, and
/// the interrupt stays pending for the next blocking call. A frame of its own (KT13).
#[inline(never)]
fn call_interrupted<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    handles: &mut Handles,
    mem: &mut dyn MemAccess<M>,
    c: &Call,
    take_interrupt: impl FnOnce() -> bool,
) -> Reply {
    let fate = ipc::call_interrupt(
        &mut objs.view(),
        Some(handles.table()),
        (c.end, c.id),
        c.held(),
        ipc::Unread::Park,
        mem.ledger(),
    );
    objs.release_noted();
    match fate {
        ipc::Interrupt::Withdrawn => {
            c.withdrawn.set(true);
            take_interrupt();
            fail(Status::NotDelivered)
        }
        ipc::Interrupt::Parked => {
            take_interrupt();
            c.kept.set(true);
            Err((Status::Interrupted, Some(c.id), None))
        }
        // (a reply, or the peer gone: the take that follows finds it)
        ipc::Interrupt::Take => fail(Status::TimedOut),
        ipc::Interrupt::Ended => {
            take_interrupt();
            fail(Status::Interrupted)
        }
        // (`Unread::End` only)
        ipc::Interrupt::Delivered => fail(Status::TimedOut),
    }
}

/// A reply whose copy out failed with a status the caller can mend (a buffer that is not writable, a table with no room, no memory, a buffer too small) is **kept**:
/// the reply stays staged in the call's record and the call is parked (CALL3), its id in `a3`, for `channel_call_resume` to take with buffers that work. Any other
/// answer passes.
pub fn channel_call_keep_failed(objs: &mut kcore::ipc::Kobjs, c: &Call, r: Reply) -> Reply {
    // (WN6: a take refused for the section's room is no failure yet: the kernel makes the room once and takes again, or keeps the call then,
    // `channel_call_unroomed`)
    if objs.answer().take_refused() {
        return r;
    }
    if let Err((
        Status::InvalidArgs | Status::Quota | Status::NoMemory | Status::BufferTooSmall,
        ..,
    )) = &r
    {
        if ipc::call_keep(&mut objs.view(), c.end, c.id) {
            c.kept.set(true);
        }
    }
    r
}

/// A reply that is staged for the caller and cannot be copied out now, and whose wait for the page of the buffer ended in an answer (the pager's failure, a peer
/// that is gone, an interrupt): the call is **parked** (CALL3, the id in `a3`), so the caller can take the reply with `channel_call_resume` (the server has run the
/// request, which is never sent twice, CR2) (NR1). `false`: the call has no reply staged (nothing is parked).
pub fn channel_call_park(objs: &mut kcore::ipc::Kobjs, c: &Call) -> bool {
    if ipc::call_keep(&mut objs.view(), c.end, c.id) {
        c.kept.set(true);
        return true;
    }
    false
}

/// The room for a reply that was found could not be made (WN6: [`kcore::observe::Answer::take_refused`], and one refit refused). A killed caller's call
/// ends, as any call of a thread on its way out. Else the call is **kept** with its reply (CALL3): NO_MEMORY, and its id is answered in `a3` for
/// `channel_call_resume`. `None`: the reply cannot be kept because another read of the end holds it (or it has gone meanwhile): the caller waits for
/// that again, as for a take that found nothing.
pub fn channel_call_unroomed(
    objs: &mut kcore::ipc::Kobjs,
    c: &Call,
    killed: bool,
) -> Option<Reply> {
    (killed || channel_call_park(objs, c)).then(|| fail(Status::NoMemory))
}

/// `channel_call_reply_deferred`'s read of the reply (take, copy, commit, OD161: a copy that fails leaves the reply queued, and the call reports the copy's
/// status; nothing there to take is TIMED_OUT, which the kernel's reply half waits again for while the deadline is ahead). One take: a look first and
/// a read after would be two, and a hot read of the same end (OSP4 part 3, with no `OBJ0`) could hold the reply between them, so the read would answer
/// SHOULD_WAIT, which `channel_call` never reports (review m4). A frame of its own (KT13).
#[inline(never)]
fn call_reply_read<M: PhysMem>(
    objs: &mut ipc::Kobjs,
    handles: &mut Handles,
    pa: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    c: &Call,
    deferred: &mut Option<crate::Deferred>,
    defer_out: bool,
) -> Reply {
    match crate::read_message(
        objs,
        handles.table(),
        pa,
        mem,
        c.ch,
        Some(c.id),
        c.rd_bytes,
        c.max_bytes(),
        c.rd_handles,
        c.max_handles(),
        defer_out,
        // (a reply is read here, not a request: it lends nothing, L22)
        (deferred, &mut None),
    ) {
        Err((Status::ShouldWait, ..)) => Err((Status::TimedOut, None, None)),
        other => other,
    }
}
