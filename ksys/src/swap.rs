//! Swap (T324, KERNEL-V1-SPEC 4.3 and 4.7 as amended 2026-12-01, OD254): `swap_attach` and `swap_done`, the steps of the write-out sweep, and the steps of a
//! thread's wait for a page that is out on swap or for room. The state machine is `kcore::swap`; this is the part that has the handles, the address
//! spaces and the channel of the swap pager.
//!
//! **A write-out is a step per page**, each part under the locks it needs and with nothing held between them (K5):
//!
//! 1. **pick** (`swap_pick`, the family's lock): `Vmos::swap_scan` ages the resident anonymous pages used since the sweep last passed and names a run of
//!    victims; a job that is NONPAGED, or that no live area covers, is never chosen.
//! 2. **age** (`reclaim::reclaim_age_next`, `reclaim::reclaim_age_owner`), then **settle** (`swap_settle`): as the reclaim sweep's.
//! 3. For each victim page: **begin** (`swap_out_begin`: the page is in transit and its frame is pinned), **unmap** (`swap_unmap_next`,
//!    `swap_unmap_owner`: every mapping of it goes, one address space at a time, and the harts that ran it drop their translations, TLB2) and **stage**
//!    (`swap_out_stage`: if nothing touched the page meanwhile, a slot and a window page are taken, the page is copied into the window page and the request
//!    is queued). The frame is freed only by `swap_done`, when the pager says the write is done.
//!
//! A read-back is a pager's request (PG1): the thread registers with `pager_wait_begin`, the request is flushed on the area's channel, and the pager's
//! `swap_done` brings the frame in and ends the wait (`Pagers::supply`).

use crate::pager::pager_flush;
use crate::proc::{visit_owner, Machine, PCtx, Shoot};
use crate::reclaim::{Picked, Step};
use crate::UserState;
use abi::rights::{JobRights, Rights};
use abi::status::Status;
use abi::Handle;
use alloc::vec::Vec;
use kcore::frame::Pfn;
use kcore::ipc;
use kcore::job::SwapAttach;
use kcore::mapwalk::{MapperWalk, Visit, WalkStep};
use kcore::pagetable::PhysMem;
use kcore::swap::{self as ks, Kind, Read, Stage};
use kcore::vmofam::MemAccess;

/// `swap_attach(swap, pager, window, window_pages, slots, scope)`: register `pager` as a swap area. `swap` is the swap resource (MANAGE), `pager` a pager handle
/// (MANAGE) of the caller's, `window` a VMO handle (READ, WRITE) whose first `window_pages` pages (1 to `abi::swap::WINDOW_MAX`), all committed, are the
/// area's window (the kernel pins them for as long as the area lives), `slots` the area's size in pages (1 to `abi::swap::SLOTS_MAX`; they add to the commit
/// limit), `scope` a job handle (SET_LIMITS) whose pages, and those of the jobs below it, are the only ones the area takes, or 0 for every job's. Nothing
/// changes on an error. The checks come in the order of the arguments.
pub fn swap_attach<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<(), Status> {
    let (pager, vmo, pages, slots, scope) = attach_args(us, me, &a)?;
    if !us.pagers.exists(pager) {
        return Err(Status::PeerClosed);
    }
    if us.swap.is_area(pager) {
        return Err(Status::BadState);
    }
    if us.swap.area_ids().count() >= abi::swap::AREAS_MAX as usize {
        return Err(Status::BadState);
    }
    let window = pin_window(mem, vmo, pages)?;
    attach_area(us, mem, (pager, vmo), window, (slots, scope))
}

/// `swap_attach`'s last part, with the window pinned: the VMO held, the area in the table and in the ledger; every step undone if a later one is refused. A
/// frame of its own (KT13).
#[inline(never)]
fn attach_area<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    (pager, vmo): (u64, u64),
    window: Vec<Pfn>,
    (slots, scope): (u64, Option<kcore::job::JobId>),
) -> Result<(), Status> {
    if !hold_window(mem, vmo) {
        unpin_all(mem, &window);
        return Err(Status::BadState);
    }
    if let Err(e) = us.swap.attach(pager, vmo, window.clone()) {
        unpin_all(mem, &window);
        unhold_window(mem, vmo);
        return Err(match e {
            ks::AttachError::NoMemory => Status::NoMemory,
            ks::AttachError::Exists => Status::BadState,
        });
    }
    match mem.ledger().at(|j| j.swap_attach(pager, slots, scope)) {
        SwapAttach::Ok => Ok(()),
        other => {
            let frames = us.swap.detach(pager);
            unpin_all(mem, &frames);
            unhold_window(mem, vmo);
            Err(match other {
                SwapAttach::NoMemory => Status::NoMemory,
                SwapAttach::Invalid => Status::InvalidArgs,
                _ => Status::BadState,
            })
        }
    }
}

