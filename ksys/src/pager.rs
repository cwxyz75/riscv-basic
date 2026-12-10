//! Pagers (MM9, KERNEL-V1-SPEC 4.4): `pager_create`, `pager_supply`, `pager_fail`, and the steps of a thread's wait for a page. Pure: the kernel
//! blocks and wakes the threads; this decides what is asked of the pager, moves the frames, and says who to wake.

use crate::proc::Machine;
use crate::UserState;
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use alloc::vec::Vec;
use kcore::aspace::{PagerNeed, VmoError};
use kcore::handle::HandleTable;
use kcore::ipc::{self, Kobjs, Quota};
#[allow(unused_imports)]
use kcore::job::JobsAt;
use kcore::pager::Outcome;
use kcore::pagetable::PhysMem;
use kcore::sched::Tid;
use kcore::vmofam::MemAccess;

fn map_vmo_error(e: VmoError) -> Status {
    match e {
        VmoError::Gone => Status::BadHandle,
        VmoError::NoMemory => Status::NoMemory,
        VmoError::Quota => Status::Quota,
        VmoError::NotSuppliable => Status::BadState,
        VmoError::Busy | VmoError::NeedPager => Status::Retry,
        _ => Status::InvalidArgs,
    }
}

/// `pager_create() -> (pager, channel)`: a pager and the user end of the channel the kernel writes its requests on (it keeps the other end).
pub fn pager_create(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    me: u64,
    a: [u64; 6],
) -> Result<(u64, u64), Status> {
    let job = pager_room(us, jobs, me, a[0])?;
    pager_make(us, jobs, me, job)
}

/// `pager_create`'s room, before anything changes: the job `value` names (0: the caller's own; a job handle with MANAGE; AC4) and its creation policy (a pager and its
/// channel are made: either kind forbidden is ACCESS_DENIED), room for both handles (so that the inserts cannot fail and strand an end),
/// and room for the pager and its channel's end. A frame of its own (KT13).
#[inline(never)]
fn pager_room(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    me: u64,
    value: u64,
) -> Result<kcore::job::Payer, Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    // (both kinds in one payer: the pager and its channel are charged to it, T329)
    let payer = crate::payer_admit(
        &us.reg,
        &caller.handles,
        caller.job,
        jobs,
        (value, abi::deny::PAGER | abi::deny::CHANNEL),
    )?;
    if caller.handles.held_ref().room() < 2 {
        return Err(Status::Quota);
    }
    us.procs
        .get_mut(&me)
        .ok_or(Status::BadState)?
        .handles
        .held_mut()
        .reserve(2)
        .map_err(|_| Status::NoMemory)?;
    us.pagers.reserve_pager().map_err(|_| Status::NoMemory)?;
    Ok(payer)
}

/// `pager_create`'s objects: the channel (the caller gets the user end), and the pager's object and handle. A frame of its own (KT13).
#[inline(never)]
fn pager_make(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    me: u64,
    payer: kcore::job::Payer,
) -> Result<(u64, u64), Status> {
    let id = us.next_pager;
    let UserState {
        reg: objs_reg,
        sec: objs_sec,
        ktable,
        procs,
        pagers,
        ..
    } = us;
    let mut ktable_g = ktable.lock();
    let ktable: &mut kcore::handle::HandleTable = &mut ktable_g;
    let objs = &mut kcore::ipc::Kobjs::new(objs_reg, objs_sec);
    let mut q = Quota::new(jobs, payer);
    let (kernel_end, user_end) = request_channel(objs, ktable, &mut q, id)?;
    let handles = procs
        .get_mut(&me)
        .ok_or(Status::BadState)?
        .handles
        .held_mut();
    let (ph, ch, obj) =
        pager_make_tail(objs, (handles, ktable), &mut q, id, (kernel_end, user_end))?;
    us.next_pager = id.saturating_add(1);
    pagers.create(id, obj);
    Ok((ph, ch))
}

/// `pager_make`'s two steps after the channel: the user end into the caller's table, then the pager's object and handle. A frame of its own (KT13).
#[inline(never)]
fn pager_make_tail(
    objs: &mut Kobjs,
    tables: (&mut HandleTable, &mut HandleTable),
    q: &mut Quota<'_>,
    id: u64,
    (kernel_end, user_end): (Handle, Handle),
) -> Result<(u64, u64, kcore::object::ObjId), Status> {
    let (handles, ktable) = tables;
    let ch = pager_user_end(objs, (handles, ktable), (kernel_end, user_end))?;
    let (ph, obj) = pager_object(objs, (handles, ktable), q, id, (ch, kernel_end))?;
    Ok((ph, ch.0, obj))
}

