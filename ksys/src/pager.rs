//! Pagers (MM9, KERNEL-V1-SPEC 4.4): `pager_create`, `pager_supply`, `pager_fail`, and the steps of a thread's wait for a page. Pure: the kernel
//! blocks and wakes the threads; this decides what is asked of the pager, moves the frames, and says who to wake.

use crate::proc::Machine;
use crate::UserState;
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use alloc::vec::Vec;
use kcore::aspace::{AddressSpace, PagerNeed, VmoError};
use kcore::ipc::{self, Quota};
use kcore::job::Jobs;
use kcore::pager::Outcome;
use kcore::pagetable::PhysMem;
use kcore::sched::Tid;
use kcore::vmofam::MemAccess;
use kcore::Mm;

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
    jobs: &mut Jobs,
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
    jobs: &Jobs,
    me: u64,
    value: u64,
) -> Result<kcore::job::Payer, Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    // (both kinds in one payer: the pager and its channel are charged to it, T329)
    let payer = crate::payer_admit(
        &us.objs,
        &caller.handles,
        caller.job,
        jobs,
        (value, abi::deny::PAGER | abi::deny::CHANNEL),
    )?;
    if caller.handles.room() < 2 {
        return Err(Status::Quota);
    }
    us.procs
        .get_mut(&me)
        .ok_or(Status::BadState)?
        .handles
        .reserve(2)
        .map_err(|_| Status::NoMemory)?;
    us.pager_ends.reserve(1).map_err(|_| Status::NoMemory)?;
    us.pagers.reserve_pager().map_err(|_| Status::NoMemory)?;
    Ok(payer)
}

/// `pager_create`'s objects: the channel (the caller gets the user end), and the pager's object and handle. A frame of its own (KT13).
#[inline(never)]
fn pager_make(
    us: &mut UserState,
    jobs: &mut Jobs,
    me: u64,
    payer: kcore::job::Payer,
) -> Result<(u64, u64), Status> {
    let id = us.next_pager;
    let UserState {
        objs,
        ktable,
        procs,
        pager_ends,
        pagers,
        ..
    } = us;
    let mut q = Quota::new(jobs, payer);
    let (kernel_end, user_end) = ipc::channel_create_in(objs, ktable, &mut q)?;
    let entry = ktable
        .remove_for_transfer(objs, user_end)
        .map_err(|_| Status::BadState)?;
    let handles = &mut procs.get_mut(&me).ok_or(Status::BadState)?.handles;
    let ch = match handles.insert(objs, entry.obj, entry.rights) {
        Ok(h) => h,
        Err(e) => {
            let _ = ktable.close(objs, kernel_end);
            return Err(e);
        }
    };
    match ipc::pager_object_create_in(objs, handles, id, Rights::PAGER, &mut q) {
        Ok((ph, _)) => {
            us.next_pager = id.saturating_add(1);
            pagers.create(id);
            pager_ends.insert_reserved(id, kernel_end);
            Ok((ph.0, ch.0))
        }
        Err(e) => {
            let _ = handles.close(objs, ch);
            let _ = ktable.close(objs, kernel_end);
            Err(e)
        }
    }
}