/// `swap_attach`'s scope job (0: none), by its handle. A frame of its own (KT13).
#[inline(never)]
fn attach_scope(
    us: &UserState,
    caller: &crate::Process,
    h: u64,
) -> Result<Option<kcore::job::JobId>, Status> {
    if h == 0 {
        return Ok(None);
    }
    Ok(Some(ipc::job_of(
        &us.reg,
        &caller.handles,
        Handle(h),
        JobRights::SET_LIMITS,
    )?))
}

/// `swap_attach`'s arguments, checked: the pager, the window VMO, the counts and the scope job. A frame of its own (KT13).
#[allow(clippy::type_complexity)]
#[inline(never)]
fn attach_args(
    us: &UserState,
    me: u64,
    a: &[u64; 6],
) -> Result<(u64, u64, u64, u64, Option<kcore::job::JobId>), Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    ipc::swap_of(&us.reg, &caller.handles, Handle(a[0]))?;
    let pager = ipc::pager_of(&us.reg, &caller.handles, Handle(a[1]), Rights::MANAGE)?;
    let vmo = ipc::vmo_of(
        &us.reg,
        &caller.handles,
        Handle(a[2]),
        Rights(Rights::READ.0 | Rights::WRITE.0),
    )?;
    let scope = attach_scope(us, caller, a[5])?;
    let (pages, slots) = (a[3], a[4]);
    if pages == 0 || pages > abi::swap::WINDOW_MAX || slots == 0 || slots > abi::swap::SLOTS_MAX {
        return Err(Status::InvalidArgs);
    }
    // (a pager's id is the area's number in a slot: it must fit)
    if pager == 0 || pager >= 1 << 20 {
        return Err(Status::InvalidArgs);
    }
    Ok((pager, vmo, pages, slots, scope))
}

/// Pin the frames of pages `0 .. pages` of the window VMO, all in one section of its family (the pages cannot move between the look and the pin). The VMO
/// must be a plain anonymous VMO whose pages are all there (`BAD_STATE` for one that is not committed, `WRONG_TYPE` for a pager's). A frame of its own
/// (KT13).
#[inline(never)]
fn pin_window<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: u64,
    pages: u64,
) -> Result<Vec<Pfn>, Status> {
    let f = mem.fam(vmo);
    if f.vmos.pager_of(vmo).is_some() {
        return Err(Status::WrongType);
    }
    if f.vmos.pages(vmo).is_none_or(|n| n < pages) {
        return Err(Status::InvalidArgs);
    }
    let mut frames: Vec<Pfn> = Vec::new();
    frames
        .try_reserve_exact(pages as usize)
        .map_err(|_| Status::NoMemory)?;
    for p in 0..pages {
        match f.vmos.own_frame(vmo, p) {
            Some(pfn) => frames.push(pfn),
            None => return Err(Status::BadState),
        }
    }
    let mut pinned = 0usize;
    for pfn in &frames {
        if f.mm.db.pin(*pfn).is_err() {
            for q in frames.iter().take(pinned) {
                let _ = f.mm.db.unpin(*q);
            }
            return Err(Status::BadState);
        }
        pinned = pinned.saturating_add(1);
    }
    Ok(frames)
}

/// The area takes the window VMO (a reference, and no shrink while it is held).
#[inline(never)]
fn hold_window<M: PhysMem>(mem: &mut dyn MemAccess<M>, vmo: u64) -> bool {
    mem.fam(vmo).vmos.hold_swap_window(vmo)
}

/// The area does not have the window any more.
#[inline(never)]
fn unhold_window<M: PhysMem>(mem: &mut dyn MemAccess<M>, vmo: u64) {
    let f = mem.fam(vmo);
    f.vmos.release_swap_window(f.mm, f.jobs, vmo);
}

/// Give back the pins `pin_window` took.
#[inline(never)]
fn unpin_all<M: PhysMem>(mem: &mut dyn MemAccess<M>, frames: &[Pfn]) {
    let db = &mut mem.mm().db;
    for pfn in frames {
        let _ = db.unpin(*pfn);
    }
}