/// `pager_make`'s user end of the channel moved into the caller's table: its handle. The kernel's end goes on a refusal. A frame of its own (KT13).
#[inline(never)]
fn pager_user_end(
    objs: &mut Kobjs,
    (handles, ktable): (&mut HandleTable, &mut HandleTable),
    (kernel_end, user_end): (Handle, Handle),
) -> Result<Handle, Status> {
    let entry = ktable
        .remove_for_transfer(objs, user_end)
        .map_err(|_| Status::BadState)?;
    match handles.insert(objs, entry.obj, entry.rights) {
        Ok(h) => Ok(h),
        Err(e) => {
            let _ = ktable.close(objs, kernel_end);
            Err(e)
        }
    }
}

/// `pager_make`'s pager object (which keeps the kernel's end of the channel: OSP5 item 4) and the caller's handle to it; on a refusal the caller's channel
/// end and the kernel's go again. A frame of its own (KT13).
#[inline(never)]
fn pager_object(
    objs: &mut Kobjs,
    (handles, ktable): (&mut HandleTable, &mut HandleTable),
    q: &mut Quota<'_>,
    id: u64,
    (ch, kernel_end): (Handle, Handle),
) -> Result<(u64, kcore::object::ObjId), Status> {
    match ipc::pager_object_create_in(objs, handles, (id, kernel_end), Rights::PAGER, q) {
        Ok((ph, obj)) => Ok((ph.0, obj)),
        Err(e) => {
            let _ = handles.close(objs, ch);
            let _ = ktable.close(objs, kernel_end);
            Err(e)
        }
    }
}

/// The pager's request channel: both ends, with the kernel's end logged when the user end goes (KSC4: `reap_closed_channels` finds it without a look at every
/// pager's). Nothing is left on an error. A frame of its own (KT13).
#[inline(never)]
fn request_channel(
    objs: &mut ipc::Kobjs,
    ktable: &mut kcore::handle::HandleTable,
    q: &mut Quota<'_>,
    id: u64,
) -> Result<(abi::Handle, abi::Handle), Status> {
    let (kernel_end, user_end) = ipc::channel_create_in(objs, ktable, q)?;
    ipc::channel_watch_peer_close(objs, ktable, kernel_end, kcore::object::CLOSE_PAGER, id)
        .inspect_err(|_| {
            let _ = ktable.close(objs, kernel_end);
            let _ = ktable.close(objs, user_end);
        })?;
    Ok((kernel_end, user_end))
}

/// What a supply or a failure needs of its arguments: the pager, the VMO (one of that pager's), and the page range.
fn range<M: PhysMem>(
    us: &UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: &[u64; 6],
) -> Result<(u64, u64, u64, u64), Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let pager = ipc::pager_of(&us.reg, &caller.handles, Handle(a[0]), Rights::MANAGE)?;
    let vmo = ipc::vmo_of(&us.reg, &caller.handles, Handle(a[1]), Rights::NONE)?;
    let (offset, length) = (a[2], a[3]);
    if !offset.is_multiple_of(4096) || !length.is_multiple_of(4096) || length == 0 {
        return Err(Status::InvalidArgs);
    }
    let (first, count) = pager_window(mem.fam(vmo).vmos, pager, vmo, offset / 4096, length / 4096)?;
    // (KW1, AC7: every range call works over its range in one section, so the range is capped, after it is known to be the pager's and inside the VMO and
    // before anything else is looked at)
    if count > abi::limits::MAX_PAGER_RANGE_PAGES {
        return Err(Status::TooBig);
    }
    Ok((pager, vmo, first, count))
}

/// `range`'s VMO checks: one of this pager's (a VMO of another pager is not this pager's to fill), and the pages inside it. A frame of its own
/// (KT13).
#[inline(never)]
fn pager_window(
    vmos: &kcore::aspace::Vmos,
    pager: u64,
    vmo: u64,
    first: u64,
    count: u64,
) -> Result<(u64, u64), Status> {
    match vmos.pager_of(vmo) {
        Some((p, _)) if p == pager => {}
        Some(_) => return Err(Status::AccessDenied),
        None => return Err(Status::InvalidArgs),
    }
    let size = vmos.pages(vmo).ok_or(Status::BadHandle)?;
    if first.checked_add(count).is_none_or(|end| end > size) {
        return Err(Status::InvalidArgs);
    }
    Ok((first, count))
}

/// `pager_supply(pager, vmo, offset, length, source, source_offset)`: move the pages of `source` (an anonymous VMO of the caller's, WRITE) to
/// the pager's VMO and wake the threads waiting for them. The frames are not copied; the charge follows them. The one-go form (the host tests): the
/// three parts the kernel runs as sections of their own with a switch point between them (`pager_supply_begin`, the walk, `pager_supply_finish`), in a
/// section that holds every space the walk visits.
pub fn pager_supply<M: PhysMem>(
    us: &mut UserState,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    machine: &mut impl Machine,
    me: u64,
    a: [u64; 6],
) -> Result<(), Status> {
    let mut call = SupplyCall::EMPTY;
    pager_supply_begin(us, mem, me, a, &mut call)?;
    crate::walks::walk_all((&us.procs, spaces), mem, machine, &mut call.walk);
    pager_supply_finish(us, mem, &call)
}

