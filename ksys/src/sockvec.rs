//! `socket_write`, `socket_read` and their vectored forms `socket_writev` and `socket_readv` (IPK3), on the full path: the plain calls are the one-segment case of
//! the same code. The vector and its record are read once, each checked in the order SYSCALLS.md gives (the handle first, then the record, then the total), the
//! bytes are gathered from or scattered to the buffers a piece at a time, and a `PEEK` read copies a slice at a time with no lock held and takes nothing.

use super::{fail, h, status_reply, Ctx, Deferred, DeferredRead, Reply, OUTSIDE_COPY_MIN};
use abi::limits::SOCKET_IO_MAX;
use abi::rights::Rights;
use abi::status::Status;
use alloc::boxed::Box;
use alloc::vec::Vec;
use kcore::iov::{parse_args, parse_iov, Cursor, Iov, VecArgs};
use kcore::ipc;
use kcore::pagetable::PhysMem;
use kcore::sockbuf::PAGE;
use kcore::usercopy::{
    copy_from_user_append_in, copy_from_user_in, copy_to_user_in, verify_writable_in,
};

/// `n` bytes of the caller's memory at `at` (a frame of its own: KT13).
#[inline(never)]
fn user_bytes<M: PhysMem>(c: &mut Ctx<'_, M>, at: u64, n: usize) -> Result<Vec<u8>, Status> {
    copy_from_user_in(c.aspace, &mut *c.mem, at, n)
}

/// The record of a vectored call and its vector, read from the caller's memory once: the flags, the buffers and their total length (TOO_BIG above
/// `SOCKET_IO_MAX`). INVALID_ARGS: the record's size, its version, a count above `IOV_MAX`, memory that is not the caller's. A frame of its own (KT13).
#[inline(never)]
fn read_vector<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    known: u64,
    write: bool,
) -> Result<(u64, Vec<Iov>, usize), Status> {
    if a[2] != abi::socket_vec::ARGS_BYTES as u64 {
        return Err(Status::InvalidArgs);
    }
    let rec = user_bytes(c, a[1], abi::socket_vec::ARGS_BYTES)?;
    let VecArgs { iov, count, flags } = parse_args(&rec, a[2])?;
    // (an unknown flag is INVALID_ARGS before the vector is looked at, as the plain call's flags are; a read's UPTO position (D35) is bits of the flags: only with UPTO)
    let well_formed = if write {
        flags & !known == 0
    } else {
        abi::socket_read_flags::valid(flags)
    };
    if !well_formed {
        return Err(Status::InvalidArgs);
    }
    let (entries, total) = read_entries(c, (iov, count), flags, write)?;
    Ok((flags, entries, total))
}

/// The vector of a vectored call: its `count` entries read from `iov`, checked, and their total length (a frame of its own: KT13).
#[inline(never)]
fn read_entries<M: PhysMem>(
    c: &mut Ctx<'_, M>,
    (iov, count): (u64, usize),
    flags: u64,
    write: bool,
) -> Result<(Vec<Iov>, usize), Status> {
    let mut entries: Vec<Iov> = Vec::new();
    entries
        .try_reserve_exact(count)
        .map_err(|_| Status::NoMemory)?;
    if count == 0 {
        return Ok((entries, 0));
    }
    let raw = user_bytes(c, iov, count.saturating_mul(abi::socket_vec::IOV_BYTES))?;
    let total = match parse_iov(&raw, SOCKET_IO_MAX, &mut entries) {
        // (ATOMIC with more than PIPE_BUF bytes is INVALID_ARGS, which comes before TOO_BIG)
        Err(Status::TooBig) if flags & abi::socket_write_flags::ATOMIC != 0 && write => {
            return Err(Status::InvalidArgs)
        }
        r => r?,
    };
    Ok((entries, total))
}

/// `socket_write(h, bytes, len, flags)` (`vectored` false) or `socket_writev(h, args, size)`: the bytes gathered, the write one `socket_write_in`.
#[inline(never)]
pub(crate) fn write<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>, vectored: bool) -> Reply {
    status_reply(write_in(a, c, vectored).map(|n| (Some(n as u64), None)))
}

