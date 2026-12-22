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
//! A read-back is a pager's request (PG1): the thread links with `pager_wait_begin`, the read is begun and its request flushed on the area's channel,
//! and the pager's `swap_done` brings the frame in and ends the wait.
//!
//! **Locks** (OMM1, F5): an area is in its pager object's body (`ipc::PagerObj::area`), under that object's `OBJ`, and the areas' table is
//! `kcore::swap`'s, read with no lock. A family's `VMO` is taken under an area's `OBJ` (the stage, a read's begin and answer: SCHED-SMP-SPEC amendment
//! 2026-12-08 (l)); nothing here is under a global lock.

use crate::pager::{pager_flush, pager_flush_as, Caller, Env, Finder, PagerRef};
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
use kcore::object::ObjId;
use kcore::pagetable::PhysMem;
use kcore::swap::{self as ks, Kind, Read, Stage};
use kcore::vmofam::MemAccess;

/// `swap_attach`'s checked arguments, with the window pinned (`swap_attach_check`, in the call's section of handles): what `swap_attach_finish` makes an area of.
pub struct Attach {
    pager: PagerRef,
    vmo: kcore::aspace::VmoRef,
    pages: u64,
    slots: u64,
    scope: Option<kcore::job::JobId>,
}

impl Attach {
    /// The area's size in slots, checked (1 to `abi::swap::SLOTS_MAX`): what the map is made for.
    pub fn slots(&self) -> u64 {
        self.slots
    }
}

/// `swap_attach(swap, pager, window, window_pages, slots, scope)`: register `pager` as a swap area. `swap` is the swap resource (MANAGE), `pager` a pager handle
/// (MANAGE) of the caller's, `window` a VMO handle (READ, WRITE) whose first `window_pages` pages (1 to `abi::swap::WINDOW_MAX`), all committed, are the
/// area's window (the kernel pins them for as long as the area lives), `slots` the area's size in pages (1 to `abi::swap::SLOTS_MAX`; they add to the commit
/// limit), `scope` a job handle (SET_LIMITS) whose pages, and those of the jobs below it, are the only ones the area takes, or 0 for every job's. Nothing
/// changes on an error. The checks come in the order of the arguments; then the area's map is made and charged to the caller's job (KLIM7: QUOTA or NO_MEMORY,
/// outside any section, with a preemption point between blocks), then the pager's state and the window are looked at. The one-go form (the host tests): the
/// check, the map, the area made.
pub fn swap_attach<M: PhysMem, E: Env + ?Sized>(
    us: &mut UserState,
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<(), Status> {
    let at = swap_attach_check(Caller::of(us, me)?, mem, a)?;
    mem.end();
    let payer = us.procs.get(&me).ok_or(Status::BadState)?.job;
    swap_attach_made(env, mem, payer, at)
}

/// The rest of the one-go form: the map, the area, a map left over dropped.
#[inline(never)]
fn swap_attach_made<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    payer: kcore::job::JobId,
    at: Attach,
) -> Result<(), Status> {
    let mut held = Some(swap_attach_map(env, payer, at.slots())?);
    let r = swap_attach_finish(env, mem, at, &mut held);
    swap_attach_unmade(env, held);
    r
}

/// The area's map made and charged to `payer` (the job of the caller): outside any section, the ledger's gate held for the charge alone. QUOTA when the job's
/// kernel bytes would pass a limit, NO_MEMORY for a refusal of the machine's memory; nothing changes then.
pub fn swap_attach_map<E: Env + ?Sized>(
    env: &mut E,
    payer: kcore::job::JobId,
    slots: u64,
) -> Result<kcore::swapmap::Held, Status> {
    env.jobs().swap_prepare(payer, slots).map_err(|e| match e {
        SwapAttach::Quota => Status::Quota,
        SwapAttach::Invalid => Status::InvalidArgs,
        _ => Status::NoMemory,
    })
}

/// A map the attach did not take (a refusal after it was made): dropped a few blocks at a time and its bytes given back.
pub fn swap_attach_unmade<E: Env + ?Sized>(env: &mut E, held: Option<kcore::swapmap::Held>) {
    if let Some(h) = held {
        env.jobs().swap_discard(h);
    }
}