/// A `pager_supply` its first section began (T335 C): the pages to move, and the walk that takes the source's pages out of every space that maps
/// them, a space at a time (`crate::walks`), before the last section moves them (`pager_supply_finish`).
#[derive(Clone, Copy, Debug)]
pub struct SupplyCall {
    pager: u64,
    vmo: u64,
    first: u64,
    count: u64,
    src: u64,
    sfirst: u64,
    /// The walk over the source's mappings.
    pub walk: crate::VmoWalk,
}

impl SupplyCall {
    /// The source VMO (the one the supply's fence holds off).
    pub fn source(&self) -> u64 {
        self.src
    }

    /// No supply (the place the caller keeps one in before `pager_supply_begin` fills it). A constant (KT13).
    pub const EMPTY: SupplyCall = SupplyCall {
        pager: 0,
        vmo: 0,
        first: 0,
        count: 0,
        src: 0,
        sfirst: 0,
        walk: crate::VmoWalk::EMPTY,
    };
}

/// `pager_supply`'s first section (holding no `AS` lock): every argument checked, and refused for what is wrong with the VMOs before any mapping
/// is touched; then the source is marked as supplying (`Vmos::supply_hold`: from here a fault on it is held off, and a call that would change it
/// waits for the supply, lending, and is made again: OD284) and the walk over its mappings begins, in that same hold of its family's lock. The kernel then runs the walk and, **always**,
/// `pager_supply_finish`, which takes the mark down.
pub fn pager_supply_begin<M: PhysMem>(
    us: &UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
    call: &mut SupplyCall,
) -> Result<(), Status> {
    let (pager, vmo, first, count, src, sfirst) = supply_args(us, mem, me, &a)?;
    let f = mem.fam(src);
    f.vmos
        .supply_hold(src, sfirst, count)
        .map_err(map_vmo_error)?;
    (
        call.pager,
        call.vmo,
        call.first,
        call.count,
        call.src,
        call.sfirst,
    ) = (pager, vmo, first, count, src, sfirst);
    call.walk
        .begin_own(f.vmos, (src, sfirst, count), crate::WalkEnd::Supply);
    Ok(())
}

/// `pager_supply`'s last section (holding no `AS` lock), once the walk has taken the source's pages out of every space: the frames move (two phases,
/// T305 B: out of the source under its family, into the pager's VMO under the other), the source's mark goes, and the waits for the pages that moved
/// end, whatever the call answers (the kernel wakes them with `drain_woken`).
pub fn pager_supply_finish<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    call: &SupplyCall,
) -> Result<(), Status> {
    let (moved, err) = match kcore::vmofam::supply_held(
        mem,
        (call.vmo, call.first),
        call.count,
        (call.src, call.sfirst),
    ) {
        Ok(n) => (n, None),
        Err((n, e)) => {
            // (refused before any page moved, by a writeback walk over the destination: nothing changed, so the call waits for that walk,
            // lending, and is made again, `walk_refused`; once pages have moved, RETRY as before)
            if n == 0 && e == kcore::aspace::VmoError::Busy {
                let _ = mem.fam(call.vmo).vmos.busy_for_call(call.vmo);
            }
            (n, Some(e))
        }
    };
    us.pagers.supply(call.pager, call.vmo, call.first, moved);
    match err {
        Some(e) => Err(map_vmo_error(e)),
        None => Ok(()),
    }
}

/// `pager_supply`'s arguments, checked (refused for what is wrong with the VMOs before any mapping is touched): the pager, the VMO and its pages,
/// and the source and its first page. A frame of its own (KT13).
#[allow(clippy::type_complexity)]
#[inline(never)]
fn supply_args<M: PhysMem>(
    us: &UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: &[u64; 6],
) -> Result<(u64, u64, u64, u64, u64, u64), Status> {
    // (the source's handle is looked at before `range`'s section, OSP4 part 2: `OBJ` before `VMO`; its error still comes after `range`'s)
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let src = ipc::vmo_of(&us.reg, &caller.handles, Handle(a[4]), Rights::WRITE);
    let (pager, vmo, first, count) = range(us, mem, me, a)?;
    let src = src?;
    let soffset = a[5];
    if !soffset.is_multiple_of(4096) {
        return Err(Status::InvalidArgs);
    }
    let sfirst = soffset / 4096;
    if src == vmo {
        return Err(Status::InvalidArgs);
    }
    supply_sides(us, mem, (vmo, first), count, (src, sfirst))?;
    Ok((pager, vmo, first, count, src, sfirst))
}