/// What a supply or a failure needs of its arguments: the pager, the VMO (one of that pager's), and the page range.
fn range<M: PhysMem>(
    us: &UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: &[u64; 6],
) -> Result<(u64, u64, u64, u64), Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let pager = ipc::pager_of(&us.objs, &caller.handles, Handle(a[0]), Rights::MANAGE)?;
    let vmo = ipc::vmo_of(&us.objs, &caller.handles, Handle(a[1]), Rights::NONE)?;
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
/// the pager's VMO and wake the threads waiting for them. The frames are not copied; the charge follows them. Returns the threads to wake.
pub fn pager_supply<M: PhysMem>(
    us: &mut UserState,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    machine: &mut impl Machine,
    me: u64,
    a: [u64; 6],
) -> Result<(), Status> {
    let (pager, vmo, first, count, src, sfirst) = supply_args(us, mem, me, &a)?;
    // the source's pages leave every address space that maps them, and every hart drops its translation, before the frames change owner
    unmap_everywhere(spaces, mem.mm(), machine, (src, sfirst, count));
    // (two phases, T305 B: the frames leave the source under its family and enter the pager's VMO under the other)
    let (moved, err) = match kcore::vmofam::supply(mem, (vmo, first), count, (src, sfirst)) {
        Ok(n) => (n, None),
        Err((n, e)) => (n, Some(e)),
    };
    // (the pages that did move are supplied, and their waiters end, whatever the call answers; the kernel wakes them with `drain_woken`)
    us.pagers.supply(pager, vmo, first, moved);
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
    let (pager, vmo, first, count) = range(us, mem, me, a)?;
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let src = ipc::vmo_of(&us.objs, &caller.handles, Handle(a[4]), Rights::WRITE)?;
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
    let others = f.vmos.job_of(src).map(|src_job| {
        f.vmos.maps_other_job(src, sfirst, count, src_job, &|o| {
            us.procs.get(&o).map(|p| p.job)
        })
    });
    match others {
        None => return Err(Status::BadHandle),
        Some(true) => return Err(Status::BadState),
        Some(false) => {}
    }
    kcore::aspace::supply_judge(d, first, s, sfirst, count).map_err(map_vmo_error)
}

/// Pages `first .. first + count` of VMO `vmo` leave every address space that maps them, and every hart drops its translations.
#[inline(never)]
fn unmap_everywhere<M: PhysMem>(
    spaces: &mut crate::Spaces,
    mm: &mut Mm<M>,
    machine: &mut impl Machine,
    (vmo, first, count): (u64, u64, u64),
) {
    // (every space is held: `SpaceNeed::Every`, until T335 slice C walks the VMO's mappings)
    for (cell, space) in spaces.each_mut() {
        let here = space.unmap_vmo_pages(mm, vmo, first, count);
        if here > 0 {
            // (this space's harts and ASIDs, read after its entries went, and the pages that went: OD158 (1), T312)
            machine.shootdown_of((cell, space));
        }
    }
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

/// The last handle to a pager was closed: the waits for its pages fail, and the kernel's end of its channel goes.
pub fn pager_destroyed<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>, id: u64) {
    pager_gone(us, mem, id);
    if let Some(h) = us.pager_ends.remove(&id) {
        let UserState { objs, ktable, .. } = us;
        let _ = ktable.close(objs, h);
    }
}

/// A pager is dead: the waits for its pages fail, and if it was a swap area (T324) its I/O is undone and its window unpinned (`swap::swap_died`).
fn pager_gone<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>, pager: u64) {
    us.pagers.destroy(pager);
    crate::swap::swap_died(us, mem, pager);
}