fn write_in<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>, vectored: bool) -> Result<usize, Status> {
    let (flags, iov, total) = write_prelude(a, c, vectored)?;
    // (OQ2: a `socket_writev`'s fourth argument is the handle to queue as a rights record with the bytes, 0 for none; a plain `socket_write`'s is its flags)
    let carried = if vectored { a[3] } else { 0 };
    // (a plain write's one buffer is the registers': no vector is made for it)
    let one = [Iov {
        ptr: a[1],
        len: a[2],
    }];
    let segs: &[Iov] = if vectored { &iov } else { &one };
    let data = match gather(c, segs, total) {
        Ok(d) => d,
        // (OD440: the heap has no slab for the bytes: a write of up to PIPE_BUF to an empty socket still goes, through the end's reserve page)
        // (a write that carries a handle is not: its record is queued with the bytes, and the heap's last word is for the plain write the pipe's data needs)
        Err(Status::NoMemory) if total <= abi::limits::PIPE_BUF && carried == 0 => {
            return write_reserved(a, c, segs, (total, flags))
        }
        Err(e) => return Err(e),
    };
    send_gathered(a, c, (&data, flags), carried)
}

/// The gathered bytes of a write queued, with the handle `carried` (OQ2) when it is not 0 (a frame of its own: KT13).
#[inline(never)]
fn send_gathered<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    (data, flags): (&[u8], u64),
    carried: u64,
) -> Result<usize, Status> {
    if carried != 0 {
        return ipc::socket_write_rights_in(
            &mut c.objs,
            c.handles.table(),
            (h(a, 0), abi::Handle(carried)),
            (data, flags),
            c.mem.ledger(),
        );
    }
    ipc::socket_write_in(
        &mut c.objs,
        &c.handles,
        h(a, 0),
        data,
        flags,
        c.mem.ledger(),
    )
}

/// A write of up to `PIPE_BUF` bytes when the heap could not hold a copy of them (OD440): the end's reserve page claimed, the bytes copied from user memory
/// straight into its block (no allocation), and linked. The route's errors (BAD_STATE, PEER_CLOSED) come before a bad pointer here, which the copy-first path
/// answers the other way round: only with the heap out.
#[inline(never)]
fn write_reserved<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    segs: &[Iov],
    (total, flags): (usize, u64),
) -> Result<usize, Status> {
    let mut slot = None;
    ipc::socket_reserve_claim(&mut c.objs, &c.handles, h(a, 0), (total, flags), &mut slot)?;
    if let Err(e) = copy_reserved(c, segs, total, &mut slot) {
        ipc::socket_reserve_return(&mut c.objs, &mut slot);
        return Err(e);
    }
    ipc::socket_reserve_commit(&mut c.objs, &mut slot, c.mem.ledger())
}

/// The buffers' `total` bytes copied from user memory into the claimed reserve's block (a frame of its own: KT13).
#[inline(never)]
fn copy_reserved<M: PhysMem>(
    c: &mut Ctx<'_, M>,
    segs: &[Iov],
    total: usize,
    slot: &mut Option<ipc::ReserveWrite>,
) -> Result<(), Status> {
    let block = slot
        .as_mut()
        .and_then(ipc::ReserveWrite::block_mut)
        .ok_or(Status::BadState)?;
    let mut err = None;
    let ok = Cursor::new(segs).gather(
        0,
        total,
        block,
        |addr, n, out| match copy_from_user_append_in(c.aspace, &mut *c.mem, addr, n, out) {
            Ok(()) => true,
            Err(e) => {
                err = Some(e);
                false
            }
        },
    );
    if ok {
        Ok(())
    } else {
        Err(err.unwrap_or(Status::InvalidArgs))
    }
}

/// The checks of a write before its bytes are gathered, in the order SYSCALLS.md gives: the flags, the buffers and their total (a frame of its own: KT13).
#[inline(never)]
fn write_prelude<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    vectored: bool,
) -> Result<(u64, Vec<Iov>, usize), Status> {
    if vectored {
        ipc::socket_check(&c.objs, &c.handles, h(a, 0), Rights::WRITE)?;
        let (flags, iov, total) = read_vector(a, c, abi::socket_write_flags::ALL, true)?;
        ipc::socket_write_args(total, flags)?;
        if a[3] != 0 {
            // (OQ2, in the documented order: the joined length (a handle is placed at a byte's position, so an empty write has none), then the carried handle's
            // BAD_HANDLE and ACCESS_DENIED, then NOT_SUPPORTED for a pair made without RIGHTS)
            if total == 0 {
                return Err(Status::InvalidArgs);
            }
            ipc::socket_rights_check(&c.objs, &c.handles, h(a, 0), h(a, 3))?;
        }
        Ok((flags, iov, total))
    } else {
        let (len, flags) = (a[2] as usize, a[3]);
        ipc::socket_write_check(&c.objs, &c.handles, h(a, 0), len, flags)?;
        Ok((flags, Vec::new(), len))
    }
}