/// `supply_args`'s checks of the two VMOs, each side read under its own family; the refusals come in the order of a single store's
/// `supply_check`. V1: a process of another job than the source's holds its mapping on the promise that touching it never fails; taking pages
/// from under it would break that (as `vmo_decommit` refuses). A frame of its own (KT13).
#[inline(never)]
fn supply_sides<M: PhysMem>(
    us: &UserState,
    mem: &mut dyn MemAccess<M>,
    (vmo, first): (u64, u64),
    count: u64,
    (src, sfirst): (u64, u64),
) -> Result<(), Status> {
    let d = mem.fam(vmo).vmos.supply_side(vmo, first, count);
    let f = mem.fam(src);
    let s = f.vmos.supply_side(src, sfirst, count);
    let src_job = f.vmos.job_of(src).ok_or(Status::BadHandle)?;
    // (the stranger check, a bounded look: RETRY when its budget ends, nothing changed, KW1)
    crate::proc::stranger_verdict(&us.procs, &mut *f.vmos, src, (sfirst, count), src_job)?;
    kcore::aspace::supply_judge(d, first, s, sfirst, count).map_err(map_vmo_error)
}

/// `pager_fail(pager, vmo, offset, length, status)`: the pager cannot supply these pages; the threads waiting for them fail with `status`
/// (a faulting thread takes a PAGER exception, a kernel copy returns it). Returns the threads to wake.
pub fn pager_fail<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<(), Status> {
    let (pager, vmo, first, count) = range(us, mem, me, &a)?;
    // (a failure the reader can act on: not OK, and not one of the codes that mean "try again" or "stopped by the caller")
    let status = i32::try_from(a[4] as i64)
        .ok()
        .and_then(Status::from_code)
        .filter(|s| {
            !matches!(
                s,
                Status::Ok | Status::ShouldWait | Status::Retry | Status::Interrupted
            )
        })
        .ok_or(Status::InvalidArgs)?;
    us.pagers.fail(pager, vmo, first, count, status);
    Ok(())
}

/// The last handle to a pager was closed (`p` is the destroyed object's body, which kept the kernel's end of its channel: OSP5 item 4): the waits for its
/// pages fail, and that end goes. Nothing is looked up to find the end, and nothing is allocated (KT9).
pub fn pager_destroyed<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    p: ipc::PagerObj,
) {
    pager_gone(us, mem, p.id);
    let UserState {
        reg: objs_reg,
        sec: objs_sec,
        ktable,
        ..
    } = us;
    let mut ktable_g = ktable.lock();
    let ktable: &mut kcore::handle::HandleTable = &mut ktable_g;
    let objs = &mut kcore::ipc::Kobjs::new(objs_reg, objs_sec);
    let _ = ktable.close(objs, p.end);
}

/// The kernel's end of live pager `pager`'s request channel: in the pager's object, read under its lock (OSP5 item 4), the object found by the pager's id.
/// `None` for a pager that is gone (dead or destroyed: nothing is written to it any more).
pub fn pager_end(us: &UserState, pager: u64) -> Option<Handle> {
    ipc::pager_end(&us.reg, us.pagers.object(pager)?)
}

/// A pager is dead: the waits for its pages fail, and if it was a swap area (T324) its I/O is undone and its window unpinned (`swap::swap_died`).
fn pager_gone<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>, pager: u64) {
    us.pagers.destroy(pager);
    crate::swap::swap_died(us, mem, pager);
    // (every caller goes on to take objects: no section is left open, OSP4 part 2)
    mem.end();
}

/// Write the requests of `pager` that have not been written yet (its channel was full), oldest first, until one does not fit. Returns the
/// threads to wake if the pager's channel turned out to have no reader any more (every wait for its pages fails).
pub fn pager_flush<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>, pager: u64) {
    let Some(end) = pager_end(us, pager) else {
        return;
    };
    if us.swap.is_area(pager) {
        swap_flush(us, mem, pager, end);
        return;
    }
    while let Some(r) = us.pagers.unsent(pager) {
        if !flush_one(us, mem, (pager, end), r) {
            return;
        }
    }
}

/// One unsent request of `pager_flush`, written on the pager's channel: whether to go on with the next (`false`: the pager went, or the channel is full and
/// the request stays pending). A frame of its own (KT13).
#[inline(never)]
fn flush_one<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    (pager, end): (u64, Handle),
    r: kcore::pager::Request,
) -> bool {
    let Some((_, key)) = mem.fam(r.vmo).vmos.pager_of(r.vmo) else {
        us.pagers.sent(pager); // (its VMO is gone: nobody can need the page)
        mem.end();
        return true;
    };
    mem.end(); // (OBJ comes before the family, and `HT` before both: the kernel's table is taken with no section open)
    flush_write(us, mem, (pager, end), key, r)
}