/// `swap_attach`'s handles and arguments (the call's section of handles; the pager's state, the areas' table and the window are looked at with no section
/// open, `swap_attach_finish`, in that order: SYSCALLS.md's).
pub fn swap_attach_check<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
) -> Result<Attach, Status> {
    let _ = mem; // (the call's memory section: unused since the window is pinned with none open, after the pager's checks)
    let (pager, vmo, pages, slots, scope) = attach_args(caller, &a)?;
    Ok(Attach {
        pager,
        vmo,
        pages,
        slots,
        scope,
    })
}

/// `swap_attach`'s last part, with no section open: the pager alive and no area yet (under its `OBJ`), a slot of the areas' table claimed, the window
/// pinned and its VMO held, the area in the ledger and in the pager's body, and the slot published; every step undone if a later one is refused. A
/// frame of its own (KT13).
#[inline(never)]
pub fn swap_attach_finish<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    at: Attach,
    held: &mut Option<kcore::swapmap::Held>,
) -> Result<(), Status> {
    let Attach {
        pager,
        vmo,
        pages,
        slots,
        scope,
    } = at;
    let r = attach_area(env, mem, (pager, vmo), pages, (slots, scope), held);
    mem.end();
    r
}

/// `swap_attach_finish`'s steps (see there).
#[inline(never)]
fn attach_area<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    (pager, vmo): (PagerRef, kcore::aspace::VmoRef),
    pages: u64,
    (slots, scope): (u64, Option<kcore::job::JobId>),
    held: &mut Option<kcore::swapmap::Held>,
) -> Result<(), Status> {
    attach_state(env, pager.obj)?;
    let Some(slot) = ks::area_claim(pager.obj) else {
        return Err(Status::BadState);
    };
    let window = match pin_window(mem, vmo, pages) {
        Ok(w) => w,
        Err(e) => {
            mem.end();
            ks::area_clear(slot);
            return Err(e);
        }
    };
    let area = match attach_make(mem, (pager.id, vmo), window, slot) {
        Ok(a) => a,
        Err(e) => {
            ks::area_clear(slot);
            return Err(e);
        }
    };
    if let Err(e) = attach_ledger(mem, pager.id, (slots, scope), held) {
        ks::area_clear(slot);
        attach_undo(mem, *area);
        return Err(e);
    }
    mem.end();
    attach_put(env, mem, pager, area)
}

/// The pager alive and not an area yet, under its `OBJ`. A frame of its own (KT13).
#[inline(never)]
fn attach_state<E: Env + ?Sized>(env: &E, obj: ObjId) -> Result<(), Status> {
    ipc::with_pager(env.reg(), obj, |p| {
        if !p.alive {
            Err(Status::PeerClosed)
        } else if p.area.is_some() || p.grants != 0 {
            // (a pager that allows a file's growth is not a swap area: STR2)
            Err(Status::BadState)
        } else {
            Ok(())
        }
    })
    .unwrap_or(Err(Status::PeerClosed))
}

/// The area made: the window VMO held, the table made (its room), its slot of the areas' table set. On a refusal the window is unpinned and the VMO let
/// go. A frame of its own (KT13).
#[inline(never)]
fn attach_make<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (no, vmo): (u64, kcore::aspace::VmoRef),
    window: Vec<Pfn>,
    slot: usize,
) -> Result<alloc::boxed::Box<ks::Area>, Status> {
    if !hold_window(mem, vmo) {
        unpin_all(mem, &window);
        return Err(Status::BadState);
    }
    let mut area = match ks::Area::new(no, vmo, window) {
        Ok(a) => alloc::boxed::Box::new(a),
        Err((_, frames)) => {
            unpin_all(mem, &frames);
            unhold_window(mem, vmo);
            return Err(Status::NoMemory);
        }
    };
    area.slot = slot;
    Ok(area)
}