/// The joined bytes of the buffers, `total` of them, copied in a piece at a time (INVALID_ARGS for memory that is not readable). A frame of its own (KT13).
#[inline(never)]
fn gather<M: PhysMem>(c: &mut Ctx<'_, M>, iov: &[Iov], total: usize) -> Result<Vec<u8>, Status> {
    // (the common case, a plain write or a vector of one: the copy-in's own buffer is the bytes, with no second allocation and no second copy)
    let mut live = iov.iter().filter(|e| e.len > 0);
    if let (Some(one), None) = (live.next(), live.next()) {
        return user_bytes(c, one.ptr, total);
    }
    let mut data: Vec<u8> = Vec::new();
    data.try_reserve_exact(total)
        .map_err(|_| Status::NoMemory)?;
    let mut err = None;
    let ok = Cursor::new(iov).gather(0, total, &mut data, |addr, n, out| {
        match user_bytes(c, addr, n) {
            Ok(bytes) => {
                out.extend_from_slice(&bytes);
                true
            }
            Err(e) => {
                err = Some(e);
                false
            }
        }
    });
    if ok {
        Ok(data)
    } else {
        Err(err.unwrap_or(Status::InvalidArgs))
    }
}

/// `socket_read(h, buf, max)` (`vectored` false) or `socket_readv(h, args, size)`: the claim, the destinations checked against what it will deliver, the copy
/// (or the deferral of a big one), the commit; with PEEK the bytes are copied and nothing is claimed.
#[inline(never)]
pub(crate) fn read<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>, vectored: bool) -> Reply {
    let (flags, iov, max) = match read_prelude(a, c, vectored) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let one = [Iov {
        ptr: a[1],
        len: a[2],
    }];
    let segs: &[Iov] = if vectored { &iov } else { &one };
    let at = abi::socket_read_flags::upto_of(flags);
    // (OQ2: RIGHTS asks for the handle of the record the read takes, as the call's third result)
    let want = flags & abi::socket_read_flags::RIGHTS != 0;
    if flags & abi::socket_read_flags::PEEK != 0 {
        return peek(a, c, segs, (max, at), want);
    }
    read_claimed(a, c, (segs, max, at), (vectored, want))
}

/// Room for the handle a read with RIGHTS may take, made before anything is claimed (OQ2, H7): `Some(true)` when the table has a free slot and the memory for it. A
/// frame of its own (KT13).
#[inline(never)]
fn rights_room<M: PhysMem>(c: &mut Ctx<'_, M>, want: bool) -> Result<Option<bool>, Status> {
    if !want {
        return Ok(None);
    }
    let t = c.handles.table();
    t.reserve(1)?;
    Ok(Some(t.room() > 0))
}

/// The claim, the copy and the commit of a read that is not a peek (a frame of its own: KT13).
#[inline(never)]
fn read_claimed<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    (iov, max, at): (&[Iov], usize, Option<u64>),
    (vectored, want): (bool, bool),
) -> Reply {
    let room = match rights_room(c, want) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let mut claim = match read_copy(a, c, (iov, max, at), (vectored, room)) {
        Ok(ReadCopied::Done(claim)) => claim,
        Ok(ReadCopied::Deferred(claim, iov)) => return defer(a, c, claim, iov, vectored),
        Err(e) => return fail(e),
    };
    commit_read(c, &mut claim, want)
}

/// The commit of a read that copied (a frame of its own: KT13): with RIGHTS, the handle of the record it took goes in the table, in whose slot the room was made before the claim
/// (the table is held from then to here).
#[inline(never)]
fn commit_read<M: PhysMem>(c: &mut Ctx<'_, M>, claim: &mut ipc::ReadClaim, want: bool) -> Reply {
    let n = claim.n();
    if !want {
        return match ipc::socket_commit(&mut c.objs, claim, c.mem.ledger()) {
            Ok(()) => Ok((Some(n as u64), None)),
            Err(e) => fail(e),
        };
    }
    match ipc::socket_commit_rights(&mut c.objs, claim, c.mem.ledger()) {
        Ok(taken) => Ok((
            Some(n as u64),
            Some(rights_handle(&mut c.objs, c.handles.table(), taken)),
        )),
        Err(e) => fail(e),
    }
}