/// `flush_one`'s write under the kernel's table (a frame of its own: KT13).
#[inline(never)]
fn flush_write<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    (pager, end): (u64, Handle),
    key: u64,
    r: kcore::pager::Request,
) -> bool {
    let UserState {
        reg: objs_reg,
        sec: objs_sec,
        ktable,
        pagers,
        ..
    } = us;
    let mut ktable_g = ktable.lock();
    let ktable: &mut kcore::handle::HandleTable = &mut ktable_g;
    let objs = &mut kcore::ipc::Kobjs::new(objs_reg, objs_sec);
    if ipc::channel_peer_closed(objs, ktable, end) {
        drop(ktable_g); // (the kernel table's lock is let go before the pager's end)
        pager_gone(us, mem, pager);
        return false;
    }
    let mut msg = Vec::new();
    for w in [key, r.page.saturating_mul(4096), 4096, abi::pager::READ, 0] {
        msg.extend_from_slice(&w.to_le_bytes());
    }
    let written = ipc::channel_write_in(objs, ktable, end, &msg, &[], mem.ledger());
    mem.end(); // (the ledger's gate the write entered is let go before the next request takes the table again)
    match written {
        Ok(()) => {
            pagers.sent(pager);
            true
        }
        // (full, or the pager's job has no room for the message: the request stays pending and the waiter's wait goes on)
        Err(_) => false,
    }
}

/// `pager_flush` of a swap area (T324): the requests built and not yet written go on the channel (lowest window page first), then the reads that were
/// waiting for a window page or a frame are begun, until something does not fit.
#[inline(never)]
fn swap_flush<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    area: u64,
    end: abi::Handle,
) {
    // (bounded: each pass of the loop writes a request, begins a read or ends one request of `Pagers::unsent`, and the window holds a bounded number)
    for _ in 0..abi::swap::WINDOW_MAX.saturating_mul(4).saturating_add(64) {
        // (the section a step left open (a read begun or found gone, an answer) ends before the channel is taken: OBJ comes first, OSP4 part 2)
        mem.end();
        if ipc::channel_peer_closed(&us.reg, &us.ktable, end) {
            pager_gone(us, mem, area);
            return;
        }
        if us.swap.unsent(area).is_some() {
            if !swap_write_request(us, mem, area, end) {
                return;
            }
            continue;
        }
        if !swap_begin_read(us, mem, area) {
            return;
        }
    }
}

/// One request built and not yet written goes on the area's channel. False when it did not fit (it stays queued, and the next flush tries again).
#[inline(never)]
fn swap_write_request<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    area: u64,
    end: abi::Handle,
) -> bool {
    let Some((idx, io)) = us.swap.unsent(area) else {
        return true;
    };
    let kind = match io.kind {
        kcore::swap::Kind::Write => abi::swap::WRITE,
        kcore::swap::Kind::Read => abi::swap::READ,
    };
    let local = io.slot & ((1u64 << kcore::job::SWAP_AREA_SHIFT) - 1);
    // (on the stack: the request is built where the machine may be out of frames)
    let msg = request_bytes([kind, idx as u64, local, 4096, 0]);
    if write_request(us, mem, end, &msg) {
        us.swap.mark_sent(area, idx);
        true
    } else {
        // (full, or the pager's job has no room for the message)
        false
    }
}

/// A swap request's five words as the bytes of the message (little-endian).
#[inline(never)]
fn request_bytes(words: [u64; 5]) -> [u8; 40] {
    let mut msg = [0u8; 40];
    for (i, w) in words.iter().enumerate() {
        let at = i.saturating_mul(8);
        if let Some(dst) = msg.get_mut(at..at.saturating_add(8)) {
            dst.copy_from_slice(&w.to_le_bytes());
        }
    }
    msg
}

/// The request goes on the area's channel: whether it was written.
#[inline(never)]
fn write_request<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    end: abi::Handle,
    msg: &[u8; 40],
) -> bool {
    let UserState {
        reg: objs_reg,
        sec: objs_sec,
        ktable,
        ..
    } = us;
    let mut ktable_g = ktable.lock();
    let ktable: &mut kcore::handle::HandleTable = &mut ktable_g;
    let objs = &mut kcore::ipc::Kobjs::new(objs_reg, objs_sec);
    ipc::channel_write_in(objs, ktable, end, msg, &[], mem.ledger()).is_ok()
}