/// The area in the ledger (its slots, its scope). A frame of its own (KT13).
#[inline(never)]
fn attach_ledger<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    no: u64,
    (slots, scope): (u64, Option<kcore::job::JobId>),
    held: &mut Option<kcore::swapmap::Held>,
) -> Result<(), Status> {
    match mem
        .ledger()
        .at(|j| j.swap_attach_with(no, slots, scope, held))
    {
        SwapAttach::Ok => Ok(()),
        SwapAttach::NoMemory => Err(Status::NoMemory),
        SwapAttach::Quota => Err(Status::Quota),
        SwapAttach::Invalid => Err(Status::InvalidArgs),
        _ => Err(Status::BadState),
    }
}

/// An area that never had I/O, given up: its window unpinned and its VMO let go. A frame of its own (KT13).
#[inline(never)]
fn attach_undo<M: PhysMem>(mem: &mut dyn MemAccess<M>, area: ks::Area) {
    let vmo = area.window_vmo();
    let frames = area.into_window();
    unpin_all(mem, &frames);
    unhold_window(mem, vmo);
}

/// The area into the pager's body, under its `OBJ`, its life looked at again (a death since the first look finds no area to undo, so this one is undone
/// here); then its slot published. A frame of its own (KT13).
#[inline(never)]
fn attach_put<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    pager: PagerRef,
    area: alloc::boxed::Box<ks::Area>,
) -> Result<(), Status> {
    let slot = area.slot;
    let mut area = Some(area);
    // (the number published in the same hold that puts the area: a death, which takes the area under this lock before it clears the slot, comes after)
    let put = ipc::with_pager(env.reg(), pager.obj, |p| {
        if !p.alive {
            Err(Status::PeerClosed)
        } else if p.area.is_some() || p.grants != 0 {
            // (a grantor made itself one while the map was being made: STR2; and otherwise not reached: this attach's ledger entry would have been refused while another area of the number lives, `SwapMap::attach`)
            Err(Status::BadState)
        } else {
            p.area = area.take();
            ks::area_publish(slot, pager.id);
            Ok(())
        }
    })
    .unwrap_or(Err(Status::PeerClosed));
    if let Some(a) = area.take() {
        ks::area_clear(slot);
        let _ = ks::die(mem, *a);
        mem.end();
    }
    put
}

/// `swap_attach`'s scope job (0: none), by its handle. A frame of its own (KT13).
#[inline(never)]
fn attach_scope(caller: Caller<'_>, h: u64) -> Result<Option<kcore::job::JobId>, Status> {
    if h == 0 {
        return Ok(None);
    }
    Ok(Some(ipc::job_of(
        caller.reg,
        caller.handles,
        Handle(h),
        JobRights::SET_LIMITS,
    )?))
}

/// `swap_attach`'s swap resource and pager. A frame of its own (KT13).
#[inline(never)]
fn attach_pager(caller: Caller<'_>, a: &[u64; 6]) -> Result<PagerRef, Status> {
    ipc::swap_of(caller.reg, caller.handles, Handle(a[0]))?;
    let (id, obj) = ipc::pager_ref_of(caller.reg, caller.handles, Handle(a[1]), Rights::MANAGE)?;
    Ok(PagerRef { id, obj })
}

/// `swap_attach`'s arguments, checked: the pager, the window VMO, the counts and the scope job. A frame of its own (KT13).
#[allow(clippy::type_complexity)]
#[inline(never)]
fn attach_args(
    caller: Caller<'_>,
    a: &[u64; 6],
) -> Result<
    (
        PagerRef,
        kcore::aspace::VmoRef,
        u64,
        u64,
        Option<kcore::job::JobId>,
    ),
    Status,