/// The handle of the rights record a committed read took, put in the caller's table (0: it took none): the slot was made before the claim and the table is held since. A frame
/// of its own (KT13).
#[inline(never)]
pub(crate) fn rights_handle(
    objs: &mut ipc::Kobjs,
    table: &mut kcore::handle::HandleTable,
    taken: Option<kcore::handle::Entry>,
) -> u64 {
    let Some(e) = taken else { return 0 };
    match table.insert(objs, e.obj, e.rights) {
        Ok(h) => h.0,
        Err(_) => {
            // (not reached: the room was made and the table held; the handle is closed, not lost with a reference)
            objs.release(e.obj);
            0
        }
    }
}

/// The checks of a read before its claim: the flags, the buffers and their total (a frame of its own: KT13).
#[inline(never)]
fn read_prelude<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    vectored: bool,
) -> Result<(u64, Vec<Iov>, usize), Status> {
    if vectored {
        ipc::socket_check(&c.objs, &c.handles, h(a, 0), Rights::READ)?;
        let (flags, iov, max) = read_vector(a, c, abi::socket_read_flags::ALL, false)?;
        Ok((flags, iov, max))
    } else {
        Ok((0, Vec::new(), a[2] as usize))
    }
}

/// A big read left for the caller to copy with no lock held (a frame of its own: KT13).
#[inline(never)]
fn defer<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    claim: ipc::ReadClaim,
    iov: Box<[Iov]>,
    vectored: bool,
) -> Reply {
    let n = claim.n();
    c.deferred = Some(Deferred {
        bytes_at: a[1],
        handles_at: 0,
        read: DeferredRead::Socket(claim),
        iov: vectored.then_some(iov),
    });
    Ok((Some(n as u64), None))
}

/// What the claim and the copy of a socket read left.
enum ReadCopied {
    /// The bytes were copied out: the claim is for the commit.
    Done(ipc::ReadClaim),
    /// A big read left for the caller to copy with no lock held (`Deferred`), with the buffers it goes to.
    Deferred(ipc::ReadClaim, Box<[Iov]>),
}

/// The claim and the copy of a socket read (OD161: what a read would deliver is checked against the destinations and copied out before anything is
/// removed, so a bad pointer or a failed copy never loses data). The pages the read took are its own while it copies: no lock of the end is held. A big read
/// with `defer_out` is not copied here but left for the caller. A frame of its own (KT13).
#[inline(never)]
fn read_copy<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    (iov, max, at): (&[Iov], usize, Option<u64>),
    (vectored, room): (bool, Option<bool>),
) -> Result<ReadCopied, Status> {
    let claim = ipc::socket_claim_rights(&mut c.objs, &c.handles, h(a, 0), (max, at), room)?;
    copy_claimed(c, claim, (iov, vectored))
}

/// The copy of a read's claim (a frame of its own: KT13): see `read_copy`.
#[inline(never)]
fn copy_claimed<M: PhysMem>(
    c: &mut Ctx<'_, M>,
    mut claim: ipc::ReadClaim,
    (iov, vectored): (&[Iov], bool),
) -> Result<ReadCopied, Status> {
    let n = claim.n();
    if let Err(e) = verify_destinations(c, iov, n) {
        ipc::socket_abort(&mut c.objs, &mut claim);
        return Err(e);
    }
    if c.defer_out && n >= OUTSIDE_COPY_MIN {
        // (a plain read's one buffer is `a[1]`: the deferred copy knows it by `bytes_at`; a vector's are kept)
        let kept: Box<[Iov]> = if vectored {
            match boxed(iov) {
                Some(b) => b,
                None => {
                    ipc::socket_abort(&mut c.objs, &mut claim);
                    return Err(Status::NoMemory);
                }
            }
        } else {
            Box::default()
        };
        return Ok(ReadCopied::Deferred(claim, kept));
    }
    if let Err(e) = copy_out(c, &claim, iov) {
        ipc::socket_abort(&mut c.objs, &mut claim);
        return Err(e);
    }
    Ok(ReadCopied::Done(claim))
}

/// A copy of the buffers on the heap, or `None` when it has no room.
fn boxed(iov: &[Iov]) -> Option<Box<[Iov]>> {
    let mut v: Vec<Iov> = Vec::new();
    v.try_reserve_exact(iov.len()).ok()?;
    v.extend_from_slice(iov);
    Some(v.into_boxed_slice())
}