/// The next wait for a page that is out on swap (or for room) begins its read. False when there is none or it must wait (no window page, no frame, the area
/// died).
#[inline(never)]
fn swap_begin_read<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>, area: u64) -> bool {
    let Some(r) = us.pagers.unsent(area) else {
        return false;
    };
    if r.vmo == kcore::swap::ROOM_VMO {
        us.pagers.sent(area); // (a wait for room has nothing to send: a write that completes ends it)
        return true;
    }
    let need = PagerNeed {
        pager: area,
        vmo: r.vmo,
        page: r.page,
    };
    match kcore::swap::in_begin(mem, &mut us.swap, need) {
        kcore::swap::Fetch::Started(_) | kcore::swap::Fetch::Joined => {
            us.pagers.sent(area);
            true
        }
        kcore::swap::Fetch::Gone => {
            us.pagers.sent(area);
            if mem.fam(r.vmo).vmos.still_needed(need) {
                // (a page of a pager's VMO made over this pager, which is a swap area: nothing here can supply it)
                us.pagers.fail(area, r.vmo, r.page, 1, Status::BadState);
            } else {
                // (the page is back, or its VMO went: the waiters look again)
                us.pagers.supply(area, r.vmo, r.page, 1);
            }
            true
        }
        kcore::swap::Fetch::Dead => {
            pager_gone(us, mem, area);
            false
        }
        kcore::swap::Fetch::NoWindow | kcore::swap::Fetch::NoFrame => false,
    }
}

/// A thread is about to wait for `need`: register it and queue the request (once per page, however many wait). `Err` when the pager is gone
/// (the access fails). Returns the threads to wake (if writing the request found the pager's channel closed, that includes this one).
pub fn pager_wait_begin<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    tid: Tid,
    need: PagerNeed,
) -> Result<(), Status> {
    // (T324: a wait for room, or for a page that is out on swap: the area's own checks)
    if need.vmo == kcore::swap::ROOM_VMO {
        crate::swap::room_check(us, need.pager)?;
    } else if us.swap.is_area(need.pager) {
        if !us.swap.alive(need.pager) {
            return Err(Status::PeerClosed);
        }
        if mem.fam(need.vmo).vmos.swap_still_needed(need).is_none() {
            if mem.fam(need.vmo).vmos.still_needed(need) {
                // (a page of a pager's VMO whose pager is a swap area: the area supplies swap pages only)
                return Err(Status::BadState);
            }
            return Ok(());
        }
    } else if mem.fam(need.vmo).vmos.swap_still_needed(need).is_some() {
        // (a page out on an area that is gone: its pager died and the area was removed with its last slot's pages still here)
        return Err(Status::PeerClosed);
    } else if !mem.fam(need.vmo).vmos.still_needed(need) {
        // (a page supplied since the call found it missing, or a VMO that is gone, is nothing to wait for)
        return Ok(());
    }
    // (the VMO's section ends before the channel is looked at: OSP4 part 2)
    mem.end();
    // a pager whose channel has no reader is dead, whether or not it has anything to write
    if let Some(end) = pager_end(us, need.pager) {
        if ipc::channel_peer_closed(&us.reg, &us.ktable, end) {
            pager_gone(us, mem, need.pager);
            return Err(Status::PeerClosed);
        }
    }
    us.pagers.wait(tid, need.pager, need.vmo, need.page)?;
    pager_flush(us, mem, need.pager);
    Ok(())
}

/// The pagers whose request channel has lost its reader, as the scan finds them: every pager that is still alive and whose channel's user end is gone
/// (KSC4: the index `reap_closed_channels` takes them from replaced this look at every pager; it stays as the oracle of the tests, and as the fallback
/// should the log have lost an entry).
pub fn closed_pagers_scan(us: &UserState) -> Vec<u64> {
    let mut v: Vec<u64> = us
        .pagers
        .live()
        .filter(|&(_, o)| end_closed(us, o))
        .map(|(p, _)| p)
        .collect();
    v.sort_unstable();
    v
}

/// Has pager object `o`'s request channel lost its reader?
fn end_closed(us: &UserState, o: kcore::object::ObjId) -> bool {
    ipc::pager_end(&us.reg, o).is_some_and(|h| ipc::channel_peer_closed(&us.reg, &us.ktable, h))
}

/// The request channel of a pager lost its reader (its user end's last handle went): the pager is dead and every wait for its pages fails.
/// The kernel calls this after objects were destroyed. ORG1: the registry counts the deaths of watched peers (`Shared::dead_peers_take`), so a notify costs
/// one swap when none died, and a look at every pager's channel (as `closed_pagers_scan`) when some did.
pub fn reap_closed_channels<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>) {
    if us
        .objs()
        .shared()
        .dead_peers_take(kcore::object::CLOSE_PAGER)
        == 0
    {
        return;
    }
    // (one at a time, so that no list is made: this runs where nothing may be refused)
    loop {
        let found = us.pagers.live().find(|&(_, o)| end_closed(us, o));
        let Some((p, _)) = found else { return };
        pager_gone(us, mem, p);
    }
}