/// `swap_done(pager, index, status)`: the swap pager says the request on window page `index` is done (`status` 0: it was). A write that was acknowledged frees
/// its frame; a read brings its page back and ends the waits for it; the waits for room end with either. `BAD_STATE` for a pager that is no swap area,
/// `INVALID_ARGS` for an index with no request (or one not yet sent) or a status that is no status.
pub fn swap_done<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<(), Status> {
    let caller = us.procs.get(&me).ok_or(Status::BadState)?;
    let pager = ipc::pager_of(&us.reg, &caller.handles, Handle(a[0]), Rights::MANAGE)?;
    if !us.swap.is_area(pager) {
        return Err(Status::BadState);
    }
    let idx = usize::try_from(a[1]).map_err(|_| Status::InvalidArgs)?;
    // (a status the waiter can act on: as `pager_fail`'s, not one of the codes that mean "try again" or "stopped by the caller")
    let status = i32::try_from(a[2] as i64)
        .ok()
        .and_then(Status::from_code)
        .filter(|s| !matches!(s, Status::ShouldWait | Status::Retry | Status::Interrupted))
        .ok_or(Status::InvalidArgs)?;
    let io = us
        .swap
        .io(pager, idx)
        .filter(|io| io.sent)
        .ok_or(Status::InvalidArgs)?;
    answer(us, mem, pager, idx, io.kind, status);
    // (the answer's section ends before the flush takes the area's channel: OBJ comes first, OSP4 part 2)
    mem.end();
    // (a window page was freed: the reads that waited for one go now, and the requests that did not fit the channel are written)
    pager_flush(us, mem, pager);
    Ok(())
}

/// The answer to the request on window page `idx`: a write that was acknowledged frees its frame (acknowledged or not, the window page is free and a waiter for room
/// looks again), a read brings its page back and ends the waits for it, or fails them. A frame of its own (KT13).
#[inline(never)]
fn answer<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    pager: u64,
    idx: usize,
    kind: Kind,
    status: Status,
) {
    let ok = status == Status::Ok;
    match kind {
        Kind::Write => {
            let _ = ks::out_done(mem, &mut us.swap, pager, idx, ok);
            wake_room(us);
        }
        Kind::Read => match ks::in_done(mem, &mut us.swap, pager, idx, ok) {
            Read::Brought { vmo, page } | Read::Gone { vmo, page } => {
                us.pagers.supply(pager, vmo, page, 1)
            }
            Read::Failed { vmo, page } => {
                let why = if ok { Status::BadState } else { status };
                us.pagers.fail(pager, vmo, page, 1, why);
            }
            Read::Stray => {}
        },
    }
}

/// A write ended: the threads that wait for room (for a frame to come free) look again.
fn wake_room(us: &mut UserState) {
    let UserState { swap, pagers, .. } = us;
    for area in swap.area_ids() {
        pagers.supply(area, ks::ROOM_VMO, 0, 1);
    }
}

/// The swap pager died (or its channel did): its I/O is undone, its window is unpinned, and the commit limit falls by its slots (`kcore::swap::die`). A
/// page that is out on swap at it fails to fault in from now on.
pub fn swap_died<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>, pager: u64) {
    if us.swap.is_area(pager) {
        let _ = ks::die(mem, &mut us.swap, pager);
        // (the section `die` opened ends here: every caller goes on to take objects (the pager's channel, the next pager's), and OBJ comes before
        // the family, the ledger's gate and `FRAME`, OSP4 part 2)
        mem.end();
        // (the writes it had in flight will never be answered: the threads that waited for one look again, and fail if there is none left)
        wake_room(us);
    }
}

/// Is a swap-out sweep worth running (an area is alive)?
pub fn swap_alive(us: &UserState) -> bool {
    us.swap.any_alive()
}

/// Pick: the next step of the swap-out sweep (under the family's lock).
pub fn swap_pick<M: PhysMem, X: Machine>(c: &mut PCtx<'_, M, X>) -> Picked {
    let Some(f) = c.mem.swappable() else {
        return Picked::Nothing;
    };
    let jobs = f.jobs;
    let Some(pick) = f.vmos.swap_scan(&mut |j| {
        let l = jobs.ledger();
        l.is_nonpaged(j) || !l.swap_any_covers(j)
    }) else {
        return Picked::Drained;
    };
    Picked::Step(Step::new(f.vmos, pick))
}

/// Decide, after the aging: the pages whose mappings showed a use keep their frames (their `recent` bit is set again). The run to write out, or `None` when a
/// victim was used (the run is kept whole for a later round, as the reclaim sweep's is) or the pick had no run.
pub fn swap_settle<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
    step: &Step,
) -> Option<(u64, u64)> {
    let victims = step.pick.victims();
    if step.used() != 0 {
        c.mem
            .fam(step.pick.vmo)
            .vmos
            .reclaim_keep(step.pick.vmo, step.pick.base, step.used());
    }
    if step.used() & victims == 0 {
        step.pick.run
    } else {
        None
    }
}