/// Write the requests of `pager` that have not been written yet (its channel was full), oldest first, until one does not fit. Returns the
/// threads to wake if the pager's channel turned out to have no reader any more (every wait for its pages fails).
pub fn pager_flush<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>, pager: u64) {
    let Some(&end) = us.pager_ends.get(&pager) else {
        return;
    };
    if us.swap.is_area(pager) {
        swap_flush(us, mem, pager, end);
        return;
    }
    loop {
        let Some(r) = us.pagers.unsent(pager) else {
            return;
        };
        let UserState {
            objs,
            ktable,
            pagers,
            ..
        } = us;
        let Some((_, key)) = mem.fam(r.vmo).vmos.pager_of(r.vmo) else {
            pagers.sent(pager); // (its VMO is gone: nobody can need the page)
            continue;
        };
        if ipc::channel_peer_closed(objs, ktable, end) {
            pager_gone(us, mem, pager);
            return;
        }
        let mut msg = Vec::new();
        for w in [key, r.page.saturating_mul(4096), 4096, abi::pager::READ, 0] {
            msg.extend_from_slice(&w.to_le_bytes());
        }
        match ipc::channel_write_in(objs, ktable, end, &msg, &[], mem.jobs()) {
            Ok(()) => pagers.sent(pager),
            // (full, or the pager's job has no room for the message: the request stays pending and the waiter's wait goes on)
            Err(_) => return,
        }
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
        if ipc::channel_peer_closed(&us.objs, &us.ktable, end) {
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
    let UserState { objs, ktable, .. } = us;
    ipc::channel_write_in(objs, ktable, end, msg, &[], mem.jobs()).is_ok()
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
    // a pager whose channel has no reader is dead, whether or not it has anything to write
    if let Some(&end) = us.pager_ends.get(&need.pager) {
        if ipc::channel_peer_closed(&us.objs, &us.ktable, end) {
            pager_gone(us, mem, need.pager);
            return Err(Status::PeerClosed);
        }
    }
    us.pagers.wait(tid, need.pager, need.vmo, need.page)?;
    pager_flush(us, mem, need.pager);
    Ok(())
}

/// The request channel of a pager lost its reader (its user end's last handle went): the pager is dead and every wait for its pages fails.
/// The kernel calls this after objects were destroyed; an empty table costs one test.
pub fn reap_closed_channels<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>) {
    if us.pager_ends.is_empty() {
        return;
    }
    loop {
        let UserState {
            objs,
            ktable,
            pager_ends,
            pagers,
            ..
        } = &*us;
        let Some(p) = pager_ends
            .iter()
            .find(|(p, h)| pagers.exists(**p) && ipc::channel_peer_closed(objs, ktable, **h))
            .map(|(p, _)| *p)
        else {
            return;
        };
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
    space: &mut AddressSpace,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<(u64, u64), Status> {
    let (vmo, first, count, entries) = query_args(us, space, mem, me, &a)?;
    let (bytes, actual, avail) = dirty_runs_bytes(mem, (vmo, first, count), entries)?;
    if actual > 0 {
        kcore::usercopy::copy_to_user_verified(space, mem.mm(), a[4], &bytes)?;
    }
    Ok((actual as u64, avail as u64))
}

/// `pager_query_dirty`'s arguments, checked: the VMO and the window, and how many entries (at most `MAX_DIRTY_RANGES`) the buffer is verified writable
/// for (first: a refusal changes nothing, and the copy after the query cannot fault). A frame of its own (KT13).
#[inline(never)]
fn query_args<M: PhysMem>(
    us: &UserState,
    space: &mut AddressSpace,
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
/// transit.
pub fn pager_writeback_begin<M: PhysMem>(
    us: &mut UserState,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    machine: &mut impl Machine,
    me: u64,
    a: [u64; 6],
) -> Result<u64, Status> {
    let (_, vmo, first, count) = range(us, mem, me, &a)?;
    let moved = mem
        .fam(vmo)
        .vmos
        .writeback_begin(vmo, first, count)
        .map_err(map_vmo_error)?;
    if moved > 0 {
        protect_everywhere(spaces, mem.mm(), machine, (vmo, first, count));
    }
    Ok(moved)
}

/// The write permission of pages `first .. first + count` of VMO `vmo` is taken away in every address space that maps them, and the harts that ran
/// them drop their translations.
#[inline(never)]
fn protect_everywhere<M: PhysMem>(
    spaces: &mut crate::Spaces,
    mm: &mut Mm<M>,
    machine: &mut impl Machine,
    (vmo, first, count): (u64, u64, u64),
) {
    // (every space is held: `SpaceNeed::Every`, until T335 slice C walks the VMO's mappings)
    for (cell, space) in spaces.each_mut() {
        let here = space.write_protect_vmo_range(mm, vmo, first, count);
        if here > 0 {
            // (this space's harts and ASIDs, read after its entries were changed, and the pages that lost write: OD158 (1), T312)
            machine.shootdown_of((cell, space));
        }
    }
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
        let UserState {
            objs,
            ktable,
            pager_ends,
            ..
        } = us;
        let sent = pager_ends.get(&n.pager).is_some_and(|&end| {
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
            ipc::channel_write_in(objs, ktable, end, &msg, &[], mem.jobs()).is_ok()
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