/// The thread's wait is over (or abandoned): forget it. `None`: it ended without a result (killed or interrupted).
pub fn pager_wait_end(us: &mut UserState, tid: Tid) -> Option<Outcome> {
    us.pagers.cancel(tid)
}

/// Is a wait's result in?
pub fn pager_wait_done(us: &UserState, tid: Tid) -> bool {
    us.pagers.result(tid).is_some()
}

/// The most dirty runs one `pager_query_dirty` reports: a larger buffer is used up to this (`avail` says how many there were, and a narrower window
/// asks for the rest).
pub const MAX_DIRTY_RANGES: u64 = 256;

/// `pager_query_dirty(pager, vmo, offset, length, buffer, entries) -> (actual, avail)` (T317; Zircon's `zx_pager_query_dirty_ranges`): the runs of
/// dirty pages of the pager's VMO inside the window, as pairs of little-endian words (byte offset, byte length) in `buffer`, at most `entries` of
/// them (and `MAX_DIRTY_RANGES`); `actual` of them were written, `avail` is how many there are. A page in transit is not dirty. Asking about the whole
/// VMO is the pager looking: the next page to go dirty is announced to it again (the request of kind WRITEBACK).
pub fn pager_query_dirty<M: PhysMem>(
    us: &mut UserState,
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<(u64, u64), Status> {
    let (vmo, first, count, entries) = query_args(us, space, mem, me, &a)?;
    let (bytes, actual, avail) = dirty_runs_bytes(mem, (vmo, first, count), entries)?;
    if actual > 0 {
        kcore::usercopy::copy_to_user_verified_in(space, mem, a[4], &bytes)?;
    }
    Ok((actual as u64, avail as u64))
}

/// `pager_query_dirty`'s arguments, checked: the VMO and the window, and how many entries (at most `MAX_DIRTY_RANGES`) the buffer is verified writable
/// for (first: a refusal changes nothing, and the copy after the query cannot fault). A frame of its own (KT13).
#[inline(never)]
fn query_args<M: PhysMem>(
    us: &UserState,
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: &[u64; 6],
) -> Result<(u64, u64, u64, usize), Status> {
    let (_, vmo, first, count) = range(us, mem, me, a)?;
    let entries = a[5].min(MAX_DIRTY_RANGES) as usize;
    if entries > 0 {
        kcore::usercopy::verify_writable_in(space, mem, a[4], entries.saturating_mul(16))?;
    }
    Ok((vmo, first, count, entries))
}

/// The dirty runs of a window as the bytes `pager_query_dirty` writes (little-endian byte offset and byte length for each), with how many were
/// written and how many there are. A frame of its own (KT13).
#[inline(never)]
fn dirty_runs_bytes<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (vmo, first, count): (u64, u64, u64),
    entries: usize,
) -> Result<(Vec<u8>, usize, usize), Status> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    runs.try_reserve_exact(entries)
        .map_err(|_| Status::NoMemory)?;
    runs.resize(entries, (0, 0));
    let mut bytes: Vec<u8> = Vec::new();
    bytes
        .try_reserve_exact(entries.saturating_mul(16))
        .map_err(|_| Status::NoMemory)?;
    let (actual, avail) = mem
        .fam(vmo)
        .vmos
        .dirty_query(vmo, first, count, &mut runs)
        .map_err(map_vmo_error)?;
    for &(page, pages) in runs.iter().take(actual) {
        bytes.extend_from_slice(&page.saturating_mul(4096).to_le_bytes());
        bytes.extend_from_slice(&pages.saturating_mul(4096).to_le_bytes());
    }
    Ok((bytes, actual, avail))
}

/// `pager_writeback_begin(pager, vmo, offset, length) -> pages` (T317; Zircon's `ZX_PAGER_OP_WRITEBACK_BEGIN`): every dirty page of the window is in
/// transit, and the pager may read the VMO and write it out. Every mapping of those pages loses its write permission in every address space, and
/// every hart that ran such a space drops its translations, **before the call returns** (TLB2: a store that would not be seen is not possible once the
/// pager reads); the next store faults, and makes the page dirty again, which `pager_writeback_done` leaves so. Returns how many pages went in
/// transit. The one-go form (the host tests): `pager_writeback_start`, the walk and its end, in a section that holds every space the walk visits.
pub fn pager_writeback_begin<M: PhysMem>(
    us: &mut UserState,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    machine: &mut impl Machine,
    me: u64,
    a: [u64; 6],
) -> Result<u64, Status> {
    let mut w = crate::VmoWalk::EMPTY;
    let moved = pager_writeback_start(us, mem, me, a, &mut w)?;
    if moved > 0 {
        crate::walks::walk_all((&us.procs, spaces), mem, machine, &mut w);
        crate::walks::walk_end(mem, &w);
    }
    Ok(moved)
}

