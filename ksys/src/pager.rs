//! Pagers (MM9, KERNEL-V1-SPEC 4.4): `pager_create`, `pager_supply`, `pager_fail`, and the steps of a thread's wait for a page. Pure: the kernel
//! blocks and wakes the threads; this decides what is asked of the pager, moves the frames, and says who to wake.

use crate::proc::Machine;
use crate::UserState;
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use alloc::vec::Vec;
use kcore::aspace::{PagerNeed, VmoError};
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
        VmoError::Busy => Status::ShouldWait,
        _ => Status::InvalidArgs,
    }
}

/// `pager_create() -> (pager, channel)`: a pager and the user end of the channel the kernel writes its requests on (it keeps the other end).
pub fn pager_create(us: &mut UserState, jobs: &mut Jobs, me: u64) -> Result<(u64, u64), Status> {
    let job = pager_room(us, me)?;
    pager_make(us, jobs, me, job)
}

/// `pager_create`'s room, before anything changes: the caller's job, room for both handles (so that the inserts cannot fail and strand an end),
/// and room for the pager and its channel's end. A frame of its own (KT13).
#[inline(never)]
fn pager_room(us: &mut UserState, me: u64) -> Result<kcore::job::JobId, Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let job = caller.job;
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
    Ok(job)
}

/// `pager_create`'s objects: the channel (the caller gets the user end), and the pager's object and handle. A frame of its own (KT13).
#[inline(never)]
fn pager_make(
    us: &mut UserState,
    jobs: &mut Jobs,
    me: u64,
    job: kcore::job::JobId,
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
    let mut q = Quota {
        jobs,
        job: Some(job),
    };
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
    mem: &mut dyn MemAccess<M>,
    machine: &mut impl Machine,
    me: u64,
    a: [u64; 6],
) -> Result<(), Status> {
    let (pager, vmo, first, count, src, sfirst) = supply_args(us, mem, me, &a)?;
    // the source's pages leave every address space that maps them, and every hart drops its translation, before the frames change owner
    unmap_everywhere(us, mem.mm(), machine, (src, sfirst, count));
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
    us: &mut UserState,
    mm: &mut Mm<M>,
    machine: &mut impl Machine,
    (vmo, first, count): (u64, u64, u64),
) {
    let mut cleared = 0u64;
    let mut harts = 0u64;
    for p in us.procs.values_mut() {
        let here = p.aspace.held_mut().unmap_vmo_pages(mm, vmo, first, count);
        if here > 0 {
            // (the harts that ran this space, read after its entries went: OD158 (1))
            harts |= p.aspace.ran_on().targets_after_change();
        }
        cleared = cleared.saturating_add(here);
    }
    if cleared > 0 {
        machine.shootdown_harts(harts);
        machine.flush_tlb();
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
        .filter(|s| !matches!(s, Status::Ok | Status::ShouldWait | Status::Interrupted))
        .ok_or(Status::InvalidArgs)?;
    us.pagers.fail(pager, vmo, first, count, status);
    Ok(())
}

/// The last handle to a pager was closed: the waits for its pages fail, and the kernel's end of its channel goes.
pub fn pager_destroyed(us: &mut UserState, id: u64) {
    us.pagers.destroy(id);
    if let Some(h) = us.pager_ends.remove(&id) {
        let UserState { objs, ktable, .. } = us;
        let _ = ktable.close(objs, h);
    }
}

/// Write the requests of `pager` that have not been written yet (its channel was full), oldest first, until one does not fit. Returns the
/// threads to wake if the pager's channel turned out to have no reader any more (every wait for its pages fails).
pub fn pager_flush<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>, pager: u64) {
    let Some(&end) = us.pager_ends.get(&pager) else {
        return;
    };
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
            pagers.destroy(pager);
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

/// A thread is about to wait for `need`: register it and queue the request (once per page, however many wait). `Err` when the pager is gone
/// (the access fails). Returns the threads to wake (if writing the request found the pager's channel closed, that includes this one).
pub fn pager_wait_begin<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    tid: Tid,
    need: PagerNeed,
) -> Result<(), Status> {
    // (a page supplied since the call found it missing, or a VMO that is gone, is nothing to wait for)
    if !mem.fam(need.vmo).vmos.still_needed(need) {
        return Ok(());
    }
    // a pager whose channel has no reader is dead, whether or not it has anything to write
    if let Some(&end) = us.pager_ends.get(&need.pager) {
        if ipc::channel_peer_closed(&us.objs, &us.ktable, end) {
            us.pagers.destroy(need.pager);
            return Err(Status::PeerClosed);
        }
    }
    us.pagers.wait(tid, need.pager, need.vmo, need.page)?;
    pager_flush(us, mem, need.pager);
    Ok(())
}

/// The request channel of a pager lost its reader (its user end's last handle went): the pager is dead and every wait for its pages fails.
/// The kernel calls this after objects were destroyed; an empty table costs one test.
pub fn reap_closed_channels(us: &mut UserState) {
    if us.pager_ends.is_empty() {
        return;
    }
    let UserState {
        objs,
        ktable,
        pager_ends,
        pagers,
        ..
    } = us;
    while let Some(p) = pager_ends
        .iter()
        .find(|(p, h)| pagers.exists(**p) && ipc::channel_peer_closed(objs, ktable, **h))
        .map(|(p, _)| *p)
    {
        pagers.destroy(p);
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