/// Begin the write-out of page `page` of VMO `vmo`: the page is in transit and its frame pinned (`kcore::swap::out_begin`), and the walk over the spaces
/// that map it begins in the same hold of the family's lock (T335 A). `None`: it is not one to take.
pub fn swap_out_begin<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
    vmo: u64,
    page: u64,
) -> Option<(Pfn, MapperWalk)> {
    let pfn = ks::out_begin(&mut *c.mem, vmo, page)?;
    Some((pfn, MapperWalk::new(c.mem.fam(vmo).vmos, vmo, page, 1)))
}

/// The next step of the walk over the spaces that map the page, in the VMO or a node below it: a space (and node), `NotYet` (the step's budget is
/// spent: the caller lets go, passes a switch point and asks again, KW1) or `Done`.
pub fn swap_unmap_next<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
    vmo: u64,
    walk: &mut MapperWalk,
) -> WalkStep {
    walk.next(c.mem.fam(vmo).vmos)
}

/// Take the page out of process `visit.owner`'s address space (the caller holds it, and no other), in the node the visit names, and have every hart that
/// ran the space drop what it cached if anything was there (TLB2).
pub fn swap_unmap_owner<M: PhysMem, X: Machine>(c: &mut PCtx<'_, M, X>, visit: Visit) {
    let (first, count) = visit.span();
    visit_owner(c, &visit, Shoot::Sweep, |a, mm| {
        a.unmap_vmo_pages(mm, visit.node, first, count)
    });
}

/// `swap_unmap_owner` over the parts of a visit with no `PCtx` (the kernel's, which takes no object lock: OSP5 item 3).
pub fn swap_unmap_in<O: crate::Owners + ?Sized, M: PhysMem, X: Machine>(
    (owners, spaces): (&O, &mut crate::Spaces),
    mem: &mut dyn kcore::vmofam::MemAccess<M>,
    machine: &mut X,
    visit: Visit,
) {
    let (first, count) = visit.span();
    crate::proc::visit_in(
        (owners, spaces),
        mem,
        machine,
        (&visit, Shoot::Sweep),
        |a, mm| a.unmap_vmo_pages(mm, visit.node, first, count),
    );
}

/// Stage the write of page `page` of VMO `vmo` (frame `pfn`, begun, its mappings gone) on an area that takes the VMO's job and has a window page free
/// (`kcore::swap::out_stage`). `Full` when there is none (the page is as it was).
pub fn swap_out_stage<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    vmo: u64,
    page: u64,
    pfn: Pfn,
) -> Stage {
    let job = mem.fam(vmo).vmos.job_of(vmo);
    let area = {
        mem.ledger().at(|jobs| {
            job.and_then(|j| {
                us.swap.area_ids().find(|a| {
                    jobs.swap_covers(*a, j)
                        && us.swap.free_index(*a).is_some()
                        && jobs.swap_has_room(*a)
                })
            })
        })
    };
    match area {
        Some(area) => ks::out_stage(mem, &mut us.swap, area, vmo, page, pfn),
        None => {
            ks::out_abandon(mem, vmo, page, pfn);
            Stage::Full
        }
    }
}

/// Write the requests that are queued on every area's channel (`pager_flush`).
pub fn swap_flush_all<M: PhysMem>(us: &mut UserState, mem: &mut dyn MemAccess<M>) {
    let mut ids: [u64; abi::swap::AREAS_MAX as usize] = [0; abi::swap::AREAS_MAX as usize];
    let mut n = 0usize;
    for a in us.swap.area_ids() {
        if let Some(slot) = ids.get_mut(n) {
            *slot = a;
            n = n.saturating_add(1);
        }
    }
    for a in ids.iter().take(n) {
        pager_flush(us, mem, *a);
    }
}

/// The room wait of a thread that found the machine out of frames: it can only be ended by a write that completes, so there must be one in flight (or
/// queued). `Err(NO_MEMORY)` when there is not (nothing to wait for: the caller's access fails), `Err(PEER_CLOSED)` for a dead area.
pub fn room_check(us: &UserState, area: u64) -> Result<(), Status> {
    if !us.swap.alive(area) {
        return Err(Status::PeerClosed);
    }
    if us.swap.writes_all() == 0 {
        return Err(Status::NoMemory);
    }
    Ok(())
}

/// An area that is alive (the pager a room wait is registered with), if there is one.
pub fn room_area(us: &UserState) -> Option<u64> {
    us.swap.area_ids().find(|a| us.swap.alive(*a))
}