/// `pager_writeback_begin`'s first section (holding no `AS` lock): the dirty pages of the window go in transit and, when any did, the VMO is marked
/// (`Vmos::protect_begin`: another range call, supply or writeback of it waits for the walk's end, lending, and is made again: OD284) and the walk that takes the write
/// permission off its mappings of the window begins, in the same hold of the family's lock (T335 C). The kernel runs the walk a space at a time and
/// then its end (`crate::walks::walk_end`) before the call returns: when any page went in transit (the answer is not 0), `walk` is that walk. A VMO a
/// walk is under way for already is RETRY, and nothing changed.
pub fn pager_writeback_start<M: PhysMem>(
    us: &UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
    walk: &mut crate::VmoWalk,
) -> Result<u64, Status> {
    let (_, vmo, first, count) = range(us, mem, me, &a)?;
    let f = mem.fam(vmo);
    let moved = f
        .vmos
        .writeback_begin(vmo, first, count)
        .map_err(map_vmo_error)?;
    if moved == 0 {
        return Ok(0);
    }
    // (cannot be refused: `writeback_begin` refused a VMO with a walk under way, in this same hold)
    f.vmos.protect_begin(vmo).map_err(map_vmo_error)?;
    walk.begin_own(f.vmos, (vmo, first, count), crate::WalkEnd::Writeback);
    Ok(moved)
}

/// `pager_writeback_done(pager, vmo, offset, length) -> pages` (T317; Zircon's `ZX_PAGER_OP_WRITEBACK_END`): every page of the window still in
/// transit is clean. A page written since the begin is dirty and stays so. Returns how many became clean.
pub fn pager_writeback_done<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<u64, Status> {
    let (_, vmo, first, count) = range(us, mem, me, &a)?;
    mem.fam(vmo)
        .vmos
        .writeback_done(vmo, first, count)
        .map_err(map_vmo_error)
}

/// Tell the pagers whose VMOs went dirty (T317): for each VMO that owes a notice, a request of kind WRITEBACK on its pager's channel: the VMO's key,
/// the byte offset and length of its first dirty run, the kind, 0. A notice is a hint, written once and never queued: a pager that does not hear
/// (its channel is full, it is gone) finds the dirty pages by asking on its own interval, and the next page to go dirty is announced again.
pub fn pager_send_notices<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>) {
    loop {
        let n = match mem.notices() {
            Some(f) => f.vmos.take_notice(),
            None => return,
        };
        let Some(n) = n else { continue };
        mem.end(); // (the notice's section ends before its channel is taken: OBJ comes first)
        let end = pager_end(us, n.pager);
        let UserState {
            reg: objs_reg,
            sec: objs_sec,
            ktable,
            ..
        } = us;
        let mut ktable_g = ktable.lock();
        let ktable: &mut kcore::handle::HandleTable = &mut ktable_g;
        let objs = &mut kcore::ipc::Kobjs::new(objs_reg, objs_sec);
        let sent = end.is_some_and(|end| {
            if ipc::channel_peer_closed(objs, ktable, end) {
                return false;
            }
            let mut msg = Vec::new();
            if msg.try_reserve_exact(abi::pager::REQUEST_BYTES).is_err() {
                return false;
            }
            for w in [
                n.key,
                n.page.saturating_mul(4096),
                n.pages.saturating_mul(4096),
                abi::pager::WRITEBACK,
                0,
            ] {
                msg.extend_from_slice(&w.to_le_bytes());
            }
            ipc::channel_write_in(objs, ktable, end, &msg, &[], mem.ledger()).is_ok()
        });
        if !sent {
            mem.fam(n.vmo).vmos.notice_undelivered(n.vmo);
        }
    }
}

/// A range call (a decommit or a shrink) on VMO `vmo` ran to its end (T317): if it is a pager's, the threads still waiting for a page at or past its size
/// (a shrink took it: it is not there to be supplied) end with a status (they take the PAGER exception, a kernel copy returns it) and the requests for
/// those pages not written yet are dropped. A decommit has nothing to end (no wait is ever registered past the end), so this is a lookup for it. The
/// kernel wakes the threads (`wake_pager_waiters`).
pub fn pager_shrunk<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>, vmo: u64) {
    let vmos = &mem.fam(vmo).vmos;
    if let (Some((pager, _)), Some(size)) = (vmos.pager_of(vmo), vmos.pages(vmo)) {
        us.pagers
            .fail(pager, vmo, size, u64::MAX, Status::InvalidArgs);
    }
}