> {
    let pager = attach_pager(caller, a)?;
    let vmo = ipc::vmo_of(
        caller.reg,
        caller.handles,
        Handle(a[2]),
        Rights(Rights::READ.0 | Rights::WRITE.0),
    )?;
    let scope = attach_scope(caller, a[5])?;
    let (pages, slots) = (a[3], a[4]);
    if pages == 0 || pages > abi::swap::WINDOW_MAX || slots == 0 || slots > abi::swap::SLOTS_MAX {
        return Err(Status::InvalidArgs);
    }
    // (a pager's id is the area's number in a slot: it must fit)
    if pager.id == 0 || pager.id >= 1 << 20 {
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
    vmo: kcore::aspace::VmoRef,
    pages: u64,
) -> Result<Vec<Pfn>, Status> {
    let f = mem.fam(vmo);
    if f.vmos.pager_of(vmo.id).is_some() {
        return Err(Status::WrongType);
    }
    if f.vmos.pages(vmo.id).is_none_or(|n| n < pages) {
        return Err(Status::InvalidArgs);
    }
    let mut frames: Vec<Pfn> = Vec::new();
    frames
        .try_reserve_exact(pages as usize)
        .map_err(|_| Status::NoMemory)?;
    for p in 0..pages {
        match f.vmos.own_frame(vmo.id, p) {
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
fn hold_window<M: PhysMem>(mem: &mut dyn MemAccess<M>, vmo: kcore::aspace::VmoRef) -> bool {
    mem.fam(vmo).vmos.hold_swap_window(vmo.id)
}

/// The area does not have the window any more.
#[inline(never)]
fn unhold_window<M: PhysMem>(mem: &mut dyn MemAccess<M>, vmo: kcore::aspace::VmoRef) {
    let f = mem.fam(vmo);
    f.vmos.release_swap_window(f.mm, f.jobs, vmo.id);
}

/// Give back the pins `pin_window` took.
#[inline(never)]
fn unpin_all<M: PhysMem>(mem: &mut dyn MemAccess<M>, frames: &[Pfn]) {
    let db = &mut mem.mm().db;
    for pfn in frames {
        let _ = db.unpin(*pfn);
    }
}

/// `swap_done(pager, index, status)`'s handle and status, in the call's section of handles: the pager, the window page and the status.
#[allow(clippy::type_complexity)]
pub fn swap_done_check(
    caller: Caller<'_>,
    a: [u64; 6],
) -> Result<(PagerRef, usize, Result<Status, Status>), Status> {
    let (id, obj) = ipc::pager_ref_of(caller.reg, caller.handles, Handle(a[0]), Rights::MANAGE)?;
    let idx = usize::try_from(a[1]).map_err(|_| Status::InvalidArgs);
    // (a status the waiter can act on: as `pager_fail`'s, not one of the codes that mean "try again" or "stopped by the caller")
    let status = i32::try_from(a[2] as i64)
        .ok()
        .and_then(Status::from_code)
        .filter(|s| !matches!(s, Status::ShouldWait | Status::Interrupted))
        .ok_or(Status::InvalidArgs);
    // (the status's refusal comes after the area's, which `swap_answer` looks at under the area's lock: the order of SYSCALLS.md)
    Ok((PagerRef { id, obj }, idx.unwrap_or(usize::MAX), status))
}

/// `swap_done(pager, index, status)`: the swap pager says the request on window page `index` is done (`status` 0: it was). A write that was acknowledged frees
/// its frame; a read brings its page back and ends the waits for it; the waits for room end with either. `BAD_STATE` for a pager that is no swap area,
/// `INVALID_ARGS` for an index with no request (or one not yet sent) or a status that is no status. The one-go form (the host tests).
pub fn swap_done<M: PhysMem, E: Env + ?Sized>(
    us: &mut UserState,
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<(), Status> {
    let (pager, idx, status) = swap_done_check(Caller::of(us, me)?, a)?;
    mem.end();
    swap_answer(env, mem, pager, idx, status)
}

/// `swap_done`'s answer, with no section open: under the area's `OBJ` the I/O on window page `idx` is taken and answered (its page's family `VMO` under it,
/// amendment (l)); the waits it ends are ended after the hold; a window page came free, so the area is flushed.
pub fn swap_answer<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    pager: PagerRef,
    idx: usize,
    status: Result<Status, Status>,
) -> Result<(), Status> {
    let r = ipc::with_pager(env.reg(), pager.obj, |p| {
        let Some(area) = p.area.as_deref_mut().filter(|_| p.alive) else {
            return Err(Status::BadState);
        };
        let status = status?;
        // (a request being written counts as sent: the flusher's write may have reached the pager, which may answer, before the flusher gives its claim
        // back; `Area::claim_done` then finds the I/O gone and leaves it)
        let io = area
            .io(idx)
            .filter(|io| io.sent != ks::IO_UNSENT)
            .ok_or(Status::InvalidArgs)?;
        let r = answer(mem, area, idx, io.kind, status);
        mem.end();
        Ok(r)
    })
    .unwrap_or(Err(Status::BadState))?;
    match r {
        Answered::Write => wake_room(env),
        Answered::Page { vmo, page, result } => crate::pager::end_waits(
            env,
            &crate::pager::Ending {
                obj: pager.obj,
                vmo,
                first: page,
                end: page.saturating_add(1),
                result,
                calls_only: false,
            },
        ),
        Answered::Nothing => {}
    }
    // (a window page was freed: the reads that waited for one go now, and the requests that did not fit the channel are written)
    pager_flush(env, mem, pager.obj);
    // (AVR6, S4: a write's answer freed a frame, or a read's failure did, **in any area**: the count of writes in flight went down inside the hold above, and the
    // areas marked starved are flushed now, the answering one's own was just)
    starved_flush(env, mem, Some(pager.obj));
    Ok(())
}

/// Flush every area marked starved (AVR6), but `skip` (flushed already), as a finder that is no waiter: after the count of writes in flight went down (an answer,
/// an area's death), **then** the marks are loaded (`kcore::starved::marked`), so a read that found no frame before the answer is begun by it, or its entry saw
/// the count without the write. A flush that begins the last starved read of an area clears its mark; one that finds no frame again is a new entry. The areas
/// are a fixed handful: `capped(AREAS)`. No lock held. (Negative control `fault-swap-flush-own-only`, in `kcore::starved::answer_set`.)
pub fn starved_flush<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    skip: Option<ObjId>,
) {
    starved_flush_set(env, mem, ks::starved_set(), skip, Finder::Flush);
}

/// The memory worker's unit (AVR6, `SWAP_STARVED`): its swap-out pass has run; every area marked starved is flushed, a read that finds no frame with nothing in flight
/// ends its page's waiters NO_MEMORY (the pass wrote nothing out). No lock held.
pub fn starved_unit_flush<M: PhysMem, E: Env + ?Sized>(env: &mut E, mem: &mut dyn MemAccess<M>) {
    let mut set = 0u32;
    ks::starved_each(&mut |i| set |= 1u32.checked_shl(i as u32).unwrap_or(0));
    starved_flush_set(env, mem, set, None, Finder::Worker);
}

/// `starved_flush`'s walk over the areas of `set` (bits of the areas' table slots). A frame of its own (KT13).
#[inline(never)]
fn starved_flush_set<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    set: u32,
    skip: Option<ObjId>,
    finder: Finder,
) {
    for i in 0..ks::AREAS {
        if set.checked_shr(i as u32).unwrap_or(0) & 1 == 0 {
            continue;
        }
        if let Some((_, obj)) = ks::area_at(i).filter(|&(_, o)| Some(o) != skip) {
            if skip.is_some() && matches!(finder, Finder::Flush) {
                kcore::starved::OTHER_FLUSHES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
            pager_flush_as(env, mem, obj, finder);
        }
    }
}

/// The calls that take a page's swap slot away (a decommit, a shrink: S8) end the waits for it (AVR6): the threads waiting for pages `first .. end` of `vmo` out
/// on swap look again (the page is a hole now, which reads as zeros). One load when nobody waits for a swap page (the waiter counted itself before it looked at
/// the page, `kcore::swap::waiting_enter`, and the call looks after it freed the slot: a wait that began before the free is seen). Each area in turn, under its
/// own `OBJ`: `capped(AREAS)`, O(log n + waiters ended) each. No lock held.
pub fn swap_slots_taken<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
    (first, end): (u64, u64),
) {
    if ks::waiting() == 0 {
        return;
    }
    for i in 0..ks::AREAS {
        if let Some((_, obj)) = ks::area_at(i) {
            // (the waiters of the pages the call took end; the area's waiters behind them have no event of their own now that the head is gone: the area is flushed,
            // so that the next waiter is the head, begins its read or is starved on its own account)
            crate::pager::end_waits(
                env,
                &crate::pager::Ending {
                    obj,
                    vmo,
                    first,
                    end,
                    result: kcore::pager::encode(Ok(())),
                    calls_only: false,
                },
            );
            // (negative control `fault-decommit-no-flush`: the waiters behind the ended ones have no event)
            if !cfg!(feature = "fault-decommit-no-flush") {
                pager_flush_as(env, mem, obj, Finder::Flush);
            }
        }
    }
}

/// What an answer ended.
enum Answered {
    /// A write: the room waits look again.
    Write,
    /// A read: the waits for this page end with `result`.
    Page {
        vmo: kcore::aspace::VmoRef,
        page: u64,
        result: u32,
    },
    Nothing,
}

/// The answer to the request on window page `idx`, under the area's lock: a write that was acknowledged frees its frame (acknowledged or not, the window page
/// is free and a waiter for room looks again), a read brings its page back or fails. A frame of its own (KT13).
#[inline(never)]
fn answer<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    area: &mut ks::Area,
    idx: usize,
    kind: Kind,
    status: Status,
) -> Answered {
    let ok = status == Status::Ok;
    match kind {
        Kind::Write => {
            let _ = ks::out_done(mem, area, idx, ok);
            Answered::Write
        }
        Kind::Read => match ks::in_done(mem, area, idx, ok) {
            Read::Brought { vmo, page } | Read::Gone { vmo, page } => Answered::Page {
                vmo,
                page,
                result: kcore::pager::encode(Ok(())),
            },
            Read::Failed { vmo, page } => {
                let why = if ok { Status::BadState } else { status };
                Answered::Page {
                    vmo,
                    page,
                    result: kcore::pager::encode(Err(why)),
                }
            }
            Read::Stray => Answered::Nothing,
        },
    }
}

/// A write ended (or an area died with writes in flight): the threads that wait for room (for a frame to come free) look again: the room waits of every
/// area end, one area's lock at a time (P17).
pub fn wake_room<E: Env + ?Sized>(env: &mut E) {
    for i in 0..ks::AREAS {
        if let Some((_, obj)) = ks::area_at(i) {
            crate::pager::end_waits(
                env,
                &crate::pager::Ending {
                    obj,
                    vmo: ks::ROOM_VMO,
                    first: 0,
                    end: u64::MAX,
                    result: kcore::pager::encode(Ok(())),
                    calls_only: false,
                },
            );
        }
    }
}

/// Is a swap-out sweep worth running (an area is attached)? No lock.
pub fn swap_alive() -> bool {
    ks::any_area()
}

/// Pick: the next step of the swap-out sweep (under the family's lock).
pub fn swap_pick<M: PhysMem>(c: &mut impl crate::WithMem<M>) -> Picked {
    let Some(f) = c.mem_mut().swappable() else {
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
pub fn swap_settle<M: PhysMem>(c: &mut impl crate::WithMem<M>, step: &Step) -> Option<(u64, u64)> {
    let victims = step.pick.victims();
    if step.used() != 0 {
        c.mem_mut().fam(step.pick.vmo).vmos.reclaim_keep(
            step.pick.vmo.id,
            step.pick.base,
            step.used(),
        );
    }
    if step.used() & victims == 0 {
        step.pick.run
    } else {
        None
    }
}

/// Begin the write-out of page `page` of VMO `vmo`: the page is in transit and its frame pinned (`kcore::swap::out_begin`), and the walk over the spaces
/// that map it begins in the same hold of the family's lock (T335 A). `None`: it is not one to take.
pub fn swap_out_begin<M: PhysMem>(
    c: &mut impl crate::WithMem<M>,
    vmo: kcore::aspace::VmoRef,
    page: u64,
) -> Option<(Pfn, MapperWalk)> {
    let pfn = ks::out_begin(c.mem_mut(), vmo, page)?;
    Some((
        pfn,
        MapperWalk::new(c.mem_mut().fam(vmo).vmos, vmo.id, page, 1),
    ))
}

/// The next step of the walk over the spaces that map the page, in the VMO or a node below it: a space (and node), `NotYet` (the step's budget is
/// spent: the caller lets go, passes a switch point and asks again, KW1) or `Done`.
pub fn swap_unmap_next<M: PhysMem>(
    c: &mut impl crate::WithMem<M>,
    vmo: kcore::aspace::VmoRef,
    walk: &mut MapperWalk,
) -> WalkStep {
    walk.next(c.mem_mut().fam(vmo).vmos)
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
/// (`kcore::swap::out_stage`). `Full` when there is none (the page is as it was). The areas are walked in the areas' table: the ledger's cover and room
/// first (atomics, LGS2), then each candidate's `OBJ` in turn, once to ask whether the page has an I/O in flight on it and once to stage; the page's family
/// `VMO` under it (amendment (l)).
pub fn swap_out_stage<M: PhysMem, E: Env + ?Sized>(
    env: &E,
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
    page: u64,
    pfn: Pfn,
) -> Stage {
    let nos = stage_candidates(mem, vmo);
    // (an I/O of the page on any area: the page is never put out again while one is)
    if stage_busy(env, vmo, page) {
        ks::out_abandon(mem, vmo, page, pfn);
        mem.end();
        return Stage::GivenUp;
    }
    for (i, &no) in nos.iter().enumerate() {
        if no == 0 {
            continue;
        }
        if let Some(st) = stage_on(env, mem, (i, no), (vmo, page, pfn)) {
            return st;
        }
    }
    ks::out_abandon(mem, vmo, page, pfn);
    mem.end();
    Stage::Full
}

/// The areas that take the VMO's job and have room in the ledger, by slot of the areas' table (0: none). A frame of its own (KT13).
#[inline(never)]
fn stage_candidates<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
) -> [u64; ks::AREAS] {
    let job = mem.fam(vmo).vmos.job_of(vmo.id);
    mem.end();
    let mut nos = [0u64; ks::AREAS];
    let Some(j) = job else { return nos };
    for (i, n) in nos.iter_mut().enumerate() {
        if let Some((no, _)) = ks::area_at(i) {
            if mem
                .ledger()
                .at(|jobs| jobs.swap_covers(no, j) && jobs.swap_has_room(no))
            {
                *n = no;
            }
        }
    }
    nos
}

/// Has the page an I/O in flight on any area (each area's `OBJ` in turn)? A frame of its own (KT13).
#[inline(never)]
fn stage_busy<E: Env + ?Sized>(env: &E, vmo: kcore::aspace::VmoRef, page: u64) -> bool {
    (0..ks::AREAS).any(|i| {
        ks::area_at(i).is_some_and(|(_, obj)| {
            ipc::with_pager(env.reg(), obj, |p| {
                p.area.as_deref().is_some_and(|a| a.busy(vmo, page))
            })
            .unwrap_or(false)
        })
    })
}

/// The stage on area number `no` (in slot `i` of the table), under its `OBJ`, if it is still that area, alive, with a window page free. A frame of its own
/// (KT13).
#[inline(never)]
fn stage_on<M: PhysMem, E: Env + ?Sized>(
    env: &E,
    mem: &mut dyn MemAccess<M>,
    (i, no): (usize, u64),
    (vmo, page, pfn): (kcore::aspace::VmoRef, u64, Pfn),
) -> Option<Stage> {
    let (n, obj) = ks::area_at(i)?;
    if n != no {
        return None;
    }
    ipc::with_pager(env.reg(), obj, |p| {
        if !p.alive {
            return None;
        }
        let area = p
            .area
            .as_deref_mut()
            .filter(|a| a.pager == no && a.free_index().is_some())?;
        let st = ks::out_stage(mem, area, vmo, page, pfn);
        mem.end();
        Some(st)
    })
    .flatten()
}

/// Write the requests that are queued on every area's channel (`pager_flush`).
pub fn swap_flush_all<M: PhysMem, E: Env + ?Sized>(env: &mut E, mem: &mut dyn MemAccess<M>) {
    for i in 0..ks::AREAS {
        if let Some((_, obj)) = ks::area_at(i) {
            pager_flush(env, mem, obj);
        }
    }
}

/// The area a room wait is made on: the first in the areas' table (a room wait names it by number; its check is made under its lock, P17).
pub fn room_area() -> Option<u64> {
    (0..ks::AREAS).find_map(|i| ks::area_at(i).map(|(no, _)| no))
}