/// The first `n` bytes of the joined buffers could be written (nothing is). A frame of its own (KT13).
#[inline(never)]
fn verify_destinations<M: PhysMem>(
    c: &mut Ctx<'_, M>,
    iov: &[Iov],
    n: usize,
) -> Result<(), Status> {
    let mut cur = Cursor::new(iov);
    let mut pos = 0u64;
    while (pos as usize) < n {
        let Some((addr, k)) = cur.piece(pos, n.saturating_sub(pos as usize)) else {
            return Err(Status::InvalidArgs);
        };
        verify_writable_in(c.aspace, &mut *c.mem, addr, k)?;
        pos = pos.saturating_add(k as u64);
    }
    Ok(())
}

/// The claimed bytes copied to the buffers, page by page. A frame of its own (KT13).
#[inline(never)]
fn copy_out<M: PhysMem>(
    c: &mut Ctx<'_, M>,
    claim: &ipc::ReadClaim,
    iov: &[Iov],
) -> Result<(), Status> {
    let mut cur = Cursor::new(iov);
    let mut pos = 0u64;
    for part in claim.slices() {
        cur.scatter(
            pos,
            part,
            |addr, bytes| copy_to_user_in(c.aspace, &mut *c.mem, addr, bytes),
            Status::InvalidArgs,
        )?;
        pos = pos.saturating_add(part.len() as u64);
    }
    Ok(())
}

/// A PEEK read: the end's bytes copied to the buffers, a page at a time with no lock held, and nothing taken. With RIGHTS (OQ2, OD466 (2)): the third result is a
/// **duplicate** of the handle of the record whose first byte the peeked bytes include (the peek is bounded at that record's span as a read is), made in the caller's table
/// (QUOTA with no room, nothing else changed); 0 for none; [`abi::socket_read_flags::PEEK_REFUSED`] when the handle has no DUPLICATE right (nothing is made for it). A frame of
/// its own (KT13).
#[inline(never)]
fn peek<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    iov: &[Iov],
    (max, at): (usize, Option<u64>),
    want: bool,
) -> Reply {
    match peek_run(a, c, iov, (max, at)) {
        Ok((n, rec)) if want => match peek_duplicate(c, rec) {
            Ok(third) => Ok((Some(n as u64), Some(third))),
            Err(e) => fail(e),
        },
        Ok((n, _)) => Ok((Some(n as u64), None)),
        Err(e) => fail(e),
    }
}

/// The peeked bytes copied to the caller's buffers a page at a time with no lock held, and the entry of the record they include, if any (a frame of its own: KT13).
#[inline(never)]
fn peek_run<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    iov: &[Iov],
    (max, at): (usize, Option<u64>),
) -> Result<(usize, Option<kcore::handle::Entry>), Status> {
    let mut buf: Vec<u8> = Vec::new();
    if buf.try_reserve_exact(PAGE).is_err() {
        return Err(Status::NoMemory);
    }
    buf.resize(PAGE, 0);
    let mut cur = Cursor::new(iov);
    let mut pos = 0u64;
    let (objs, handles, aspace, mem) = (&mut c.objs, &c.handles, &mut *c.aspace, &mut *c.mem);
    let mut copy = |bytes: &[u8]| {
        cur.scatter(
            pos,
            bytes,
            |addr, part| copy_to_user_in(aspace, &mut *mem, addr, part),
            Status::InvalidArgs,
        )?;
        pos = pos.saturating_add(bytes.len() as u64);
        Ok(())
    };
    ipc::socket_peek_rights(objs, handles, h(a, 0), (max, at), &mut buf, &mut copy)
}

/// The third result of a peek with RIGHTS: the duplicate of the record's handle, 0, or `PEEK_REFUSED`. A frame of its own (KT13).
#[inline(never)]
fn peek_duplicate<M: PhysMem>(
    c: &mut Ctx<'_, M>,
    rec: Option<kcore::handle::Entry>,
) -> Result<u64, Status> {
    let Some(e) = rec else { return Ok(0) };
    if !e.rights.contains(Rights::DUPLICATE) {
        return Ok(abi::socket_read_flags::PEEK_REFUSED);
    }
    // (a duplicate of an object a read took and closed since the peek looked is of nothing: none)
    Ok(ipc::socket_dup_entry(&mut c.objs, c.handles.table(), e)?.map_or(0, |h| h.0))
}
