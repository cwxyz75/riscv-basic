//! Pagers (MM9, KERNEL-V1-SPEC 4.4): `pager_create`, `pager_supply`, `pager_fail`, and the steps of a thread's wait for a page. Pure: the kernel
//! blocks and wakes the threads; this decides what is asked of the pager, moves the frames, and says who to wake.
//!
//! **Where a pager's state is** (OMM1, SCHED-SMP-SPEC amendment 2026-12-06 (e)): in its object's body (`ipc::PagerObj`), all of it under the object's
//! own `OBJ`: whether it is alive, the head of its waiters (nodes on the waiters' own stacks, `klock::waitlist`; the rules are `kcore::pager`'s), the
//! object of its request channel's kernel end, and its swap area if it is one. Nothing here is under a global lock: the calls still resolve their handles in a
//! section of it (until OMM3), and do everything that touches a pager's state after it, through an [`Env`].
//!
//! * **The lost wake-up (P7).** A waiter holds the pager's `OBJ` across `alive`, the page's presence in its family (the family's `VMO`, which comes
//!   after `OBJ`) and its link ([`pager_wait_begin`]). A supplier moves the frames in its family's sections and **then** takes the pager's `OBJ` to end
//!   the waits ([`end_waits`]): a waiter that looked before the move is linked before the ender's scan; one that looked after finds the page.
//! * **A request written once (P6).** Two `OBJ` locks of different objects are taken only in ascending order, and a channel write takes its pair's,
//!   so the write is made with no pager lock held: a flusher claims the oldest unsent request under the pager's `OBJ`, writes it, and says how it went
//!   ([`pager_flush`]).
//! * **A dead pager (P15).** `alive` is cleared under the pager's `OBJ` before anything else of the death, and every path checks it first under the
//!   same lock. A write a flusher began before the destruction goes by the end's object with its generation: once the end is closed it finds no
//!   object (BAD_HANDLE) or a closed peer, and writes nothing. A death is found by a write that meets the
//!   closed peer, or by the close that destroyed the reader (it lists the pager, and its payer calls [`pagers_reap`] after its section, AVR1); no wait has a
//!   tick (AVR6). It ends the waits and undoes a swap area's I/O ([`pager_died`]).

use crate::proc::Machine;
use crate::UserState;
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use alloc::boxed::Box;
use alloc::vec::Vec;
use kcore::aspace::{PagerNeed, VmoError};
use kcore::fbox::FBox;
use kcore::handle::HandleTable;
use kcore::ipc::{self, KObj, Kobjs, Quota};
#[allow(unused_imports)]
use kcore::job::{JobError, JobId, JobsAt, Resource};
use kcore::object::{ObjId, Registry};
use kcore::pager::{Outcome, PagerIndex, WaitNode, Woken, BATCH, GRANT_KEY};
use kcore::pagetable::PhysMem;
use kcore::sched::Tid;
use kcore::vmofam::MemAccess;
use klock::waitlist::WaitIndex;

fn map_vmo_error(e: VmoError) -> Status {
    match e {
        VmoError::Gone => Status::BadHandle,
        VmoError::NoMemory => Status::NoMemory,
        VmoError::Quota => Status::Quota,
        VmoError::NotSuppliable => Status::BadState,
        // (DSC4: the supply's source is sealed against writes)
        VmoError::Sealed => Status::AccessDenied,
        VmoError::Busy | VmoError::NeedPager => crate::refuse(),
        _ => Status::InvalidArgs,
    }
}

/// What the pagers' steps reach beyond the state they are given: the registry (each pager's body under its `OBJ`), the waiters' list over a head (the
/// kernel's is `klock::waitlist`'s intrusive list, which only the kernel may make: its contract is the waiters' frames), the kernel's own channel writes
/// and closes, the wakes and the ledger. Every method is called with **no pager lock held**, but for `list`, which is called under the pager's `OBJ`.
pub trait Env {
    /// The object registry.
    fn reg(&self) -> &Registry<KObj>;
    /// Run `f` over the index headed by `head` (the caller holds the lock of the pager whose head it is).
    fn list(&self, head: &mut PagerIndex, f: &mut dyn FnMut(&mut WaitIndex<'_>));
    /// The kernel's write of `msg` on the peer of channel end `end` (`ipc::hot::kernel_write`): the bytes are staged by the implementation before any
    /// lock.
    fn write(&mut self, end: ObjId, msg: &[u8]) -> Result<(), Status>;
    /// Close the kernel's handle `h` in its own table (a pager's request-channel end, at its destruction).
    /// Close the kernel's end of a dead pager's channel and give `job` back what `close` holds ([`close_paid`]). A kernel that has no context for it
    /// now leaves it to a kernel thread (`close.later`) and does not wait (HR1).
    fn close_kernel_end(&mut self, h: Handle, job: JobId, close: ipc::PagerClose);
    /// Wake `tids` (no lock held).
    fn wake(&mut self, tids: &[Tid]);
    /// Run the next step of each read request whose address is in `reqs` (AVR2): the waits that ended were theirs, and the thread that ended them runs the steps, with
    /// no lock held. The kernel runs them at once; the host's tests keep them for the test to schedule (`HostEnv::take_steps`).
    fn step_requests(&mut self, reqs: &[usize]) {
        debug_assert!(
            reqs.is_empty(),
            "an env that owns no read requests was handed some"
        );
    }
    /// Wait for the walk that holds a page off (`FaultError::Fenced`, OD283/OD284) to end, lending the thread's priority to the walker. **A kill of the thread does not end it**: the
    /// step is a read request's, which nothing ends but its own outcomes (the second amendment's item 8); the walk is bounded (KW1). The host's has no walks: it returns at once.
    fn fence_wait(&mut self, need: PagerNeed) {
        let _ = need;
    }
    /// A request is complete: raise READABLE on the object `obj` (a request's handle may be closed already: the id then names nothing and nothing is raised).
    fn raise_readable(&mut self, obj: ObjId) {
        let _ = obj;
    }
    /// The flags of the VMO object `obj`, changed by `f` under the object's `OBJ` and its word settled in the same take (`ipc::vmo_flags_settled`, STR7): the level NO_HOLDERS of a file's
    /// maker, read from the file's count in a section of its family opened inside `f`. An object that is gone names nothing and `f` does not run. No lock held by the caller.
    fn settle_flags(&mut self, obj: ObjId, f: &mut dyn FnMut(&mut u8) -> bool) {
        let _ = (obj, f);
        debug_assert!(
            false,
            "an env that settles no VMO object was handed a note for one"
        );
    }
    /// The ledger (a job's list of pagers is under that job's lock, taken alone).
    fn jobs(&mut self) -> &mut dyn JobsAt;
    /// A preemption point between two batches of a long walk (KW1: no lock held; the kernel passes `irq::window()`).
    fn between(&mut self) {
        self.jobs().step_point();
    }
    /// A point between two holds of a pager's `OBJ` where another flusher could run (the host's tests put one there; the kernel's is nothing). No lock held.
    fn race_point(&mut self) {}
    /// One swap-out pass run by the waiter itself (AVR6, S4/S5's entry: write-outs are queued by the thread beginning its own wait, which lends them its priority):
    /// the pages whose write was queued. `in_call`: a call's pass has a preemption point between its steps, a fault's a switch point. No lock held. The host's has no
    /// pages to write.
    fn swap_pass(&mut self, in_call: bool) -> u64 {
        let _ = in_call;
        0
    }
    /// Queue the memory worker's once-only unit `SWAP_STARVED` (AVR6): it runs a swap-out pass and flushes the starved areas, lifted to priority `prio` (the best
    /// of the starved waiters', CONCURRENCY rule 3: one known thread does it, so it inherits). Legal with no lock held; the host's does nothing.
    fn starved_unit(&mut self, prio: u8) {
        let _ = prio;
    }
}

/// Who runs a flush, which says what it does when a swap read finds no frame (AVR6, the starved state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finder {
    /// A thread beginning its own wait (`prio`: its effective priority): writes pages out itself, one pass, as the tick did.
    Waiter { prio: u8, in_call: bool },
    /// Any other flush (a swap pager's answer, the pager's read of its channel, a pass's flush): with nothing in flight it queues the memory worker's unit.
    Flush,
    /// The memory worker's unit, which has run its pass already.
    Worker,
}

impl Finder {
    /// The priority the finder's starved mark carries (a flush that is no waiter's carries none).
    fn prio(self) -> u8 {
        match self {
            Finder::Waiter { prio, .. } => prio,
            _ => 0,
        }
    }
}

/// The caller of a pager or swap call as its sections see it (OMM3): the registry (its slot cells: a lookup takes no lock, OD276), the caller's handle table
/// (looked up with no lock; changed only under its `HT`, which the kernel takes for a call that inserts), and the other processes (their headers: the stranger
/// look's jobs). No process record and no `OBJ0`.
#[derive(Clone, Copy)]
pub struct Caller<'a> {
    pub reg: &'a Registry<KObj>,
    pub handles: &'a dyn kcore::hview::Lookup,
    pub procs: &'a dyn crate::Procs,
}

impl<'a> Caller<'a> {
    /// The caller `me` of a host world's state (the one-go forms): BAD_STATE when it is not in the process table.
    pub fn of(us: &'a UserState, me: u64) -> Result<Caller<'a>, Status> {
        let p = us.procs.get(&me).ok_or(Status::BadState)?;
        Ok(Caller {
            reg: &us.reg,
            handles: &*p.handles,
            procs: &us.procs,
        })
    }
}

/// A pager as a call resolved it: its number and its object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagerRef {
    pub id: u64,
    pub obj: ObjId,
}

/// The next pager number (F12): small and sequential, from 1 (a swap slot carries an area's number in its high bits, so it must stay below `1 << 20`:
/// `swap_attach` checks).
static NEXT_PAGER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// A new pager's number: below `kcore::aspace::STALE_PAGER` (the lowest of the five numbers a `PagerNeed` keeps for what is no pager's page; a VMO's record keeps it in 32
/// bits, `kcore::aspace`), NO_MEMORY past it. A frame of its own (KT13).
#[inline(never)]
fn next_pager() -> Result<u64, Status> {
    let id = NEXT_PAGER.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if id >= u64::from(kcore::aspace::STALE_PAGER) {
        return Err(Status::NoMemory);
    }
    Ok(id)
}

/// `pager_create() -> (pager, channel)`: a pager and the user end of the channel the kernel writes its requests on (it keeps the other end).
pub fn pager_create(
    us: &mut UserState,
    jobs: &mut dyn JobsAt,
    me: u64,
    a: [u64; 6],
) -> Result<(u64, u64), Status> {
    let UserState { shared, sec, .. } = us;
    let crate::Shared {
        reg, ktable, procs, ..
    } = &**shared;
    let caller = procs.get(&me).ok_or(Status::BadState)?;
    pager_create_in(
        &mut Kobjs::new(reg, sec),
        (&caller.handles, caller.job),
        ktable,
        jobs,
        (a, &mut close_room(None)?),
    )
}

/// `pager_create` over the call's objects with **no `OBJ0`** (OMM3): `handles` is the caller's table, whose `HT` the caller holds for the whole call (the
/// inserts, and the pager's listing under its job before any other thread of the process can close the new handles); the request channel's kernel end goes into
/// the kernel's own table `ktable` (`HT` of the last instance, after the caller's); the pager's object is made the hot way (`ipc::hot::pager_object_create`)
/// under the caller's `HT` and a pin, or on the full path when the hot one cannot.
pub fn pager_create_in(
    objs: &mut Kobjs,
    (handles, job): (&klock::htcell::HtCell, JobId),
    ktable: &klock::htcell::HtCell,
    jobs: &mut dyn JobsAt,
    (a, close): ([u64; 6], &mut Option<FBox<ipc::PagerClose>>),
) -> Result<(u64, u64), Status> {
    let payer = pager_room(objs, (handles, job), jobs, a[0])?;
    let id = next_pager()?;
    let mut new = NewPager { payer, id, close };
    let (ph, ch, obj) =
        ktable.with_table_mut(|kt| pager_make_in(objs, (handles, kt), jobs, &mut new))?;
    let listed = pager_list(jobs, payer.job(), obj)
        .and_then(|()| close_charge(objs, jobs, payer.job(), obj));
    if let Err(e) = listed {
        // (no room in the job's list after all: the pager goes again through its handles, under the same `HT`; its destruction gives back the use of the job
        // `pager_list` took and closes the kernel's end)
        let t = handles.held_mut();
        let _ = t.close(objs, Handle(ph));
        let _ = t.close(objs, Handle(ch));
        return Err(e);
    }
    Ok((ph, ch))
}

/// What a pager keeps for the close of its kernel end (`ipc::PagerClose`), with the room `later` for leaving it to a kernel thread.
pub fn close_room(
    later: Option<Box<dyn ipc::DeferredClose>>,
) -> Result<Option<FBox<ipc::PagerClose>>, Status> {
    let close = ipc::PagerClose { later, paid: false };
    Ok(Some(FBox::try_new(close).map_err(|_| Status::NoMemory)?))
}

/// The new pager's job pays for the queued close of its kernel end (HR1): the bytes and a use of its record, held until the close has been made
/// ([`close_paid`]), so a job cannot queue closes it has not paid for.
fn close_charge(objs: &Kobjs, jobs: &mut dyn JobsAt, job: JobId, obj: ObjId) -> Result<(), Status> {
    jobs.at(|j| {
        j.charge(job, Resource::KernelBytes, ipc::PAGER_CLOSE_BYTES)?;
        j.retain(job);
        Ok::<(), JobError>(())
    })
    .map_err(crate::job_status)?;
    ipc::with_pager(objs.registry(), obj, |p| {
        if let Some(close) = p.close.as_mut() {
            close.paid = true;
        }
    })
    .ok_or(Status::BadState)
}

/// The close of a pager's kernel end has been made: its job gets back what [`close_charge`] took.
pub fn close_paid(jobs: &mut dyn JobsAt, job: JobId) {
    jobs.at(|j| {
        j.credit(job, Resource::KernelBytes, ipc::PAGER_CLOSE_BYTES);
        j.release(job);
    });
}

/// `pager_create`'s room, before anything changes: the job `value` names (0: the caller's own; a job handle with MANAGE; AC4) and its creation policy (a pager and its
/// channel are made: either kind forbidden is ACCESS_DENIED), room for both handles (so that the inserts cannot fail and strand an end),
/// and room in the job's list of pagers. A frame of its own (KT13).
#[inline(never)]
fn pager_room(
    objs: &Kobjs,
    (handles, job): (&klock::htcell::HtCell, JobId),
    jobs: &mut dyn JobsAt,
    value: u64,
) -> Result<kcore::job::Payer, Status> {
    // (both kinds in one payer: the pager and its channel are charged to it, T329)
    let payer = crate::payer_admit(
        objs,
        handles,
        job,
        jobs,
        (value, abi::deny::PAGER | abi::deny::CHANNEL),
    )?;
    if handles.held_ref().room() < 2 {
        return Err(Status::Quota);
    }
    handles
        .held_mut()
        .reserve(2)
        .map_err(|_| Status::NoMemory)?;
    jobs.at(|j| j.pager_reserve(payer.job()))
        .map_err(|_| Status::NoMemory)?;
    Ok(payer)
}

/// `pager_make_in`'s request channel, charged to `payer`. A frame of its own (KT13).
#[inline(never)]
fn pager_channel(
    objs: &mut Kobjs,
    kt: &mut HandleTable,
    jobs: &mut dyn JobsAt,
    payer: kcore::job::Payer,
) -> Result<(Handle, Handle, (ObjId, ObjId)), Status> {
    let mut q = Quota::new(jobs, payer);
    request_channel(objs, kt, &mut q)
}

/// What a pager being made is made of, carried by reference through the frames that make it (KT13).
struct NewPager<'a> {
    payer: kcore::job::Payer,
    id: u64,
    close: &'a mut Option<FBox<ipc::PagerClose>>,
}

/// `pager_create`'s channel, handles and object, under the kernel's table `kt` (held) and the caller's (`HT` held by the caller). A frame of its own (KT13).
#[inline(never)]
fn pager_make_in(
    objs: &mut Kobjs,
    (handles, kt): (&klock::htcell::HtCell, &mut HandleTable),
    jobs: &mut dyn JobsAt,
    new: &mut NewPager<'_>,
) -> Result<(u64, u64, ObjId), Status> {
    let payer = new.payer;
    let (kernel_end, user_end, (end_obj, user_obj)) = pager_channel(objs, kt, jobs, payer)?;
    let ch = pager_user_end(objs, (handles.held_mut(), kt), (kernel_end, user_end))?;
    let (ph, obj) = pager_object_watched(
        objs,
        (handles, kt),
        jobs,
        (end_obj, new),
        (ch, kernel_end, user_obj),
    )?;
    Ok((ph, ch.0, obj))
}

/// The pager object and its watch (AVR1): `pager_object`, then `pager_watch`; on a refusal of the watch the pager goes again through its handles, as
/// `pager_create_in` does for a refusal of its list. A frame of its own (KT13).
#[inline(never)]
fn pager_object_watched(
    objs: &mut Kobjs,
    (handles, kt): (&klock::htcell::HtCell, &mut HandleTable),
    jobs: &mut dyn JobsAt,
    (end_obj, new): (ObjId, &mut NewPager<'_>),
    (ch, kernel_end, user_obj): (Handle, Handle, ObjId),
) -> Result<(u64, ObjId), Status> {
    let (ph, obj) = pager_object(
        objs,
        (handles, kt),
        jobs,
        (new.id, end_obj, new.payer),
        (ch, kernel_end),
    )?;
    let close = &mut new.close;
    // (before anything can destroy the pager: the close of its kernel end then has its room, HR1)
    ipc::with_pager(objs.registry(), obj, |p| p.close = close.take()).ok_or(Status::BadState)?;
    if let Err(e) = pager_watch(objs, (handles, kt), (obj, user_obj), kernel_end) {
        let t = handles.held_mut();
        let _ = t.close(objs, Handle(ph));
        let _ = t.close(objs, ch);
        return Err(e);
    }
    Ok((ph, obj))
}

/// The new pager's request channel made known to it and to the death of its reader (AVR1): the user end's object is kept in the pager (the flush mark goes on it),
/// and the kernel's end is watched for its peer's destruction under the pager's slot, so the close that takes the user end's last reader away lists the pager for
/// the payer to carry its death out (`pagers_reap`). The caller's table (`HT` held) keeps its user end from closing before this. A frame of its own (KT13).
#[inline(never)]
fn pager_watch(
    objs: &mut Kobjs,
    (handles, kt): (&klock::htcell::HtCell, &mut HandleTable),
    (obj, user_obj): (ObjId, ObjId),
    kernel_end: Handle,
) -> Result<(), Status> {
    let _ = handles;
    ipc::with_pager(objs.registry(), obj, |p| p.user_end = user_obj).ok_or(Status::BadState)?;
    ipc::channel_watch_peer_close(
        objs,
        &*kt,
        kernel_end,
        kcore::object::CLOSE_PAGER,
        u64::from(obj.index()),
    )
}

/// The new pager listed under its job, which it holds a use of until its destruction unlists it: the use taken, and the room made and the entry inserted **in one
/// hold of the job's lock** (OMM3: two creations in one job are not serialised by anything else since the global lock left them; `pager_room` made room early, so this
/// is not refused in practice). `Err`: no memory for the entry (the use is taken all the same, and the pager's destruction gives it back). A frame of its own
/// (KT13).
#[inline(never)]
fn pager_list(jobs: &mut dyn JobsAt, job: JobId, obj: ObjId) -> Result<(), Status> {
    jobs.at(|j| {
        j.retain(job);
        j.pager_reserve_add(job, obj)
    })
    .map_err(|_| Status::NoMemory)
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
    (handles, ktable): (&klock::htcell::HtCell, &mut HandleTable),
    jobs: &mut dyn JobsAt,
    (id, end_obj, payer): (u64, ObjId, kcore::job::Payer),
    (ch, kernel_end): (Handle, Handle),
) -> Result<(u64, ObjId), Status> {
    let job = payer.job();
    // (OMM3: the hot way under the caller's `HT` and a pin, the full path when it cannot)
    let made = crate::iodomain::make_object(
        objs,
        &mut crate::Handles::new(handles),
        jobs,
        |v, t, room, jobs| {
            ipc::hot::pager_object_create(
                v,
                t,
                room,
                ((id, kernel_end, end_obj, job), Rights::PAGER),
                payer,
                jobs,
            )
        },
        |objs, t, q| {
            ipc::pager_object_create_in(objs, t, (id, kernel_end, end_obj, job), Rights::PAGER, q)
        },
        payer,
    )
    .0;
    match made {
        Ok((ph, obj)) => Ok((ph.0, obj)),
        Err(e) => {
            let _ = handles.held_mut().close(objs, ch);
            let _ = ktable.close(objs, kernel_end);
            Err(e)
        }
    }
}

/// The pager's request channel: both ends, with the kernel's end watched for its peer's close (ORG1: the registry counts the deaths, and the memory worker's
/// walk finds the pager), and room kept on the user end's queue for every message it may hold (`channel_reserve_queue`, charged to the payer: the kernel's
/// writes, made with no lock above the pair's (`ipc::hot::kernel_write`), never grow it). Nothing is left on an error. A frame of its own (KT13).
#[inline(never)]
fn request_channel(
    objs: &mut ipc::Kobjs,
    ktable: &mut kcore::handle::HandleTable,
    q: &mut Quota<'_>,
) -> Result<(abi::Handle, abi::Handle, (ObjId, ObjId)), Status> {
    let (kernel_end, user_end) = ipc::channel_create_in(objs, ktable, q)?;
    let kept = ipc::channel_reserve_queue(objs, ktable, user_end, q.jobs())
        .and_then(|()| ipc::channel_end_obj(objs, &*ktable, kernel_end))
        .and_then(|k| ipc::channel_end_obj(objs, &*ktable, user_end).map(|u| (k, u)));
    match kept {
        Ok((end_obj, user_obj)) => Ok((kernel_end, user_end, (end_obj, user_obj))),
        Err(e) => {
            let _ = ktable.close(objs, kernel_end);
            let _ = ktable.close(objs, user_end);
            Err(e)
        }
    }
}

/// What a supply or a failure needs of its arguments: the pager, the VMO (one of that pager's), and the page range.
fn range<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<(PagerRef, kcore::aspace::VmoRef, u64, u64), Status> {
    let (pager, vmo) = range_handles(caller, a)?;
    let (offset, length) = (a[2], a[3]);
    if !offset.is_multiple_of(4096) || !length.is_multiple_of(4096) || length == 0 {
        return Err(Status::InvalidArgs);
    }
    let (first, count) = pager_window(
        mem.fam(vmo).vmos,
        pager.id,
        vmo.id,
        offset / 4096,
        length / 4096,
    )?;
    // (KW1, AC7: every range call works over its range in one section, so the range is capped, after it is known to be the pager's and inside the VMO and
    // before anything else is looked at)
    if count > abi::limits::MAX_PAGER_RANGE_PAGES {
        return Err(Status::TooBig);
    }
    Ok((pager, vmo, first, count))
}

/// `range`'s two handles: the pager (MANAGE) and the VMO. A frame of its own (KT13).
#[inline(never)]
fn range_handles(
    caller: Caller<'_>,
    a: &[u64; 6],
) -> Result<(PagerRef, kcore::aspace::VmoRef), Status> {
    let (id, obj) = ipc::pager_ref_of(caller.reg, caller.handles, Handle(a[0]), Rights::MANAGE)?;
    let vmo = ipc::vmo_of(caller.reg, caller.handles, Handle(a[1]), Rights::NONE)?;
    Ok((PagerRef { id, obj }, vmo))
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
        Some((p, _, _)) if p == pager => {}
        Some(_) => return Err(Status::AccessDenied),
        None => return Err(Status::InvalidArgs),
    }
    let size = vmos.pages(vmo).ok_or(Status::BadHandle)?;
    if first.checked_add(count).is_none_or(|end| end > size) {
        return Err(Status::InvalidArgs);
    }
    Ok((first, count))
}

/// The waits a step ends: those of pager `obj` for pages `first .. end` of `vmo`, with `result` (`kcore::pager::encode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ending {
    pub obj: ObjId,
    pub vmo: kcore::aspace::VmoRef,
    pub first: u64,
    pub end: u64,
    pub result: u32,
    /// Only the waits of calls end (STR10, B3: a `Budget` refusal of a grant): a fault's stays and its page is asked for again, as a fault's.
    pub calls_only: bool,
}

/// Wake the threads among the waits that ended and run the steps of the requests (no lock held).
fn wake_ended<E: Env + ?Sized>(env: &mut E, ended: &[Woken]) {
    let mut tids = [0 as Tid; BATCH];
    let mut reqs = [0usize; BATCH];
    let (mut nt, mut nr) = (0usize, 0usize);
    for w in ended {
        if w.req != 0 {
            if let Some(r) = reqs.get_mut(nr) {
                *r = w.req;
                nr = nr.saturating_add(1);
            }
        } else if let Some(t) = tids.get_mut(nt) {
            *t = w.tid;
            nt = nt.saturating_add(1);
        }
    }
    if let Some(t) = tids.get(..nt).filter(|t| !t.is_empty()) {
        env.wake(t);
    }
    // (negative control `fault-aread-no-step`: an ender hands its requests' steps to nobody)
    if let Some(r) = reqs
        .get(..nr)
        .filter(|r| !r.is_empty() && !cfg!(feature = "fault-aread-no-step"))
    {
        env.step_requests(r);
    }
}

/// End the waits `e` names (P7: the caller's family sections have ended, and the frames moved before this): under the pager's `OBJ`, up to `BATCH` at a
/// time, each node's result stored last; the threads woken with the lock let go; again until none is left. Never under a family's `VMO` (the order puts
/// `OBJ` first). O(log n + waiters ended): the pages are a range of the pager's index.
pub fn end_waits<E: Env + ?Sized>(env: &mut E, e: &Ending) {
    end_matching(
        env,
        e.obj,
        if e.calls_only {
            Sel::Calls(e.vmo.uid, e.first, e.end)
        } else {
            Sel::Pages(e.vmo.uid, e.first, e.end)
        },
        (e.result, false),
    );
}

/// Which waits of a pager an end names: the pages `first .. end` of the VMO whose uid is given, or every one (the pager's death).
#[derive(Debug, Clone, Copy)]
enum Sel {
    Pages(u64, u64, u64),
    /// The call waiters of the pages (STR10, B3): the faults stay.
    Calls(u64, u64, u64),
    All,
}

/// End the waits of pager `obj` that `sel` names, with `result`, in batches (see `end_waits`); `slice`: a preemption point passes between two batches (a
/// death's, KW1).
#[inline(never)]
fn end_matching<E: Env + ?Sized>(env: &mut E, obj: ObjId, sel: Sel, (result, slice): (u32, bool)) {
    loop {
        let mut out = [Woken::default(); BATCH];
        let (n, again) = {
            let env_r: &E = env;
            ipc::with_pager(env_r.reg(), obj, |p| {
                let (mut n, mut again) = (0usize, false);
                env_r.list(&mut p.waiters, &mut |w| {
                    n = match sel {
                        Sel::Pages(u, a, b) => {
                            kcore::pager::end_pages(w, (u, a, b), result, &mut out)
                        }
                        Sel::Calls(u, a, b) => {
                            // (the batch is full with waiters left, or it is not: a batch of exactly `BATCH` that left nothing is the end)
                            let (k, more) =
                                kcore::pager::end_calls_pages(w, (u, a, b), result, &mut out);
                            again = more;
                            k
                        }
                        Sel::All => kcore::pager::end_all(w, result, &mut out),
                    };
                    if !matches!(sel, Sel::Calls(..)) {
                        again = n == BATCH;
                    }
                });
                (n, again)
            })
            .unwrap_or((0, false))
        };
        if let Some(t) = out.get(..n).filter(|t| !t.is_empty()) {
            wake_ended(env, t);
        }
        if !again {
            return;
        }
        if slice {
            env.between();
        }
    }
}

/// `pager_supply`'s first two steps: the begin (the arguments checked, the pages to move) and the walk that takes the source's pages out of every space that
/// maps them. A frame of its own (KT13).
#[inline(never)]
fn supply_begin_walk<M: PhysMem>(
    us: &mut UserState,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    machine: &mut impl Machine,
    (me, a): (u64, [u64; 6]),
    call: &mut SupplyCall,
) -> Result<(), Status> {
    Caller::of(us, me).and_then(|caller| pager_supply_begin(caller, mem, a, call))?;
    crate::walks::walk_all((&us.procs, spaces), mem, machine, &mut call.walk);
    Ok(())
}

/// `pager_supply(pager, vmo, offset, length, source, source_offset)`: move the pages of `source` (an anonymous VMO of the caller's, WRITE) to
/// the pager's VMO and wake the threads waiting for them. The frames are not copied; the charge follows them. The one-go form (the host tests): the
/// parts the kernel runs as sections of their own with a switch point between them (`pager_supply_begin`, the walk, `pager_supply_step`, `pager_supply_end`, then the waits
/// ended with no section open), in a section that holds every space the walk visits.
/// Returns the waits to end (`end_waits`, which the caller runs once it has let go of the spaces: `OBJ` comes before `AS`) and the answer.
pub fn pager_supply<M: PhysMem>(
    us: &mut UserState,
    spaces: &mut crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    machine: &mut impl Machine,
    me: u64,
    a: [u64; 6],
) -> (Option<Ending>, Result<(), Status>) {
    let mut call = SupplyCall::EMPTY;
    if let Err(e) = supply_begin_walk(us, spaces, mem, machine, (me, a), &mut call) {
        return (None, Err(e));
    }
    supply_finish_end(mem, &call)
}

/// `pager_supply`'s last section and the end of its hold. A frame of its own (KT13).
#[inline(never)]
fn supply_finish_end<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    call: &SupplyCall,
) -> (Option<Ending>, Result<(), Status>) {
    let (ending, r) = pager_supply_finish(mem, call);
    mem.end();
    (Some(ending), r)
}

/// A `pager_supply` its first section began (T335 C): the pages to move, and the walk that takes the source's pages out of every space that maps
/// them, a space at a time (`crate::walks`), before the last section moves them (`pager_supply_step`).
#[derive(Clone, Copy, Debug)]
pub struct SupplyCall {
    pager: ObjId,
    vmo: kcore::aspace::VmoRef,
    first: u64,
    count: u64,
    src: kcore::aspace::VmoRef,
    sfirst: u64,
    /// The walk over the source's mappings.
    pub walk: crate::VmoWalk,
}

impl SupplyCall {
    /// The source VMO (the one the supply's fence holds off).
    pub fn source(&self) -> kcore::aspace::VmoRef {
        self.src
    }

    /// No supply (the place the caller keeps one in before `pager_supply_begin` fills it). A constant (KT13).
    pub const EMPTY: SupplyCall = SupplyCall {
        pager: ObjId::NONE,
        vmo: kcore::aspace::VmoRef::NONE,
        first: 0,
        count: 0,
        src: kcore::aspace::VmoRef::NONE,
        sfirst: 0,
        walk: crate::VmoWalk::EMPTY,
    };
}

/// `pager_supply`'s first section (holding no `AS` lock): every argument checked, and refused for what is wrong with the VMOs before any mapping
/// is touched; then the source is marked as supplying (`Vmos::supply_hold`: from here a fault on it is held off, and a call that would change it
/// waits for the supply, lending, and is made again: OD284) and the walk over its mappings begins, in that same hold of its family's lock. The kernel then runs the walk and, **always**,
/// `pager_supply_end`, which takes the mark down.
pub fn pager_supply_begin<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
    call: &mut SupplyCall,
) -> Result<(), Status> {
    supply_args(caller, mem, &a, call)?;
    let (src, sfirst, count) = (call.src, call.sfirst, call.count);
    let f = mem.fam(src);
    f.vmos
        .supply_hold(src.id, sfirst, count)
        .map_err(map_vmo_error)?;
    call.walk
        .begin_own(f.vmos, (src.id, sfirst, count), crate::WalkEnd::Supply);
    Ok(())
}

/// Where a `pager_supply`'s last part is (NR3): the frames' cursor (`kcore::vmofam::SupplyCursor`) and how many of the pages moved have had their waits ended.
/// Kept on the call's own frame; a supply held off part-way by a holder of its destination waits and goes on from it.
#[derive(Clone, Copy, Debug, Default)]
pub struct SupplyProgress {
    /// The frames' cursor.
    pub cur: kcore::vmofam::SupplyCursor,
    /// The pages (from the first) whose waits `Ending`s already named.
    pub ended: u64,
}

/// What a [`pager_supply_step`] came to.
#[derive(Debug, PartialEq, Eq)]
pub enum SupplyOutcome {
    /// A batch moved, more are to come.
    More,
    /// The next source page is out on swap and the destination lacks it (T389): the swap read's need is posted (`NeedKind::Page`); the caller ends the section, waits for the page and steps again.
    /// Or, as below, the destination is held by another call after pages moved (NR3): its fence need is posted; the caller ends the section, waits for that holder with no lock
    /// held (`user::fence::wait`) and steps again, which resumes from the pages moved (the source's mark stays up: the supply is still in progress).
    Wait,
    /// The supply is over, with the call's answer. The source's mark is still up: the caller ends it (`pager_supply_end`) after the last `Ending`.
    Done(Result<(), Status>),
}

/// `pager_supply`'s last part (holding no `AS` lock), once the walk has taken the source's pages out of every space: **one batch** of the frames' move (three
/// phases, T305 B: out of the source under its family, into the pager's VMO under the other, back). What the step came to; the waits of the pages moved are
/// `pager_supply_ending`'s, which the caller ends **after** the section (`end_waits`, P7), whatever the call answers. A destination held off before any page moved is `Done(Err(refusal))` with its fence need posted: nothing changed, and the kernel makes the
/// call again once the holder ends (`walk_refused`); held off after pages moved it is [`SupplyOutcome::Wait`] (NR3): the pages moved stay supplied, and the
/// supply goes on from where it stopped. A frame of its own (KT13).
#[inline(never)]
pub fn pager_supply_step<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    call: &SupplyCall,
    prog: &mut SupplyProgress,
) -> SupplyOutcome {
    let step = kcore::vmofam::supply_step(
        mem,
        (call.vmo, call.first),
        call.count,
        (call.src, call.sfirst),
        &mut prog.cur,
    );
    match step {
        kcore::vmofam::SupplyStep::More => SupplyOutcome::More,
        kcore::vmofam::SupplyStep::Held => {
            // (the refusal was judged in an earlier hold of the destination's family than this one: a holder that ended between is seen by the join, and the
            // step is made again at once. It came only from a hold, so this cannot spin)
            mem.fam(call.vmo).vmos.post_for_call(call.vmo.id);
            SupplyOutcome::Wait
        }
        // (T389: the next page is a source page out on swap that the destination lacks: its swap read's need is posted, and the call waits for the page, as a call waits for a page it needs, and goes on)
        kcore::vmofam::SupplyStep::Swap => SupplyOutcome::Wait,
        kcore::vmofam::SupplyStep::Done(Ok(())) => SupplyOutcome::Done(Ok(())),
        kcore::vmofam::SupplyStep::Done(Err((n, e))) => {
            // (refused before any page moved, by a holder of the destination: nothing changed, so the call waits for it, lending, and is made again,
            // `walk_refused`)
            if n == 0 && e == kcore::aspace::VmoError::Busy {
                mem.fam(call.vmo).vmos.post_for_call(call.vmo.id);
            }
            SupplyOutcome::Done(Err(map_vmo_error(e)))
        }
    }
}

/// The waits of the pages `prog` has moved since the last call (adjacent to the pages before them: the first call's start at the call's first page): `None`
/// when no page moved. The caller ends them (`end_waits`) after the section of the step, before it waits for a holder or answers (P7).
pub fn pager_supply_ending(call: &SupplyCall, prog: &mut SupplyProgress) -> Option<Ending> {
    let moved = prog.cur.done;
    let ending = (moved > prog.ended).then(|| Ending {
        obj: call.pager,
        vmo: call.vmo,
        first: call.first.saturating_add(prog.ended),
        end: call.first.saturating_add(moved),
        result: kcore::pager::encode(Ok(())),
        calls_only: false,
    });
    prog.ended = moved;
    ending
}

/// The source's mark goes (a supply's last section: the threads it held off are woken by the caller, `fence::ended`).
pub fn pager_supply_end<M: PhysMem>(mem: &mut dyn MemAccess<M>, call: &SupplyCall) {
    kcore::vmofam::supply_finish_source(mem, call.src);
}

/// The one-go form of `pager_supply`'s last part (the host tests, where nothing holds the destination between two batches): the steps to the end, then the
/// source's mark goes. A destination held off part-way is an error here (`Busy`), as it was before NR3: the kernel's path waits (`pager_supply_step`).
pub fn pager_supply_finish<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    call: &SupplyCall,
) -> (Ending, Result<(), Status>) {
    let mut prog = SupplyProgress::default();
    let r = loop {
        match pager_supply_step(mem, call, &mut prog) {
            SupplyOutcome::More => {}
            SupplyOutcome::Wait => break Err(map_vmo_error(kcore::aspace::VmoError::Busy)),
            SupplyOutcome::Done(r) => break r,
        }
    };
    pager_supply_end(mem, call);
    let ending = Ending {
        obj: call.pager,
        vmo: call.vmo,
        first: call.first,
        end: call.first.saturating_add(prog.cur.done),
        result: kcore::pager::encode(Ok(())),
        calls_only: false,
    };
    (ending, r)
}

/// An id that names no live object (a supply that was never begun ends nothing).
const NO_OBJ: ObjId = ObjId::NONE;

/// `pager_supply`'s arguments, checked (refused for what is wrong with the VMOs before any mapping is touched): the pager, the VMO and its pages,
/// and the source and its first page, into `call`. A frame of its own (KT13).
#[inline(never)]
fn supply_args<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
    call: &mut SupplyCall,
) -> Result<(), Status> {
    // (the source's handle is looked at before `range`'s section, OSP4 part 2: `OBJ` before `VMO`; its error still comes after `range`'s)
    let src = ipc::vmo_of(caller.reg, caller.handles, Handle(a[4]), Rights::WRITE);
    let (pager, vmo, first, count) = range(caller, mem, a)?;
    let src = src?;
    if !a[5].is_multiple_of(4096) || src == vmo {
        return Err(Status::InvalidArgs);
    }
    let sfirst = a[5] / 4096;
    supply_sides(caller.procs, mem, (vmo, first), count, (src, sfirst))?;
    call.pager = pager.obj;
    call.vmo = vmo;
    call.first = first;
    call.count = count;
    call.src = src;
    call.sfirst = sfirst;
    Ok(())
}

/// `supply_args`'s checks of the two VMOs, each side read under its own family; the refusals come in the order of a single store's
/// `supply_check`. V1: a process of another job than the source's holds its mapping on the promise that touching it never fails; taking pages
/// from under it would break that (as `vmo_decommit` refuses). A frame of its own (KT13).
#[inline(never)]
fn supply_sides<M: PhysMem>(
    procs: &dyn crate::Procs,
    mem: &mut dyn MemAccess<M>,
    (vmo, first): (kcore::aspace::VmoRef, u64),
    count: u64,
    (src, sfirst): (kcore::aspace::VmoRef, u64),
) -> Result<(), Status> {
    let d = mem.fam(vmo).vmos.supply_side(vmo.id, first, count);
    let f = mem.fam(src);
    let s = f.vmos.supply_side(src.id, sfirst, count);
    let src_job = f.vmos.job_of(src.id).ok_or(Status::BadHandle)?;
    // (the stranger check, a bounded look: a refusal when its budget ends, nothing changed, KW1)
    crate::proc::stranger_verdict(procs, &mut *f.vmos, src, (sfirst, count), (src_job, false))?;
    if let Err(e) = kcore::aspace::supply_judge(d, first, s, sfirst, count) {
        // (NR2: a side a range call or a walk holds: the call waits for that hold to end, lending the holder its priority, and is made again; the
        // destination's side first, as the judge reads them. The posting is a hold of the family of its own, and posts even if the hold ended between: the join then answers at once and the call is made again, `post_for_call`)
        if e == VmoError::Busy {
            if d.is_some_and(|d| d.held) {
                mem.fam(vmo).vmos.post_for_call(vmo.id);
            } else {
                mem.fam(src).vmos.post_for_call(src.id);
            }
        }
        return Err(map_vmo_error(e));
    }
    supply_code_mark(mem, vmo, (src, src_job))
}

/// A supply is a write into the pager's VMO of bytes the source holds (T384, the code-creation policy): when the source is charged to a job under
/// `abi::deny::MAKE_EXEC`, or was itself written under it (`Vmos::code_written`), the destination is claimed as a `vmo_write` claims it: ACCESS_DENIED while it
/// has an executable mapping, else marked written for good, so that a job under the policy never maps it executable. The mark is made before the frames move and
/// stays if the supply fails after: it only ever refuses more. A frame of its own (KT13).
#[inline(never)]
fn supply_code_mark<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
    (src, src_job): (kcore::aspace::VmoRef, JobId),
) -> Result<(), Status> {
    let covered = !mem.ledger().at(|j| j.may_make_exec(src_job));
    if !covered && !mem.fam(src).vmos.code_written(src.id) {
        return Ok(());
    }
    if mem.fam(vmo).vmos.claim_code_write(vmo.id) {
        Ok(())
    } else {
        Err(Status::AccessDenied)
    }
}

/// The key space (0 for a page's wait, `GRANT_KEY` for a grant's) and the range of `pager_fail`'s kind word `a[5]` (STR2): 0 or READ, or GRANT. A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::type_complexity)]
fn fail_range<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<(PagerRef, kcore::aspace::VmoRef, u64, u64), Status> {
    // (the handles first, whatever the kind: the documented order)
    range_handles(caller, a)?;
    match a[5] {
        0 | abi::pager::READ => range(caller, mem, a),
        abi::pager::GRANT => grant_range(caller, mem, a),
        _ => Err(Status::InvalidArgs),
    }
}

/// `pager_fail(pager, vmo, offset, length, status)`'s checks (in the caller's section of handles): the waits it ends. The caller ends them with no section
/// open (`end_waits`): the threads waiting for those pages fail with `status` (a faulting thread takes a PAGER exception, a kernel copy returns it).
pub fn pager_fail_check<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
) -> Result<Ending, Status> {
    // (STR2: the sixth word is the kind of wait the failure ends: a page's (0, or READ) or a grant's, whose key is the page plus `GRANT_KEY`)
    let (pager, vmo, first, count) = fail_range(caller, mem, &a)?;
    let base = if a[5] == abi::pager::GRANT {
        GRANT_KEY
    } else {
        0
    };
    // (a failure the reader can act on: not OK, and not one of the codes that mean "try again" or "stopped by the caller")
    let status = i32::try_from(a[4] as i64)
        .ok()
        .and_then(Status::from_code)
        .filter(|s| !matches!(s, Status::Ok | Status::ShouldWait | Status::Interrupted))
        .ok_or(Status::InvalidArgs)?;
    Ok(Ending {
        obj: pager.obj,
        vmo,
        first: base.saturating_add(first),
        end: base.saturating_add(first).saturating_add(count),
        result: kcore::pager::encode(Err(status)),
        // (STR10, B3: the server's own budget refuses a stream write, which is told to ask later; a fault cannot be told, and stays)
        calls_only: base != 0 && status == Status::Budget,
    })
}

/// `pager_fail` in one go (the host tests): the checks, then the waits ended.
pub fn pager_fail<M: PhysMem, E: Env + ?Sized>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    env: &mut E,
    me: u64,
    a: [u64; 6],
) -> Result<(), Status> {
    let e = pager_fail_check(Caller::of(us, me)?, mem, a)?;
    mem.end();
    end_waits(env, &e);
    flush_after_fail(env, mem, &e);
    Ok(())
}

/// After a refusal that ended only the calls of a key (`Ending::calls_only`), the faults that stayed have their page asked for again: the request is unsent, and is written to the pager's channel
/// now, as a wait's own flush does (nobody else is coming to write it). With no lock held, after `end_waits`. Nothing for any other refusal.
pub fn flush_after_fail<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    e: &Ending,
) {
    if e.calls_only {
        pager_flush(env, mem, e.obj);
        mem.end();
    }
}

/// The last handle to a pager was closed (`p` is the destroyed object's body, the caller's: no lock reaches it any more): it is dead (`alive` false
/// first, P15), every wait for its pages fails (`PEER_CLOSED`), a swap area's I/O is undone and its slot of the areas' table freed, the pager leaves its
/// job's list (and its use of the job goes), and the kernel's end of its channel is closed. Nothing is looked up to find the end, and nothing is allocated
/// (KT9). With no lock held.
pub fn pager_destroyed<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    p: &mut ipc::PagerObj,
) {
    // (a section the caller left open ends first: the kernel's table and the end's object come before the family in the order)
    mem.end();
    p.alive = false;
    let result = kcore::pager::encode(Err(Status::PeerClosed));
    while end_dead_batch(env, &mut p.waiters, result) == BATCH {}
    let had_area = if let Some(area) = p.area.take() {
        swap_died(mem, *area);
        true
    } else {
        false
    };
    if let Some(own) = p.own {
        let job = p.job;
        env.jobs().at(|j| {
            j.pager_remove(job, own);
            j.release(job);
        });
    }
    env.close_kernel_end(
        p.end,
        p.job,
        p.close.take().map(FBox::into_inner).unwrap_or_default(),
    );
    settle(env, mem, had_area);
}

/// One batch of a dead pager's waits ended with `result` (the lock of the pager held by the caller's own: its body), the threads woken and the requests' steps run after it; how many
/// ended (`BATCH`: there may be more). A frame of its own (KT13).
#[inline(never)]
fn end_dead_batch<E: Env + ?Sized>(env: &mut E, waiters: &mut PagerIndex, result: u32) -> usize {
    let mut out = [Woken::default(); BATCH];
    let mut n = 0usize;
    env.list(waiters, &mut |w| {
        n = kcore::pager::end_all(w, result, &mut out)
    });
    if let Some(t) = out.get(..n).filter(|t| !t.is_empty()) {
        wake_ended(env, t);
    }
    n
}

/// A thread needs `need` (a page of a pager's VMO, a page out on swap, or room): the pager object it waits on, with no table from number to object. For
/// a page of a pager's VMO the VMO's record names it (read in a section of its family, ended before the pager's lock is taken); a page out on swap and a
/// room wait name the area by number, found in the areas' table. `None`: no pager to wait on (the area is gone).
pub fn need_object<M: PhysMem>(mem: &mut dyn MemAccess<M>, need: &PagerNeed) -> Option<ObjId> {
    if need.vmo != kcore::swap::ROOM_VMO {
        let tag = mem.fam(need.vmo).vmos.pager_of(need.vmo.id);
        mem.end();
        if let Some((p, _, obj)) = tag {
            if p == u64::from(need.pager) {
                return obj;
            }
        }
    }
    kcore::swap::area_obj(u64::from(need.pager))
}

/// What `pager_wait_begin` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Begin {
    /// The node is linked: the thread waits (and its request, if it carries one, is flushed).
    Linked,
    /// The page is there (or its VMO is gone): nothing to wait for; the access is tried again.
    Present,
    /// The access fails with this status (the pager is dead, a room wait with nothing in flight, a page no pager can supply).
    Failed(Status),
    /// A read request that was closed before it could register (AVR2, AR1): it was not linked, and its stepper frees it.
    Closed,
}

/// A thread is about to wait for `need` with its record `node` (on its stack): **in one hold of the pager's `OBJ`** (P7), the pager's life (`alive`),
/// the page's presence in its family (`still_needed`, `swap_still_needed`, under its `VMO`, which comes after `OBJ`; a room wait's check of the writes in
/// flight, P17) and the link (once per page: the first waiter of a page carries its request). The family's section ends inside the hold. The caller
/// flushes (`pager_flush`) after a `Linked`.
pub fn pager_wait_begin<M: PhysMem, E: Env + ?Sized>(
    env: &E,
    mem: &mut dyn MemAccess<M>,
    node: &WaitNode,
    need: PagerNeed,
    obj: ObjId,
) -> Begin {
    let r = ipc::with_pager(env.reg(), obj, |p| {
        if !p.alive || p.id != u64::from(need.pager) {
            return Begin::Failed(Status::PeerClosed);
        }
        let b = begin_look(mem, p, need);
        mem.end();
        if b == Begin::Linked {
            // (AVR2, AR1: a read request registers in this hold, the one that looked at the page; a request that was closed is not linked at all)
            if node.req() != 0 && !node.state_word().register() {
                return Begin::Closed;
            }
            env.list(&mut p.waiters, &mut |w| {
                let _ = kcore::pager::link(w, WaitIndex::id_of(node));
            });
            // (F3: a waiter that joins a starved area lifts its mark to its priority)
            if let Some(a) = p.area.as_deref() {
                kcore::swap::starved_raise(a.slot, node.prio());
            }
        }
        b
    });
    r.unwrap_or(Begin::Failed(Status::PeerClosed))
}

/// `pager_wait_begin`'s look, under the pager's `OBJ` (the family's section opened under it): `Linked` when the thread is to link and wait.
fn begin_look<M: PhysMem>(mem: &mut dyn MemAccess<M>, p: &ipc::PagerObj, need: PagerNeed) -> Begin {
    // (T324: a wait for room, or for a page that is out on swap: the area's own checks)
    if need.vmo == kcore::swap::ROOM_VMO {
        // (P17: the check and the link are one hold of the area's lock; a write's answer ends the room waits under it)
        if p.area.is_none() {
            return Begin::Failed(Status::PeerClosed);
        }
        if kcore::swap::writes_all() == 0 {
            return Begin::Failed(Status::NoMemory);
        }
        return Begin::Linked;
    }
    if p.area.is_some() {
        if mem.fam(need.vmo).vmos.swap_still_needed(need).is_none() {
            if mem.fam(need.vmo).vmos.still_needed(need) {
                // (a page of a pager's VMO whose pager is a swap area: the area supplies swap pages only)
                return Begin::Failed(Status::BadState);
            }
            return Begin::Present;
        }
        return Begin::Linked;
    }
    if mem.fam(need.vmo).vmos.swap_still_needed(need).is_some() {
        // (a page out on an area that is gone: its pager died and the area was removed with its last slot's pages still here)
        return Begin::Failed(Status::PeerClosed);
    }
    // (negative control `fault-aread-no-relook`: the look at the page under the family's lock is skipped: a page supplied since the step found it missing is waited for, a lost wake)
    if !cfg!(feature = "fault-aread-no-relook") && !mem.fam(need.vmo).vmos.still_needed(need) {
        // (a page supplied since the call found it missing, or a VMO that is gone, is nothing to wait for)
        return Begin::Present;
    }
    Begin::Linked
}

/// What the waiter's leave found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leave {
    /// The wait ended with this outcome (the node was unlinked by its ender).
    Ended(Outcome),
    /// The node was taken off the list by its owner: the wait is abandoned (killed or interrupted); a request it carried passed to the next waiter of its
    /// page.
    Cancelled,
    /// The pager's object is gone (its body is on its way to its destruction, which ends every node it holds): the waiter waits for its result, and must
    /// not let its frame go before (its node may still be linked in that body).
    Gone,
}

/// The waiter leaves (its result came, or it gives up), under the pager's `OBJ`: an ended node is the waiter's own; a linked one is cancelled.
pub fn pager_wait_leave<E: Env + ?Sized>(env: &E, obj: ObjId, node: &WaitNode) -> Leave {
    if let Some(o) = node.result() {
        return Leave::Ended(o);
    }
    let r = ipc::with_pager(env.reg(), obj, |p| {
        // (looked at again under the lock: an ender that came first unlinked the node and stored its result in its hold)
        if let Some(o) = node.result() {
            return Leave::Ended(o);
        }
        // (not on the index, and no result: never linked; not reached by the kernel, which leaves only after a link)
        env.list(&mut p.waiters, &mut |w| {
            let _ = w.remove_own(node);
        });
        Leave::Cancelled
    });
    match r {
        Some(l) => l,
        None => match node.result() {
            Some(o) => Leave::Ended(o),
            None if node.is_linked() => Leave::Gone,
            None => Leave::Gone,
        },
    }
}

/// Has the peer of kernel channel end `end` closed (one take of the end's `OBJ`)? An end that is gone counts as closed.
pub fn channel_closed(reg: &Registry<KObj>, end: ObjId) -> bool {
    ipc::channel_end_closed(reg, end)
}

/// What a flush's step under the pager's lock found to do with no lock held.
enum FlushStep {
    /// Nothing (more) to write.
    Done,
    /// Write `msg` on `end`; then `claim_done` of a pager's request for `key` (`area_idx` `None`) or of an area's window page.
    Write {
        end: ObjId,
        msg: [u8; abi::pager::REQUEST_BYTES],
        key: (kcore::aspace::VmoRef, u64),
        area_idx: Option<(usize, u64)>,
    },
    /// Go round (a request dropped, a read begun).
    Again,
    /// The oldest waiter's read found no frame (AVR6): its area is marked starved, and `writes` write-outs were in flight at the mark's entry.
    Starved {
        vmo: kcore::aspace::VmoRef,
        page: u64,
        writes: u64,
    },
    /// End the waits for page `page` of `vmo` with `result` (a page of a swap area's that is no longer out on swap), then go round.
    EndPage {
        vmo: kcore::aspace::VmoRef,
        page: u64,
        result: u32,
    },
}

/// The most steps one flush takes (each writes a request, begins a read or drops a request: bounded by the waiters and the window).
const FLUSH_STEPS: usize = 4096;

/// Write the requests of pager `obj` that have not been written (P6): **under the pager's `OBJ`** the oldest unsent request is claimed (sending) and
/// copied; **with no lock held** it is written on the channel's end by its object (`Env::write`); **under the lock again** the claim is given back, the
/// request written, or unsent again (the channel is full, or the pager's job has no room: the next flush tries again, and the flush stops here). A
/// flusher that finds a claim held stops: the holder writes them in order. A swap area's flush writes its window's requests the same way, and begins the
/// reads its waiters asked for. A write that finds the peer closed is the pager's death (`pager_died`); one refused for any other reason but a full queue ends that page's waiters with its status.
pub fn pager_flush<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    obj: ObjId,
) {
    pager_flush_as(env, mem, obj, Finder::Flush);
}

/// [`pager_flush`] run by `finder` (AVR6): a swap read of the area that finds no frame is the starved state, which the finder carries as its kind says (`Finder`).
pub fn pager_flush_as<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    obj: ObjId,
    finder: Finder,
) {
    let mut ended = false;
    flush_inner(env, mem, obj, finder, &mut ended);
    // (F4: the writes this flush undid, a refused request or a death, are looked after **here**, by the outermost flush, once: no flush calls a flush for them)
    settle(env, mem, ended);
}

/// What an undone write leaves to do (AVR6, F4), by the **outermost** entry that saw one, iteratively: the room waits look again (`wake_room`: the writes in flight
/// went down, a slot or a frame may be there) and every area marked starved is flushed (the count of writes in flight went down **before** the marks are
/// loaded, `kcore::starved`). A flush here can undo another write (a refused request, a death): it sets `ended` and the loop goes round. It ends: each round
/// that had `ended` set undid at least one write I/O off an area's table, a flush stages none, and the table is finite. No lock held.
pub fn settle<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    mut ended: bool,
) {
    // (negative control `fault-settle-skip`: an undone write leaves nobody to look again)
    while ended && !cfg!(feature = "fault-settle-skip") {
        ended = false;
        crate::swap::wake_room(env);
        let set = kcore::swap::starved_set();
        for i in 0..kcore::swap::AREAS {
            if set.checked_shr(i as u32).unwrap_or(0) & 1 == 0 {
                continue;
            }
            if let Some((_, obj)) = kcore::swap::area_at(i) {
                flush_inner(env, mem, obj, Finder::Flush, &mut ended);
            }
        }
    }
}

/// The flush's loop (`pager_flush_as` without its settling): `ended` is set when a write was undone.
fn flush_inner<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    obj: ObjId,
    finder: Finder,
    ended: &mut bool,
) {
    let mut refusals = kcore::pager::Refusals::new();
    let mut starve = Starve::default();
    let mut steps = 0usize;
    // (a step that ends a page's waiters NO_MEMORY costs no step: each ends at least one waiter, so the loop is bounded by the waiters, not by `FLUSH_STEPS`)
    loop {
        // (F7: a flush with more steps than the budget is not stopped, with unsent waiters and no event: it takes a preemption point and goes on. It is bounded by its
        // work: every `Go` wrote a request, begun a read or ended a page, a refusal is retried once per flush, a starved entry once per page)
        if steps >= FLUSH_STEPS {
            // (negative control `fault-flush-steps-return`: the flush stops silently at the budget, with waiters unsent and no event to come)
            if cfg!(feature = "fault-flush-steps-return") {
                return;
            }
            env.between();
            steps = 0;
        }
        steps = steps.saturating_add(1);
        match flush_once(env, mem, obj, finder, ended) {
            // (a step that made progress, a read begun or a request written, ends the entry's look: the next read that finds no frame has its own one more try)
            Step::Go => {
                starve.entry.began();
                refusals.progress();
            }
            Step::Stop => return,
            // (the channel is full: **the mark is stored, then the write is tried once more** (AVR1, no lost wake): a reader that took its message before the
            // mark was stored is seen by this second try, one that takes it after sees the mark and flushes. Nothing waits and nothing is tried a third time)
            // A flusher turned away while this one held the claim (`again`) was a reader's, which made room and found the claim held: this one tries again
            // for it. (Each retry is for an event, a read or a begin that was turned away: not a poll.)
            Step::Refused(again) => {
                if !refusals.refused(again) {
                    return;
                }
                mark_user_end(env, obj);
            }
            Step::Starved { vmo, page, writes } => {
                match starved_entry(env, mem, obj, (finder, &mut starve), (vmo, page, writes)) {
                    Entry::Stop => return,
                    // (the page's waiters were ended NO_MEMORY, which costs no step: the next page has its own one more try)
                    Entry::Ended => {
                        starve.entry.began();
                        steps = steps.saturating_sub(1)
                    }
                    Entry::Go => {}
                }
            }
        }
    }
}

/// What a starved entry decided for the flush (`starved_entry`).
enum Entry {
    /// The flush stops: an answer (S4) or the memory worker's unit (S5, a flush that is nobody's) goes on from here.
    Stop,
    /// Go round again (a frame to try for, or the decision no longer held).
    Go,
    /// The page's waiters were ended NO_MEMORY (S5).
    Ended,
}

/// What a flush remembers of the starved state across its steps (`kcore::starved::Entry`), and how many pages it ended NO_MEMORY (a preemption point
/// between batches of them).
#[derive(Default)]
struct Starve {
    entry: kcore::starved::Entry,
    ended: usize,
}

/// A swap read found no frame (AVR6; the table's S4 and S5, KERNEL-V1-SPEC 4.7 as amended 2026-12-16): the area's mark was set and the writes in flight counted
/// (`writes`, `kcore::swap::starve`) in the hold that found it. The rule is `kcore::starved::Entry`'s (the models run it too):
///
/// * **`writes` nonzero** (S4): a write is in flight, and its answer, which lowers the count and **then** loads the marks, flushes this area. Stop.
/// * **zero**: the thread beginning its own wait writes pages out itself (one pass: its frames are the ones it asks for, and its priority is the pass's), a
///   flush that is no waiter's queues the memory worker's unit (which does the same, lifted to the best starved waiter's priority). Whatever the pass queued is in
///   the count now: nonzero is S4.
/// * **still zero**: a write answered before the count was loaded freed its frame **before** the count went down (`kcore::starved::write_ended`), so one more try
///   for a frame is made (`Go`); a read that finds none again with nothing in flight (S5) is **ended NO_MEMORY at once**: the machine is out of memory now
///   (CONCURRENCY rule 4). Every waiter of the page leaves; nothing stays registered.
///
/// A frame of its own (KT13).
#[inline(never)]
fn starved_entry<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    obj: ObjId,
    (finder, st): (Finder, &mut Starve),
    (vmo, page, writes): (kcore::aspace::VmoRef, u64, u64),
) -> Entry {
    use kcore::starved::Next;
    let who = match finder {
        Finder::Waiter { .. } => kcore::starved::Who::Waiter,
        Finder::Flush => kcore::starved::Who::Flush,
        Finder::Worker => kcore::starved::Who::Worker,
    };
    let mut next = st.entry.decide(who, writes, (vmo.uid, page));
    loop {
        match next {
            Next::Stop => return Entry::Stop,
            Next::Retry => return Entry::Go,
            Next::QueueUnit => {
                // (nobody to write pages out but the unit: the answer that frees a frame is its pass's to cause)
                env.starved_unit(kcore::swap::starved_best().unwrap_or(0));
                return Entry::Stop;
            }
            Next::Pass => {
                let in_call = matches!(finder, Finder::Waiter { in_call: true, .. });
                env.swap_pass(in_call);
                // (the pass's family sections are its own; none of ours is open across it)
                mem.end();
                next = st.entry.after_pass(kcore::swap::writes_all());
            }
            Next::NoMemory => break,
        }
    }
    // (F5: the decision and the end are one hold: a read another flusher began, a page no longer out on swap or a write begun meanwhile makes this entry stale, and
    // the flush goes round to decide again. Nobody is told NO_MEMORY for a page that has an event)
    env.race_point();
    if !end_starved(env, mem, obj, (vmo, page)) {
        return Entry::Go;
    }
    kcore::starved::S5_ENDS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    // (X7: a preemption point between batches of ended pages, no lock held)
    st.ended = st.ended.saturating_add(1);
    if st.ended % BATCH == 0 {
        env.between();
    }
    Entry::Ended
}

/// S5's end (F5): the waiters of `page` are ended NO_MEMORY **in the hold that looks again** at what the decision rested on (`false`: it no longer holds: nobody was ended in the hold that found it stale, the batches before it were): the area is alive, no read of the page is begun, the page is still out on swap at its slot (the family `VMO` under the pager's `OBJ`), and no write is in
/// flight. A frame of its own (KT13).
#[inline(never)]
fn end_starved<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    obj: ObjId,
    (vmo, page): (kcore::aspace::VmoRef, u64),
) -> bool {
    let result = kcore::pager::encode(Err(Status::NoMemory));
    loop {
        let mut out = [Woken::default(); BATCH];
        let mut n = 0usize;
        let mut stale = false;
        {
            let env_r: &E = env;
            let _ = ipc::with_pager(env_r.reg(), obj, |p| {
                // (every hold looks again, not the first only: a batch is a hold, and the area may change between two)
                if !cfg!(feature = "fault-s5-no-recheck") {
                    let need = PagerNeed {
                        pager: u32::try_from(p.id).unwrap_or(0),
                        vmo,
                        page,
                        pages: 1,
                    };
                    let begun = p
                        .area
                        .as_deref()
                        .is_none_or(|a| a.find_read(vmo, page).is_some());
                    stale = !p.alive
                        || begun
                        || kcore::swap::writes_all() != 0
                        || mem.fam(vmo).vmos.swap_still_needed(need).is_none()
                        // (a frame freed by something that is not a write's answer: the read is tried again, not ended; the allocator is the oracle, not its free count, which
                        // counts frames a reserve keeps from this class)
                        || frame_free_now(mem, vmo);
                    mem.end();
                    if stale {
                        return;
                    }
                }
                env_r.list(&mut p.waiters, &mut |w| {
                    n = kcore::pager::end_pages(
                        w,
                        (vmo.uid, page, page.saturating_add(1)),
                        result,
                        &mut out,
                    )
                });
            });
        }
        if stale {
            return false;
        }
        if let Some(t) = out.get(..n).filter(|t| !t.is_empty()) {
            wake_ended(env, t);
        }
        if n < BATCH {
            return true;
        }
        // (a point between two batches where another flusher could run: the host's tests put one there; and a preemption point, no lock held: a page with many waiters is many batches)
        env.race_point();
        env.between();
    }
}

/// Is a frame to be had now? One is taken and given back (the allocation the read itself makes, in the family of `vmo`). A frame of its own (KT13).
#[inline(never)]
fn frame_free_now<M: PhysMem>(mem: &mut dyn MemAccess<M>, vmo: kcore::aspace::VmoRef) -> bool {
    // (the same refusal the read made: a test's knob withholds the frame from the read whatever the machine has)
    if kcore::swap::frames_withheld() {
        return false;
    }
    let s = mem.fam(vmo);
    match s.mm.db.alloc() {
        Some(f) => {
            let _ = s.mm.db.dec(f);
            true
        }
        None => false,
    }
}

/// What one step of a flush found.
enum Step {
    /// Go round again.
    Go,
    /// Nothing (more) to write, or the pager is dead.
    Stop,
    /// The channel refused the write (full): the request is unsent again. Whether a flusher was turned away while it was held (it looks again once).
    Refused(bool),
    /// A read found no frame (AVR6): the page, and the writes in flight when its area was marked.
    Starved {
        vmo: kcore::aspace::VmoRef,
        page: u64,
        writes: u64,
    },
}

/// The flush mark on the user end of pager `obj`'s request channel, **under the pager's `OBJ`** and only while the pager has a request unsent: the read that
/// takes the next message from that end flushes the pager (`pager_flush_marked`). A frame of its own (KT13).
#[inline(never)]
fn mark_user_end<E: Env + ?Sized>(env: &E, obj: ObjId) {
    let _ = ipc::with_pager(env.reg(), obj, |p| {
        let mut unsent = p.area.as_deref().is_some_and(|a| a.has_unsent());
        env.list(&mut p.waiters, &mut |l| {
            unsent |= kcore::pager::has_unsent(l)
        });
        if p.alive && unsent {
            env.reg().shared().flush_mark_set(p.user_end, obj.index());
        }
    });
}

/// A read made room in a pager's request channel (the mark `pager` = its slot plus one, taken by the read, `Answer::take_flush`): the requests that were refused
/// for want of room are written, first come first, with **no lock held** and in the reader's own context (the pager's own thread). At most the room the read
/// made and one refusal: `capped(EXC_QUEUE_MSGS)`.
pub fn pager_flush_marked<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    mark: u32,
) {
    let Some(obj) = mark
        .checked_sub(1)
        .and_then(|i| env.reg().shared().live_at(i))
    else {
        return;
    };
    pager_flush(env, mem, obj);
}

/// One step of `pager_flush`: the claim, the write and the claim given back. A frame of its own (KT13).
#[inline(never)]
fn flush_once<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    obj: ObjId,
    finder: Finder,
    ended: &mut bool,
) -> Step {
    let step = {
        let env_r: &E = env;
        ipc::with_pager(env_r.reg(), obj, |p| {
            flush_step(env_r, mem, p, finder.prio())
        })
    };
    mem.end();
    let Some(step) = step else { return Step::Stop };
    match step {
        FlushStep::Done => Step::Stop,
        FlushStep::Again => Step::Go,
        FlushStep::Starved { vmo, page, writes } => Step::Starved { vmo, page, writes },
        FlushStep::EndPage { vmo, page, result } => {
            end_matching(
                env,
                obj,
                Sel::Pages(vmo.uid, page, page.saturating_add(1)),
                (result, false),
            );
            Step::Go
        }
        FlushStep::Write {
            end,
            msg,
            key,
            area_idx,
        } => flush_write(env, mem, obj, (end, &msg), (key, area_idx), ended),
    }
}

/// Whether a write's refusal is one no read will clear (neither a full queue nor a closed peer).
fn refused_for_good(w: &Result<(), Status>) -> bool {
    matches!(w, Err(s) if !matches!(s, Status::PeerClosed | Status::BadHandle | Status::ShouldWait))
}

/// `flush_once`'s write of the request that was claimed, and the claim given back. A frame of its own (KT13).
#[inline(never)]
fn flush_write<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    obj: ObjId,
    (end, msg): (ObjId, &[u8]),
    (key, area_idx): ((kcore::aspace::VmoRef, u64), Option<(usize, u64)>),
    ended: &mut bool,
) -> Step {
    let w = env.write(end, msg);
    let code = match &w {
        Ok(()) => 0,
        Err(s) => s.code(),
    };
    // (F1: an area's request refused for a reason no read will clear is taken off the area **in the hold that gives the claim back**: a claim given back first
    // (`IO_UNSENT`) can be claimed and written by another flusher before the I/O is taken, and the pager's answer to that write would name an index the kernel freed.
    // Negative control `fault-area-refused-two-holds` gives the claim back first)
    if let Some((idx, seq)) = area_idx {
        if refused_for_good(&w) && !cfg!(feature = "fault-area-refused-two-holds") {
            area_refused(env, mem, obj, (key, idx, seq), code, ended);
            return Step::Go;
        }
    }
    let again = flush_claim_done(env, obj, (key, area_idx), (w.is_ok(), code));
    match w {
        Ok(()) => Step::Go,
        Err(Status::PeerClosed) | Err(Status::BadHandle) => {
            pager_died_in(env, mem, obj, ended);
            Step::Stop
        }
        // (the queue is full: `Env::write` refuses only for that, or for a closed peer, AVR1: a request is charged to the room the pager's channel kept)
        Err(Status::ShouldWait) => Step::Refused(again),
        // (a refusal that is neither is not a thing to wait out, since no read need follow it (CONCURRENCY): the page's waiters are told, the request is gone)
        Err(s) => {
            if let Some((idx, seq)) = area_idx {
                area_refused(env, mem, obj, (key, idx, seq), code, ended);
            } else {
                let (vmo, page) = key;
                end_matching(
                    env,
                    obj,
                    Sel::Pages(vmo.uid, page, page.saturating_add(1)),
                    (kcore::pager::encode(Err(s)), false),
                );
            }
            Step::Go
        }
    }
}

/// AVR6: a swap area's request the kernel's write refused for a reason no read of the channel clears (not full, not closed: the kernel's own staging was refused
/// memory, or the end is not a channel's), which with no tick would be a wait for nothing. The I/O is taken off the area and undone: a **read**'s waiters end
/// NO_MEMORY at once (the page stays out on swap, and the next touch asks again); a **write** goes back as a dead area's does (the page keeps its frame, the slot
/// is freed), and what waited for its answer looks again (the room waits, the starved reads). A frame of its own (KT13).
#[inline(never)]
fn area_refused<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    obj: ObjId,
    (key, idx, seq): ((kcore::aspace::VmoRef, u64), usize, u64),
    code: i32,
    ended: &mut bool,
) {
    env.race_point();
    // (one hold: the claim is not given back first, so nobody else can claim and write the I/O before it is taken off the area (F1))
    let io = ipc::with_pager(env.reg(), obj, |p| {
        p.waiters.last_write = code;
        p.area
            .as_deref_mut()
            .and_then(|a| a.abandon(idx, seq, !cfg!(feature = "fault-area-refused-two-holds")))
    })
    .flatten();
    let Some(io) = io else { return };
    kcore::swap::undo(mem, &io);
    mem.end();
    match io.kind {
        kcore::swap::Kind::Read => {
            let (vmo, page) = key;
            end_matching(
                env,
                obj,
                Sel::Pages(vmo.uid, page, page.saturating_add(1)),
                (kcore::pager::encode(Err(Status::NoMemory)), false),
            );
        }
        // (the room waits and the starved areas look again, once, by the outermost flush: `settle`)
        kcore::swap::Kind::Write => *ended = true,
    }
}

/// `pager_flush`'s claim given back under the pager's `OBJ`: written or unsent again (a pager's request by its page, an area's by its I/O's number). A
/// frame of its own (KT13).
#[inline(never)]
fn flush_claim_done<E: Env + ?Sized>(
    env: &E,
    obj: ObjId,
    (key, area_idx): ((kcore::aspace::VmoRef, u64), Option<(usize, u64)>),
    (written, code): (bool, i32),
) -> bool {
    ipc::with_pager(env.reg(), obj, |p| match area_idx {
        Some((idx, seq)) => {
            p.waiters.last_write = code;
            p.area
                .as_deref_mut()
                .is_some_and(|a| a.claim_done(idx, seq, written))
        }
        None => {
            p.waiters.last_write = code;
            let mut again = false;
            env.list(&mut p.waiters, &mut |l| {
                again = kcore::pager::claim_done(l, key, written)
            });
            again
        }
    })
    .unwrap_or(false)
}

/// One step of `pager_flush` under the pager's `OBJ` (the family's sections it opens end before the lock does: the caller ends them).
fn flush_step<M: PhysMem, E: Env + ?Sized>(
    env: &E,
    mem: &mut dyn MemAccess<M>,
    p: &mut ipc::PagerObj,
    prio: u8,
) -> FlushStep {
    if !p.alive {
        return FlushStep::Done;
    }
    if p.area.is_some() {
        return area_flush_step(env, mem, p, prio);
    }
    let mut claimed = None;
    let mut run = 1u32;
    let mut fault = false;
    env.list(&mut p.waiters, &mut |w| {
        claimed = kcore::pager::claim(w);
        run = kcore::pager::sending_run(w);
        fault = kcore::pager::sending_fault(w);
    });
    let Some((vmo, page)) = claimed else {
        return FlushStep::Done;
    };
    if page >= GRANT_KEY {
        return grant_step(env, mem, p, (vmo, page), (run, fault));
    }
    read_step(env, mem, p, (vmo, page), run)
}

/// The step of `flush_step` for a claimed request for a page's contents. A frame of its own (KT13).
#[inline(never)]
fn read_step<M: PhysMem, E: Env + ?Sized>(
    env: &E,
    mem: &mut dyn MemAccess<M>,
    p: &mut ipc::PagerObj,
    (vmo, page): (kcore::aspace::VmoRef, u64),
    run: u32,
) -> FlushStep {
    let Some((_, key, _)) = mem.fam(vmo).vmos.pager_of(vmo.id) else {
        // (its VMO is gone: nobody can need the page; the request is dropped as if written)
        env.list(&mut p.waiters, &mut |w| {
            let _ = kcore::pager::claim_done(w, (vmo, page), true);
        });
        return FlushStep::Again;
    };
    // (NR1: the run the call needs, in one request: as far as the VMO goes, and for a file VMO as far as its last page that holds content, STR3)
    let room = mem
        .fam(vmo)
        .vmos
        .file_end_pages(vmo.id)
        .unwrap_or(0)
        .saturating_sub(page)
        .max(1);
    let len = u64::from(run).min(room).saturating_mul(4096);
    let msg = request_bytes([key, page.saturating_mul(4096), len, abi::pager::READ, 0]);
    FlushStep::Write {
        end: p.end_obj,
        msg,
        key: (vmo, page),
        area_idx: None,
    }
}

/// The step of `flush_step` for a claimed grant request (STR2): `page` is the key's page (`GRANT_KEY` plus the first page past the limit) and `run` the pages the waiter needs from there to the
/// end of its whole write. The message is `(key, byte offset, byte length, GRANT, who)`, `who` 1 when a fault made the request (a mapped store, or a kernel copy into a mapped page: STR26, item 5) and 0 when a stream write did, the length **not** clamped to the VMO's pages (a grant is for growth). A VMO that is gone, or
/// that names no pager any more, needs nothing: the request is dropped as if written. A frame of its own (KT13).
#[inline(never)]
fn grant_step<M: PhysMem, E: Env + ?Sized>(
    env: &E,
    mem: &mut dyn MemAccess<M>,
    p: &mut ipc::PagerObj,
    (vmo, page): (kcore::aspace::VmoRef, u64),
    (run, fault): (u32, bool),
) -> FlushStep {
    let Some((_, key, _)) = mem.fam(vmo).vmos.granter_of(vmo.id) else {
        env.list(&mut p.waiters, &mut |w| {
            let _ = kcore::pager::claim_done(w, (vmo, page), true);
        });
        return FlushStep::Again;
    };
    let msg = request_bytes([
        key,
        page.saturating_sub(GRANT_KEY).saturating_mul(4096),
        u64::from(run).saturating_mul(4096),
        abi::pager::GRANT,
        if fault { abi::pager::BY_FAULT } else { 0 },
    ]);
    FlushStep::Write {
        end: p.end_obj,
        msg,
        key: (vmo, page),
        area_idx: None,
    }
}

/// A swap area's step of `pager_flush` (T324), under its pager's `OBJ`: the oldest window request not written is claimed for the write (lowest window page
/// first); with none, the oldest waiter's read is begun (`area_read_step`). `Done` when nothing can go on.
fn area_flush_step<M: PhysMem, E: Env + ?Sized>(
    env: &E,
    mem: &mut dyn MemAccess<M>,
    p: &mut ipc::PagerObj,
    prio: u8,
) -> FlushStep {
    let end = p.end_obj;
    let Some(area) = p.area.as_deref_mut() else {
        return FlushStep::Done;
    };
    if let Some(step) = area_write_step(area, end) {
        return step;
    }
    if area.unsent().is_some() {
        // (a claim is held by another flusher: it writes them in order)
        return FlushStep::Done;
    }
    area_read_step(env, mem, p, prio)
}

/// The area's oldest window request not written, claimed: the write to make. A frame of its own (KT13).
#[inline(never)]
fn area_write_step(area: &mut kcore::swap::Area, end: ObjId) -> Option<FlushStep> {
    let (idx, io) = area.claim()?;
    let kind = match io.kind {
        kcore::swap::Kind::Write => abi::swap::WRITE,
        kcore::swap::Kind::Read => abi::swap::READ,
    };
    let local = io.slot & ((1u64 << kcore::job::SWAP_AREA_SHIFT) - 1);
    Some(FlushStep::Write {
        end,
        msg: request_bytes([kind, idx as u64, local, 4096, 0]),
        key: (io.vmo, io.page),
        area_idx: Some((idx, io.seq)),
    })
}

/// The oldest waiter's read begun (`kcore::swap::in_begin`, under the page's family `VMO`: amendment (l)); a room wait's request dropped (it has nothing to
/// send: a write that completes ends it); a page no longer out on swap ends its waits; a read that finds no frame marks the area starved (AVR6, `Starved`), and
/// with no unsent waiter left the mark goes. A frame of its own (KT13).
#[inline(never)]
fn area_read_step<M: PhysMem, E: Env + ?Sized>(
    env: &E,
    mem: &mut dyn MemAccess<M>,
    p: &mut ipc::PagerObj,
    prio: u8,
) -> FlushStep {
    let mut claimed = None;
    let mut wprio = 0u8;
    let mut run = 1u32;
    env.list(&mut p.waiters, &mut |w| {
        claimed = kcore::pager::claim(w);
        run = kcore::pager::sending_run(w);
        // (the claimed waiter's, and the best of every waiter linked: the waiters linked before the area was marked are not seen by `starved_raise`)
        wprio = if cfg!(feature = "fault-starved-no-best") {
            kcore::pager::sending_prio(w)
        } else {
            kcore::pager::sending_prio(w).max(kcore::pager::best_prio(w))
        };
    });
    // (F3: the mark carries the priority of the waiter whose read found no frame, whoever finds it)
    let prio = if cfg!(feature = "fault-wait-prio-zero") {
        prio
    } else {
        prio.max(wprio)
    };
    let Some((vmo, page)) = claimed else {
        // (no waiter is unsent: nobody is starved here)
        if let Some(a) = p.area.as_deref() {
            kcore::swap::starved_clear(a.slot);
        }
        return FlushStep::Done;
    };
    let began = if vmo == kcore::swap::ROOM_VMO {
        Began::Done
    } else {
        read_begin(mem, p, vmo, page, prio)
    };
    let done = matches!(began, Began::Done | Began::Ended(_));
    // (T389: a call that needs a run of pages out on swap (a supply of a source) has the reads of the run begun with the first, as far as the window and the frames go)
    if matches!(began, Began::Done) && run > 1 && vmo != kcore::swap::ROOM_VMO {
        read_ahead(mem, p, (vmo, page), run);
    }
    env.list(&mut p.waiters, &mut |w| {
        let _ = kcore::pager::claim_done(w, (vmo, page), done);
    });
    match began {
        // (the waits of the page end after this hold, by the caller: they are woken with the lock let go)
        Began::Ended(result) => FlushStep::EndPage { vmo, page, result },
        Began::Done => FlushStep::Again,
        Began::NoWindow => FlushStep::Done,
        Began::NoFrame(writes) => FlushStep::Starved { vmo, page, writes },
    }
}

/// The most pages after the first that `read_ahead` looks at: a bounded look (KW1, CONCURRENCY rule on bounded sections: it runs under the area's `OBJ` and one family's `VMO`), one
/// less than the run a supply asks for (`kcore::vmofam::SWAP_READ_AHEAD`, the pages its destination lacks), each page O(1) work.
const READ_AHEAD_LOOK: u64 = kcore::vmofam::SWAP_READ_AHEAD - 1;
/// The frames the machine must have free for `read_ahead` to take one: the reads it begins are for pages no thread waits for (they sit in a marked source and cannot go to swap
/// again until the supply ends), so they are never taken from a machine that is short (a waiter's own read is: it is no read-ahead).
const READ_AHEAD_FRAME_FLOOR: usize = 32;

/// The reads of the pages after `page` of a run of `run` that a waiter needs (T389: `pager_supply`'s source, whose run is the pages its destination lacks), begun as `read_begin`
/// begins the first: the pages of `vmo` that are out on this area's slots and have no read in flight. It never takes more than half the window (the other half is for the reads
/// threads wait for, and for writes) nor a frame the machine has not `READ_AHEAD_FRAME_FLOOR` more of, and it stops at the first page that finds no window page, no frame or a
/// dead area (the waiter's own read has marked starvation if it must: these are not waited for, and the call asks for what is left when it goes on). At most `READ_AHEAD_LOOK`
/// pages are looked at. A frame of its own (KT13).
#[inline(never)]
fn read_ahead<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    p: &mut ipc::PagerObj,
    (vmo, page): (kcore::aspace::VmoRef, u64),
    run: u32,
) {
    let pager = u32::try_from(p.id).unwrap_or(0);
    let Some(area) = p.area.as_deref_mut() else {
        return;
    };
    let last = u64::from(run)
        .min(READ_AHEAD_LOOK.saturating_add(1))
        .saturating_sub(1);
    let share = (area.window_len() / 2).max(2);
    for k in 1..=last {
        if area.reads_in_flight() >= share || mem.mm().db.free_count() < READ_AHEAD_FRAME_FLOOR {
            return;
        }
        let need = PagerNeed {
            pager,
            vmo,
            page: page.saturating_add(k),
            pages: 1,
        };
        match kcore::swap::in_begin(mem, area, need) {
            kcore::swap::Fetch::Started(_)
            | kcore::swap::Fetch::Joined
            | kcore::swap::Fetch::Gone => {}
            kcore::swap::Fetch::Dead
            | kcore::swap::Fetch::NoWindow
            | kcore::swap::Fetch::NoFrame => return,
        }
    }
}

/// What `read_begin` did.
enum Began {
    /// The read began, was joined, or needs nothing: the request is done with.
    Done,
    /// The page's waits end with this result.
    Ended(u32),
    /// No window page is free (any answer on the area frees one).
    NoWindow,
    /// No frame: the area is marked starved, with this many writes in flight at the mark.
    NoFrame(u64),
}

/// `area_read_step`'s read of page `page` of `vmo` begun: what it did. A frame of its own (KT13).
#[inline(never)]
fn read_begin<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    p: &mut ipc::PagerObj,
    vmo: kcore::aspace::VmoRef,
    page: u64,
    prio: u8,
) -> Began {
    let need = PagerNeed {
        pager: u32::try_from(p.id).unwrap_or(0),
        vmo,
        page,
        pages: 1,
    };
    let Some(area) = p.area.as_deref_mut() else {
        return Began::Ended(kcore::pager::encode(Err(Status::PeerClosed)));
    };
    match kcore::swap::in_begin(mem, area, need) {
        kcore::swap::Fetch::Started(_) | kcore::swap::Fetch::Joined => Began::Done,
        kcore::swap::Fetch::Gone => {
            let r = if mem.fam(vmo).vmos.still_needed(need) {
                // (a page of a pager's VMO made over this pager, which is a swap area: nothing here can supply it)
                kcore::pager::encode(Err(Status::BadState))
            } else {
                // (the page is back, or its VMO went: the waiters look again)
                kcore::pager::encode(Ok(()))
            };
            Began::Ended(r)
        }
        kcore::swap::Fetch::Dead => Began::Ended(kcore::pager::encode(Err(Status::PeerClosed))),
        kcore::swap::Fetch::NoWindow => Began::NoWindow,
        // (the mark, **then** the count of the writes in flight: `kcore::starved`)
        kcore::swap::Fetch::NoFrame => Began::NoFrame(kcore::swap::starve(area.slot, prio)),
    }
}

/// A swap request's five words, or a pager's, as the bytes of the message (little-endian).
#[inline(never)]
fn request_bytes(words: [u64; 5]) -> [u8; abi::pager::REQUEST_BYTES] {
    let mut msg = [0u8; abi::pager::REQUEST_BYTES];
    for (i, w) in words.iter().enumerate() {
        let at = i.saturating_mul(8);
        if let Some(dst) = msg.get_mut(at..at.saturating_add(8)) {
            dst.copy_from_slice(&w.to_le_bytes());
        }
    }
    msg
}

/// Pager `obj` is dead (its request channel's reader went: a write met the closed peer, or the close of its user end's last reader listed it for its payer (`pagers_reap`)): **under
/// its `OBJ`, with its generation** (`with_pager` finds no other object), `alive` is cleared first (P15) and its swap area taken out; every wait for its
/// pages fails (`PEER_CLOSED`, a batch per hold, woken with the lock let go); a swap area's I/O is undone and its window unpinned (`swap_died`, its
/// window's family sections with no pager lock), and its slot of the areas' table freed. Idempotent: a second finder finds `alive` false and no waiter.
pub fn pager_died<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    obj: ObjId,
) {
    let mut ended = false;
    pager_died_in(env, mem, obj, &mut ended);
    settle(env, mem, ended);
}

/// `pager_died` without its settling (F4): `ended` is set when the area's I/O was undone.
#[inline(never)]
fn pager_died_in<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    obj: ObjId,
    ended: &mut bool,
) {
    // (negative control `fault-pager-died-end-first`: the waiters are ended before `alive` is cleared, so a wait that begins between is never ended)
    if cfg!(feature = "fault-pager-died-end-first") {
        end_matching(
            env,
            obj,
            Sel::All,
            (kcore::pager::encode(Err(Status::PeerClosed)), true),
        );
    }
    let area = ipc::with_pager(env.reg(), obj, |p| {
        p.alive = false;
        p.area.take()
    })
    .flatten();
    if !cfg!(feature = "fault-pager-died-end-first") {
        end_matching(
            env,
            obj,
            Sel::All,
            (kcore::pager::encode(Err(Status::PeerClosed)), true),
        );
    }
    if let Some(area) = area {
        swap_died(mem, *area);
        *ended = true;
    }
}

/// A swap area died (its pager died or was destroyed; the area is the caller's, out of the body): its slot of the areas' table is freed, its I/O undone,
/// its window unpinned and the commit limit lowered by its slots (`kcore::swap::die`); the room waits of every area look again (the writes it had in flight
/// will never be answered).
fn swap_died<M: PhysMem>(mem: &mut dyn MemAccess<M>, area: kcore::swap::Area) {
    kcore::swap::area_clear(area.slot);
    let _ = kcore::swap::die(mem, area);
    // (the section `die` opened ends here: OBJ comes before the family, the ledger's gate and `FRAME`)
    mem.end();
    // (the writes the area had in flight are undone, and the count that starved reads of other areas were waiting on has gone down: the room waits and the
    // starved areas look again, by the caller's `settle`)
}

/// The pagers listed under some job, up to `out.len()` after `cursor` (`kcore::job::Jobs::pager_next`: one job's lock at a time, let go before this
/// returns): the walk of the leak checks and of the diagnostics (AVR1: no death looks for a dead pager by this walk).
pub fn next_pagers(
    jobs: &mut dyn JobsAt,
    cursor: &mut kcore::job::PressureCursor,
    out: &mut [ObjId; 16],
) -> usize {
    jobs.at(|j| j.pager_next(cursor, out))
}

/// Carry out the deaths of the pagers whose request channel lost its reader (AVR1, OD417): the destruction that took the user end's last reader away listed the
/// pager (`Shared::pager_dead_note`, no lock, no allocation), and its payer calls this **after its section, with no lock held**. The list is taken at once
/// (`pager_dead_claim`, the caller's alone); each pager is looked at after its link was cleared (`pager_dead_next`), so a death that comes during the look lists it
/// again and the next call finds it; a pager that is gone or not dead is a look at nothing. The cost is the dead pagers' own waiters, whatever other pagers and
/// waiters exist: `sliced(waiters, BATCH)`. Whether any was listed.
pub fn pagers_reap<M: PhysMem, E: Env + ?Sized>(env: &mut E, mem: &mut dyn MemAccess<M>) -> bool {
    if !env.reg().shared().pager_dead_pending() {
        return false;
    }
    let mut cursor = env.reg().shared().pager_dead_claim();
    while let Some(o) = env.reg().shared().pager_dead_next(&mut cursor) {
        let end = ipc::with_pager(env.reg(), o, |p| p.alive.then_some(p.end_obj)).flatten();
        if let Some(end) = end {
            if channel_closed(env.reg(), end) {
                pager_died(env, mem, o);
            }
        }
        if cursor != 0 {
            env.between();
        }
    }
    true
}

/// The pagers' leftovers (a leak check, M47): `(waiters linked, live pager objects listed under their jobs)`, each counted under its pager's `OBJ`.
pub fn pager_leftovers<E: Env + ?Sized>(env: &mut E) -> (usize, usize) {
    let mut cursor = kcore::job::PressureCursor::start();
    let (mut waits, mut pagers) = (0usize, 0usize);
    loop {
        let mut batch = [NO_OBJ; 16];
        let n = next_pagers(env.jobs(), &mut cursor, &mut batch);
        if n == 0 && cursor.ended() {
            return (waits, pagers);
        }
        for &o in batch.iter().take(n) {
            if let Some(w) = ipc::with_pager(env.reg(), o, |p| {
                let mut c = 0usize;
                env.list(&mut p.waiters, &mut |l| c = kcore::pager::count(l));
                c
            }) {
                waits = waits.saturating_add(w);
                pagers = pagers.saturating_add(1);
            }
        }
    }
}

/// Every live pager's waits, as text (a stall report: `tid:vmo/page=req` for up to 8 linked waiters of each), from the jobs' lists.
pub fn describe<E: Env + ?Sized>(env: &mut E) -> alloc::string::String {
    let mut out = alloc::string::String::new();
    let mut left = 0usize;
    let mut cursor = kcore::job::PressureCursor::start();
    loop {
        let mut batch = [NO_OBJ; 16];
        let n = next_pagers(env.jobs(), &mut cursor, &mut batch);
        if n == 0 && cursor.ended() {
            if left > 0 {
                use core::fmt::Write as _;
                let _ = write!(out, "{left} more pagers not described");
            }
            return out;
        }
        for &o in batch.iter().take(n) {
            // (the report is one string: bounded, however many pagers there are)
            if out.len() < DESCRIBE_BYTES {
                describe_one(env, o, &mut out);
            } else {
                left = left.saturating_add(1);
            }
        }
    }
}

/// Past this many bytes of text `describe` counts the pagers instead of describing them.
const DESCRIBE_BYTES: usize = 8192;

/// The waiters `describe` shows of one pager: `(tid, vmo uid, page, req)`.
type Seen = [kcore::pager::Seen; 8];

/// One pager of `describe`: its waiters copied under its `OBJ` (`describe_copy`), formatted after it (nothing is allocated under the lock).
fn describe_one<E: Env + ?Sized>(env: &E, o: ObjId, out: &mut alloc::string::String) {
    let mut seen: Seen = [(0, 0, 0, 0); 8];
    if let Some((id, alive, k, lw)) = describe_copy(env, o, &mut seen) {
        describe_text(out, (id, alive, lw), &seen, k);
    }
}

/// `describe_one`'s copy under the pager's lock. A frame of its own (KT13).
#[inline(never)]
fn describe_copy<E: Env + ?Sized>(
    env: &E,
    o: ObjId,
    seen: &mut Seen,
) -> Option<(u64, bool, usize, i32)> {
    ipc::with_pager(env.reg(), o, |p| {
        let mut k = 0usize;
        env.list(&mut p.waiters, &mut |l| {
            k = kcore::pager::first_waiters(l, seen)
        });
        (p.id, p.alive, k, p.waiters.last_write)
    })
}

/// `describe_one`'s text, with no lock held. A frame of its own (KT13).
#[inline(never)]
fn describe_text(
    out: &mut alloc::string::String,
    (id, alive, lw): (u64, bool, i32),
    seen: &Seen,
    k: usize,
) {
    use core::fmt::Write as _;
    let _ = write!(out, "pager {id} alive {alive} last_write {lw} waits [");
    for (t, v, pg, r) in seen.iter().take(k) {
        let _ = write!(out, "{t}:{v}/{pg}={r} ");
    }
    let _ = write!(out, "] ");
}

/// A cut of a pager's VMO (STR3) ended, under the family's section: the waits for a page from the file's new end up to its size (a cut took it: it is not there to be supplied) are to end with a status, each waiter looks
/// again and finds the end for itself (a fault takes its PAGER exception, a kernel copy INVALID_ARGS, a stream read is short, a read request answers short, a growing write plans again). `None` for a VMO no pager made (a
/// pager's VMO has the largest size, which no call changes, so a decommit has nothing to end: no wait is ever registered past the end). The caller ends the family's section, then the waits (`end_waits`: the pager's `OBJ` is never taken inside a family's `VMO`).
pub fn pager_shrunk<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
) -> Option<Ending> {
    let vmos = &mem.fam(vmo).vmos;
    if !vmos.is_pager(vmo.id) {
        return None;
    }
    match (
        vmos.pager_of(vmo.id),
        vmos.file_end_pages(vmo.id),
        vmos.pages(vmo.id),
    ) {
        (Some((_, _, Some(obj))), Some(first), Some(end)) => Some(Ending {
            obj,
            vmo,
            first,
            end,
            result: kcore::pager::encode(Ok(())),
            calls_only: false,
        }),
        _ => None,
    }
}

/// A cut of a pager's file ended (STR4): the grant waits for the pages from its new end up end with the result a grant gives, so each waiter looks again and finds the end (a fault takes its
/// PAGER exception, a copy INVALID_ARGS, a write that grows asks again): the waits of `pager_shrunk`'s range are for contents, these are in the grant keys. `None` for a VMO no pager made.
pub fn pager_shrunk_grants<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
) -> Option<Ending> {
    let vmos = &mem.fam(vmo).vmos;
    if !vmos.is_pager(vmo.id) {
        return None;
    }
    match (
        vmos.pager_of(vmo.id),
        vmos.file_end_pages(vmo.id),
        vmos.pages(vmo.id),
    ) {
        (Some((_, _, Some(obj))), Some(first), Some(end)) => Some(Ending {
            obj,
            vmo,
            first: GRANT_KEY.saturating_add(first),
            end: GRANT_KEY.saturating_add(end),
            result: kcore::pager::encode(Ok(())),
            calls_only: false,
        }),
        _ => None,
    }
}

/// A pager VMO went (its last reference dropped, by whatever path: the destruction of its object, an unmap, a process's end, the cascade of a child's close; `Vmos::release_last`
/// queued the note, `take_gone`): the waits for any page of it (a thread's, a read request's) end BAD_HANDLE (KERNEL-V1-SPEC 4.4 and the second amendment, item 8): nothing is
/// left that could supply the page. After the family's section, under the pager's `OBJ` alone, a range of the pager's index (`end_waits`).
///
/// A request on a **private child** of the pager VMO waits under the pager VMO's key (the root of the family the access went through), so it ends here when the pager VMO goes. The
/// child alone going, with the pager VMO still there, ends no wait: such a request waits under the ancestor's key, and the index finds waiters by key range, never by their reader
/// (spec item 6: no act looks at a waiter of another page); its read ends BAD_HANDLE when the page's event comes (`read_step` finds the child gone), and its owner closes it any time.
pub fn pager_vmo_gone<E: Env + ?Sized>(env: &mut E, uid: u64, pager: ObjId) {
    end_waits(
        env,
        &Ending {
            obj: pager,
            vmo: kcore::aspace::VmoRef { id: 0, uid },
            first: 0,
            end: u64::MAX,
            result: kcore::pager::encode(Err(Status::BadHandle)),
            calls_only: false,
        },
    );
}

/// The memory worker's settle of a file's NO_HOLDERS (STR7): under the maker's `OBJ`, the count is read again (a section of the file's family, inside the take: `OBJ` before `VMO`) and the
/// level is made to match it, whatever the note said. The note's bit was cleared when it was taken, so the next last end posts another. A maker that is gone names nothing.
#[inline(never)]
pub fn holders_settle<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
    maker: ObjId,
) {
    env.settle_flags(maker, &mut |fl| {
        let n = mem.fam(vmo).vmos.file_outside(vmo.id);
        mem.end();
        kcore::holders::settle(fl, || n, true)
    });
}

/// The bytes of the header a pager's VMO's `pager_query_dirty` answer begins with (STR3): the content size and the time it last changed, two little-endian words.
const DIRTY_HEADER_BYTES: usize = abi::pager::DIRTY_HEADER_BYTES;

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
    pager_query_dirty_in(Caller::of(us, me)?, space, mem, a)
}

/// `pager_query_dirty`'s arguments and the runs as bytes: the range checked, the buffer verified, the family's answer. A frame of its own (KT13).
#[inline(never)]
fn dirty_fetch<M: PhysMem>(
    caller: Caller<'_>,
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<(Vec<u8>, usize, usize), Status> {
    let (vmo, first, count, entries) = query_args(caller, space, mem, a)?;
    dirty_runs_bytes(mem, (vmo, first, count), entries)
}

/// `pager_query_dirty` over a call's caller (OMM3: no `OBJ0`; the caller's own space is `space`): the runs are written into a kernel buffer reserved before the
/// family's section (at most `MAX_DIRTY_RANGES` of 16 bytes), and copied to the caller after that section has ended, under the caller's `AS` alone.
pub fn pager_query_dirty_in<M: PhysMem>(
    caller: Caller<'_>,
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
) -> Result<(u64, u64), Status> {
    let (bytes, actual, avail) = dirty_fetch(caller, space, mem, &a)?;
    // (the family's section ends before the copy: M17)
    mem.end();
    // (STR3, STR22: the answer begins with a header, so the buffer is written even when no run is dirty)
    if !bytes.is_empty() {
        kcore::usercopy::copy_to_user_verified_in(space, mem, a[4], &bytes)?;
    }
    Ok((actual as u64, avail as u64))
}

/// `pager_query_dirty`'s arguments, checked: the VMO and the window, and how many entries (at most `MAX_DIRTY_RANGES`) the buffer is verified writable
/// for (first: a refusal changes nothing, and the copy after the query cannot fault). A frame of its own (KT13).
#[inline(never)]
fn query_args<M: PhysMem>(
    caller: Caller<'_>,
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<(kcore::aspace::VmoRef, u64, u64, usize), Status> {
    let (_, vmo, first, count) = range(caller, mem, a)?;
    let entries = a[5].min(MAX_DIRTY_RANGES) as usize;
    // (STR3, STR22: the answer of every pager's VMO, a file, has the header of `DIRTY_HEADER_BYTES` before its runs, which the buffer must hold even for no runs)
    kcore::usercopy::verify_writable_in(
        space,
        mem,
        a[4],
        entries
            .saturating_mul(16)
            .saturating_add(DIRTY_HEADER_BYTES),
    )?;
    Ok((vmo, first, count, entries))
}

/// The header of a pager's VMO's `pager_query_dirty` answer (STR3): the content size and `modified_ns`, little-endian; `None` for a VMO that is gone. A frame of its own (KT13).
#[inline(never)]
fn dirty_header(vmos: &kcore::aspace::Vmos, id: u64) -> Option<[u8; DIRTY_HEADER_BYTES]> {
    let (content, modified) = vmos.file_content(id)?;
    let mut h = [0u8; DIRTY_HEADER_BYTES];
    h[..8].copy_from_slice(&content.to_le_bytes());
    h[8..].copy_from_slice(&modified.to_le_bytes());
    Some(h)
}

/// The dirty runs of a window as the bytes `pager_query_dirty` writes (little-endian byte offset and byte length for each), with how many were
/// written and how many there are. A frame of its own (KT13).
#[inline(never)]
fn dirty_runs_bytes<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (vmo, first, count): (kcore::aspace::VmoRef, u64, u64),
    entries: usize,
) -> Result<(Vec<u8>, usize, usize), Status> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    runs.try_reserve_exact(entries)
        .map_err(|_| Status::NoMemory)?;
    runs.resize(entries, (0, 0));
    let mut bytes: Vec<u8> = Vec::new();
    bytes
        .try_reserve_exact(entries.saturating_mul(16).saturating_add(16))
        .map_err(|_| Status::NoMemory)?;
    let f = mem.fam(vmo);
    let (actual, avail) = f
        .vmos
        .dirty_query(vmo.id, first, count, &mut runs)
        .map_err(map_vmo_error)?;
    // (STR3: a pager's server learns of a growth with the pages that made it: the content size and when it last changed, read in the section that lists the runs)
    if let Some(header) = dirty_header(f.vmos, vmo.id) {
        bytes.extend_from_slice(&header);
    }
    push_runs(&mut bytes, runs.get(..actual).unwrap_or(&[]));
    Ok((bytes, actual, avail))
}

/// The runs (first page, pages) as pairs of little-endian words (byte offset, byte length) after `bytes`' end. A frame of its own (KT13).
#[inline(never)]
fn push_runs(bytes: &mut Vec<u8>, runs: &[(u64, u64)]) {
    for &(page, pages) in runs {
        bytes.extend_from_slice(&page.saturating_mul(4096).to_le_bytes());
        bytes.extend_from_slice(&pages.saturating_mul(4096).to_le_bytes());
    }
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
    let moved = pager_writeback_start(Caller::of(us, me)?, mem, a, &mut w)?;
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
/// walk is under way for already is a refusal, and nothing changed.
pub fn pager_writeback_start<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
    walk: &mut crate::VmoWalk,
) -> Result<u64, Status> {
    let (_, vmo, first, count) = range(caller, mem, &a)?;
    let f = mem.fam(vmo);
    let moved = f
        .vmos
        .writeback_begin(vmo.id, first, count)
        .map_err(map_vmo_error)?;
    if moved == 0 {
        return Ok(0);
    }
    // (cannot be refused: `writeback_begin` refused a VMO with a walk under way, in this same hold)
    f.vmos.protect_begin(vmo.id).map_err(map_vmo_error)?;
    walk.begin_own(f.vmos, (vmo.id, first, count), crate::WalkEnd::Writeback);
    Ok(moved)
}

/// `pager_writeback_done(pager, vmo, offset, length) -> pages` (T317; Zircon's `ZX_PAGER_OP_WRITEBACK_END`): every page of the window still in
/// transit is clean. A page written since the begin is dirty and stays so. Returns how many became clean (`pager_writeback_done_counts` also says how many are unpaid, STR5).
pub fn pager_writeback_done<M: PhysMem>(
    us: &mut UserState,
    mem: &mut dyn MemAccess<M>,
    me: u64,
    a: [u64; 6],
) -> Result<u64, Status> {
    pager_writeback_done_in(Caller::of(us, me)?, mem, a).map(|(cleaned, _)| cleaned)
}

/// `pager_writeback_done` over a call's caller (OMM3: no `OBJ0`): the pages that became clean and the pages that are clean and still a writer's (STR5: the charge of a clean page returns to
/// the VMO's job, and a job with no room leaves the page with the job that dirtied it, counted here, for the pager to drop). The window is worked **in pieces of at most
/// `kcore::aspace::REPAY_PAGES` pages, each in a section of its own** (KW1: the moves of a charge are made for each page, and the lock is let go between the pieces). A piece that meets the
/// walk of a `pager_writeback_begin` (`Busy`) ends the call with the refusal and the whole call is made again by the caller; what an earlier piece did stays done, and its counts are not
/// part of the answer then, which is then the counts of the pages the second attempt made clean or found unpaid.
pub fn pager_writeback_done_in<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
) -> Result<(u64, u64), Status> {
    let (_, vmo, first, count) = range(caller, mem, &a)?;
    let (mut cleaned, mut unpaid, mut at) = (0u64, 0u64, 0u64);
    while at < count {
        let n = count.saturating_sub(at).min(kcore::aspace::REPAY_PAGES);
        let (c, u) = writeback_done_piece(mem, vmo, (first.saturating_add(at), n))?;
        cleaned = cleaned.saturating_add(c);
        unpaid = unpaid.saturating_add(u);
        at = at.saturating_add(n);
        if at < count {
            mem.end();
        }
    }
    Ok((cleaned, unpaid))
}

/// One piece of `pager_writeback_done_in`'s window, in one section: the pages still in transit made clean, and the charge of the clean ones that a writer pays for given back to the
/// VMO's job (`Vmos::writeback_repay`). A frame of its own (KT13).
#[inline(never)]
fn writeback_done_piece<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
    (page, n): (u64, u64),
) -> Result<(u64, u64), Status> {
    let f = mem.fam(vmo);
    let cleaned = f
        .vmos
        .writeback_done(f.jobs, vmo.id, page, n)
        .map_err(map_vmo_error)?;
    let unpaid = f
        .vmos
        .writeback_repay(f.jobs, vmo.id, page, n)
        .map_err(map_vmo_error)?;
    Ok((cleaned, unpaid))
}

/// Tell the pagers whose VMOs went dirty (T317): for each VMO that owes a notice, a request of kind WRITEBACK on its pager's channel: the VMO's key,
/// the byte offset and length of its first dirty run, the kind, 0. A notice is a hint, written once and never queued: a pager that does not hear
/// (its channel is full, it is gone) finds the dirty pages by asking on its own interval, and the next page to go dirty is announced again. The end is
/// read under the pager's `OBJ` (a dead pager's is not written), and written with no lock held (OMM1, F11).
pub fn pager_send_notices<M: PhysMem, E: Env + ?Sized>(env: &mut E, mem: &mut dyn MemAccess<M>) {
    while pager_send_notice(env, mem) {}
}

/// What the notice queue's consumer found owing: a pager VMO that went (its waits are to end), or a dirty notice (and the pager's object to write it to).
pub enum Owed {
    Gone(u64, ObjId),
    /// A file whose last holder outside its maker ended (STR7): the VMO and its maker's object, whose level NO_HOLDERS is to be settled.
    Holders(kcore::aspace::VmoRef, ObjId),
    /// The hold node of a file record that went with its VMO (STR14), to retire outside every section.
    Retired(kcore::sched::Tid),
    Dirty(kcore::aspace::DirtyNotice, Option<ObjId>),
    /// A family was queued but nothing is owed now (a notice that was written or shrunk away meanwhile).
    Nothing,
}

/// Pop the next family on the notice queue (the store's consumer pop) and take what it owes, ending its section: a pager VMO that went first (**its note is taken, so the family may
/// go with it**), else a dirty notice. `None` when no family is queued.
pub fn pager_take_owed<M: PhysMem>(mem: &mut dyn MemAccess<M>) -> Option<Owed> {
    let f = mem.notices()?;
    let owed = if let Some(node) = f.vmos.take_retired() {
        Owed::Retired(node)
    } else if let Some((uid, pager)) = f.vmos.take_gone() {
        Owed::Gone(uid, pager)
    } else if let Some((vmo, maker)) = f.vmos.take_holders() {
        Owed::Holders(vmo, maker)
    } else if let Some(n) = f.vmos.take_notice() {
        let obj = f.vmos.pager_of(n.vmo.id).and_then(|t| t.2);
        Owed::Dirty(n, obj)
    } else {
        Owed::Nothing
    };
    // (the section ends before the pager and its channel are taken: OBJ comes first)
    mem.end();
    Some(owed)
}

/// Do what [`pager_take_owed`] found: end the waits of a pager VMO that went (BAD_HANDLE, a range of the pager's index, steps run for the requests), or write a dirty notice under
/// the pager's `OBJ` and the channel's.
pub fn pager_tell<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    owed: Owed,
) {
    match owed {
        Owed::Gone(uid, pager) => pager_vmo_gone(env, uid, pager),
        Owed::Holders(vmo, maker) => holders_settle(env, mem, vmo, maker),
        Owed::Retired(node) => mem.hold_nodes().retire(node),
        Owed::Nothing => {}
        Owed::Dirty(n, obj) => {
            let end = obj.and_then(|o| {
                ipc::with_pager(env.reg(), o, |p| p.alive.then_some(p.end_obj)).flatten()
            });
            let msg = request_bytes([
                n.key,
                n.page.saturating_mul(4096),
                n.pages.saturating_mul(4096),
                abi::pager::WRITEBACK,
                0,
            ]);
            let sent = end.is_some_and(|e| env.write(e, &msg).is_ok());
            if !sent {
                mem.fam(n.vmo).vmos.notice_undelivered(n.vmo.id);
            }
        }
    }
}

/// One step of [`pager_send_notices`] (OMM4: the memory worker's `NOTICE_WORK` runs it an item at a time with a preemption point between two): [`pager_take_owed`] then
/// [`pager_tell`]. False when no family is queued.
pub fn pager_send_notice<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
) -> bool {
    match pager_take_owed(mem) {
        Some(owed) => {
            pager_tell(env, mem, owed);
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Grants (STR2, OD394; KERNEL-V1-SPEC amendment of 2026-12-20, item 5)

/// What `pager_grant` and `pager_fail_grant` need of their arguments: the pager and the file VMO (one whose growth this pager allows), and the byte range as page numbers.
/// Unlike [`range`] the range may lie past the VMO's size (a grant is for growth), and its length is not capped (raising a limit is O(1); the waits it ends go in batches).
#[inline(never)]
#[allow(clippy::type_complexity)]
fn grant_range<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<(PagerRef, kcore::aspace::VmoRef, u64, u64), Status> {
    let (pager, vmo) = range_handles(caller, a)?;
    grant_range_of(mem, pager, vmo, (a[2], a[3]))
}

/// `grant_range`'s checks of the VMO and the range: whole pages, not empty, inside the user limit, and a VMO this pager allows the growth of. A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::type_complexity)]
fn grant_range_of<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    pager: PagerRef,
    vmo: kcore::aspace::VmoRef,
    (offset, length): (u64, u64),
) -> Result<(PagerRef, kcore::aspace::VmoRef, u64, u64), Status> {
    if !offset.is_multiple_of(4096) || !length.is_multiple_of(4096) || length == 0 {
        return Err(Status::InvalidArgs);
    }
    let granter = mem.fam(vmo).vmos.granter_of(vmo.id);
    mem.end();
    match granter {
        Some((p, _, _)) if p == pager.id => {}
        Some(_) => return Err(Status::AccessDenied),
        None => return Err(Status::InvalidArgs),
    }
    offset
        .checked_add(length)
        .filter(|&e| e <= abi::user::TOP)
        .ok_or(Status::InvalidArgs)?;
    Ok((pager, vmo, offset / 4096, length / 4096))
}

/// A thread is about to wait for a grant (STR2): **in one hold of the pager's `OBJ`** (P7, as [`pager_wait_begin`]) the pager's life, the VMO's limit still at or below page `need.page`
/// (read in a section of the family, which comes after `OBJ`) and the link, in the pager's one index under the key `GRANT_KEY + page` (once per key: the first waiter carries its request).
/// `Present`: the limit moved meanwhile (or the file is gone): look again. The node must have been made with that key. The caller flushes after a `Linked`.
pub fn grant_wait_begin<M: PhysMem, E: Env + ?Sized>(
    env: &E,
    mem: &mut dyn MemAccess<M>,
    node: &WaitNode,
    need: PagerNeed,
    obj: ObjId,
) -> Begin {
    let r = ipc::with_pager(env.reg(), obj, |p| {
        if !p.alive || p.id != u64::from(need.pager) {
            return Begin::Failed(Status::PeerClosed);
        }
        // (a pager that became a swap area after it named the file: its flush is the area's, which no grant request goes through)
        if p.area.is_some() {
            return Begin::Failed(Status::BadState);
        }
        // (the look and the link are one hold of the pager's lock, as `kcore/tests/grant_loom.rs` models; its negative control `fault-grant-link-after-check` links in a second hold)
        let needed = mem
            .fam(need.vmo)
            .vmos
            .grant_still_needed(need.vmo.id, need.page);
        mem.end();
        if !needed {
            return Begin::Present;
        }
        env.list(&mut p.waiters, &mut |w| {
            let _ = kcore::pager::link(w, WaitIndex::id_of(node));
        });
        Begin::Linked
    });
    r.unwrap_or(Begin::Failed(Status::PeerClosed))
}

/// The pager of file VMO `vmo` (its number and its object) for a grant wait: `None` when no pager is named or its object is gone.
pub fn grant_object<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
) -> Option<(u32, ObjId)> {
    let g = mem.fam(vmo).vmos.granter_of(vmo.id);
    mem.end();
    let (p, _, obj) = g?;
    Some((u32::try_from(p).ok()?, obj?))
}

/// A stream-write call of file VMO `vmo` begins (`begin`) or ends asking its pager for leave (T394, the pull rule): the count of such calls (`Vmos::ask_begin`, `Vmos::ask_end`) is what the pager's idle-only
/// `pager_revoke` reads. The call that brings the count to zero after a busy answer owes the pager **one notice** (a GRANT request, fifth word `abi::pager::UNUSED`, no range): it is written to the pager's request
/// channel as the dirty notice is (the pager's `OBJ` is let go, the channel's own lock only), waits for nothing and is dropped by a full channel or a dead pager (the pager then looks again at its next
/// event). Returns whether the call was counted (`begin`) or the notice was written (`end`). A frame of its own (KT13).
#[inline(never)]
pub fn ask_count<M: PhysMem, E: Env + ?Sized>(
    env: &mut E,
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
    begin: bool,
) -> bool {
    let (counted, owes, g) = {
        let fam = mem.fam(vmo);
        if begin {
            (fam.vmos.ask_begin(vmo.id), false, None)
        } else {
            let owes = fam.vmos.ask_end(vmo.id);
            (
                false,
                owes,
                if owes {
                    fam.vmos.granter_of(vmo.id)
                } else {
                    None
                },
            )
        }
    };
    mem.end();
    if begin {
        return counted;
    }
    let Some((_, key, Some(obj))) = g.filter(|_| owes) else {
        return false;
    };
    let end = ipc::with_pager(env.reg(), obj, |p| p.alive.then_some(p.end_obj)).flatten();
    let msg = request_bytes([key, 0, 0, abi::pager::GRANT, abi::pager::UNUSED]);
    let sent = end.is_some_and(|e| env.write(e, &msg).is_ok());
    if !sent {
        // (the notice is not lost: the mark is set again, and the next call of the file to return owes it. The pager looks at its rooms once at every wake that read a request; the commit tick looks too, but not under `LAZY_WRITEBACK`)
        mem.fam(vmo).vmos.ask_rearm(vmo.id);
        mem.end();
    }
    sent
}

/// `pager_attach_grants(pager, vmo, key)`: the checks and the attach, in the caller's section. The pager needs MANAGE and is no swap area's; the VMO needs RESIZE, is an ordinary resizable one
/// (every VMO has a content size, STR18) and names no pager yet. BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (the handles, the pager's first), BAD_STATE (a swap area's pager, a VMO that is not resizable,
/// one that names a pager already), NOT_SUPPORTED (a VMO the write gate refuses: a DMA, LARGE or pager's VMO that is not a file, a read-only child...), NO_MEMORY (the room for the note of its going and for
/// the file's record).
pub fn pager_attach_grants_in<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
) -> Result<(), Status> {
    let (id, obj) = ipc::pager_ref_of(caller.reg, caller.handles, Handle(a[0]), Rights::MANAGE)?;
    let vmo = ipc::vmo_of(
        caller.reg,
        caller.handles,
        Handle(a[1]),
        abi::rights::VmoRights::RESIZE,
    )?;
    // (under the pager's `OBJ`, before the family's section: the count and `swap_attach`'s two looks at it (the first, and the one that puts the area) are ordered by that lock, so a pager is
    // a swap area or a grantor, never both)
    let free = ipc::with_pager(caller.reg, obj, |p| {
        if !p.alive || p.area.is_some() {
            return false;
        }
        p.grants = p.grants.saturating_add(1);
        true
    });
    if free != Some(true) {
        return Err(Status::BadState);
    }
    let r = attach_grants_file(mem, (id, obj), vmo, a[2]);
    if r.is_err() {
        // (a refused attach changes nothing: its count goes back)
        let _ = ipc::with_pager(caller.reg, obj, |p| p.grants = p.grants.saturating_sub(1));
    }
    r
}

/// `pager_attach_grants`'s section of the family: the VMO names no pager yet. A frame of its own (KT13).
#[inline(never)]
fn attach_grants_file<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (id, obj): (u64, ObjId),
    vmo: kcore::aspace::VmoRef,
    key: u64,
) -> Result<(), Status> {
    if mem.ledger().at(|j| j.swap_is_area(id)) {
        mem.end();
        return Err(Status::BadState);
    }
    // (STR18: the file's record is made here if the VMO has none, with a hold node made before the section that makes it, so none is made under the family's lock)
    let has = mem.fam(vmo).vmos.has_file(vmo.id);
    mem.end();
    let mut node = if has {
        0
    } else {
        mem.hold_nodes().make().ok_or(Status::NoMemory)?
    };
    let r = mem
        .fam(vmo)
        .vmos
        .attach_grants(vmo.id, (id, obj), (key, &mut node))
        .map_err(crate::stream::file_status);
    mem.end();
    if node != 0 {
        mem.hold_nodes().retire(node);
    }
    r
}

/// `pager_grant(pager, vmo, offset, length) -> limit`: the checks and the raise, in the caller's section; with the waits the new limit covers to end (`Ending`, by the caller, with no section
/// open). INVALID_ARGS (a range that is not whole pages, empty, or past the user limit; a VMO no pager allows the growth of), ACCESS_DENIED (another pager's), BAD_STATE (`offset` above the
/// limit: a grant never covers a gap).
///
/// **A pager's own VMO (STR4)** is granted a leaf's worth of pages at a time: this call does **one step** (the pages from `offset` to the end of its leaf, or of the range) and answers the
/// bytes the step covers and `true`; the caller (the kernel's call) runs it again for the rest, with a preemption point between steps, and answers the sum. The waits to end are those of the step's pages.
pub fn pager_grant_in<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
) -> Result<(u64, Ending, bool), Status> {
    let (pager, vmo, first, count) = grant_range(caller, mem, &a)?;
    if mem.fam(vmo).vmos.is_pager(vmo.id) {
        return grant_trapped(mem, (pager, vmo), (first, count));
    }
    grant_limit(mem, (pager, vmo), (a[2], a[3]))
}

/// One step of the grant of a trapped file (see [`pager_grant_in`]). A frame of its own (KT13).
#[inline(never)]
fn grant_trapped<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (pager, vmo): (PagerRef, kcore::aspace::VmoRef),
    (first, count): (u64, u64),
) -> Result<(u64, Ending, bool), Status> {
    // (KW1, AC7: a call names at most `MAX_PAGER_RANGE_PAGES` pages, the kernel's loop of steps is bounded by it)
    if count > abi::limits::MAX_PAGER_RANGE_PAGES {
        return Err(Status::TooBig);
    }
    let f = mem.fam(vmo);
    let r = f
        .vmos
        .trap_grant(
            f.jobs,
            vmo.id,
            pager.id,
            (first, first.saturating_add(count)),
        )
        .map_err(grant_status);
    mem.end();
    let pages = r?;
    Ok((
        pages.saturating_mul(4096),
        Ending {
            obj: pager.obj,
            vmo,
            first: GRANT_KEY.saturating_add(first),
            end: GRANT_KEY.saturating_add(first).saturating_add(pages),
            result: kcore::pager::encode(Ok(())),
            calls_only: false,
        },
        true,
    ))
}

/// The raise of the limit of a file whose growth a pager allows (STR2), and the waits it covers. A frame of its own (KT13).
#[inline(never)]
fn grant_limit<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (pager, vmo): (PagerRef, kcore::aspace::VmoRef),
    (offset, length): (u64, u64),
) -> Result<(u64, Ending, bool), Status> {
    let r = mem
        .fam(vmo)
        .vmos
        .grant_raise(vmo.id, pager.id, offset, length)
        .map_err(grant_status);
    mem.end();
    let (old, limit) = r?;
    // (every wait of this VMO whose first missing page the new limit covers: keys `GRANT_KEY + 0 .. GRANT_KEY + limit / 4096`; the call answers the bytes granted, as a trapped file's does)
    Ok((
        limit.saturating_sub(old),
        Ending {
            obj: pager.obj,
            vmo,
            first: GRANT_KEY,
            end: GRANT_KEY.saturating_add(limit / 4096),
            result: kcore::pager::encode(Ok(())),
            calls_only: false,
        },
        false,
    ))
}

/// The grant waits of file VMO `vmo` its present limit covers (STR2): after the server's own `vmo_set_content_size` raised the limit, a writer waiting for a grant must go on, as after `pager_grant`.
/// `None` when no pager allows the VMO's growth. The caller ends them with no section open (`end_waits`). A frame of its own (KT13).
#[inline(never)]
pub fn grant_ending_of<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
) -> Option<Ending> {
    let f = mem.fam(vmo);
    // (STR4: a trapped VMO has no limit: a grant of a page ends the waits for that page, and the server's growth ends none)
    let trapped = f.vmos.is_pager(vmo.id);
    let granter = f.vmos.granter_of(vmo.id);
    let limit = f.vmos.file_limit(vmo.id);
    mem.end();
    if trapped {
        return None;
    }
    let (_, _, obj) = granter?;
    Some(Ending {
        obj: obj?,
        vmo,
        first: GRANT_KEY,
        end: GRANT_KEY.saturating_add(limit? / 4096),
        result: kcore::pager::encode(Ok(())),
        calls_only: false,
    })
}

/// `pager_revoke(pager, vmo, offset, length) -> bytes taken back` (STR18, item 10: one meaning for every file). It always reads `length` (whole pages, not 0). A file whose growth a pager allows
/// (a limit): the range must reach the limit (`offset + length >= limit`, INVALID_ARGS otherwise: a limit has no hole), the limit falls to `offset` and no lower than the content size rounded up to a page (it never
/// raises it, and never waits for a writer), and the call answers the old limit less the new. Errors as `pager_grant`'s, and INVALID_ARGS for an `offset` that is not a page's.
///
/// **A pager's own VMO (STR4)**: at most `MAX_PAGER_RANGE_PAGES` pages (TOO_BIG): the grants of those pages that nobody has spent are taken back, and the call answers how many bytes
/// of grant it took back.
pub fn pager_revoke_in<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
) -> Result<u64, Status> {
    let (pager, vmo) = range_handles(caller, &a)?;
    // (word 4: the flags; `REVOKE_IDLE` is the only one)
    if a[4] & !abi::pager::REVOKE_IDLE != 0 {
        return Err(Status::InvalidArgs);
    }
    revoke_checked(
        mem,
        (pager, vmo),
        (a[2], a[3]),
        a[4] & abi::pager::REVOKE_IDLE != 0,
    )
}

/// `pager_revoke` once the handles are resolved. A frame of its own (KT13).
#[inline(never)]
fn revoke_checked<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (pager, vmo): (PagerRef, kcore::aspace::VmoRef),
    (offset, length): (u64, u64),
    idle: bool,
) -> Result<u64, Status> {
    if !offset.is_multiple_of(4096) || offset > abi::user::TOP {
        return Err(Status::InvalidArgs);
    }
    let granter = mem.fam(vmo).vmos.granter_of(vmo.id);
    mem.end();
    match granter {
        Some((p, _, _)) if p == pager.id => {}
        Some(_) => return Err(Status::AccessDenied),
        None => return Err(Status::InvalidArgs),
    }
    if mem.fam(vmo).vmos.is_pager(vmo.id) {
        mem.end();
        return revoke_trapped(mem, (pager, vmo), (offset, length), idle);
    }
    // (the idle-only form is for a pager's own VMO: a file with a limit has no calls that wait for leave on a record of the pager's)
    if idle {
        return Err(Status::InvalidArgs);
    }
    if !length.is_multiple_of(4096) || length == 0 {
        return Err(Status::InvalidArgs);
    }
    let f = mem.fam(vmo);
    let r = f
        .vmos
        .grant_revoke(vmo.id, pager.id, (offset, length))
        .map_err(grant_status);
    mem.end();
    r.map(|(old, new)| old.saturating_sub(new))
}

/// `pager_revoke` of a trapped VMO's range `offset, length` (bytes). A frame of its own (KT13).
#[inline(never)]
fn revoke_trapped<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (pager, vmo): (PagerRef, kcore::aspace::VmoRef),
    (offset, length): (u64, u64),
    idle: bool,
) -> Result<u64, Status> {
    if !length.is_multiple_of(4096) || length == 0 {
        return Err(Status::InvalidArgs);
    }
    let end = offset
        .checked_add(length)
        .filter(|&e| e <= abi::user::TOP)
        .ok_or(Status::InvalidArgs)?;
    if length / 4096 > abi::limits::MAX_PAGER_RANGE_PAGES {
        return Err(Status::TooBig);
    }
    let f = mem.fam(vmo);
    let r = if idle {
        // (T394, the pull rule: busy while a stream-write call of the file has asked for leave and not returned: nothing is taken back, and `SHOULD_WAIT` says so)
        f.vmos
            .trap_revoke_idle(f.jobs, vmo.id, pager.id, (offset / 4096, end / 4096))
            .map_err(grant_status)
            .and_then(|n| n.ok_or(Status::ShouldWait))
    } else {
        f.vmos
            .trap_revoke(f.jobs, vmo.id, pager.id, (offset / 4096, end / 4096))
            .map_err(grant_status)
    };
    mem.end();
    r.map(|n| n.saturating_mul(4096))
}

/// `pager_writeback_fail(pager, vmo, offset, length) -> pages` (STR4): the pages of the range that are in transit are dirty again, and the grant waits for them end (they look again: the page is
/// dirty, so they need none). The range is `pager_writeback_done`'s. The pages that became dirty, and the waits to end (the caller ends them with no section open).
pub fn pager_writeback_fail_in<M: PhysMem>(
    caller: Caller<'_>,
    mem: &mut dyn MemAccess<M>,
    a: [u64; 6],
) -> Result<(u64, Ending), Status> {
    let (pager, vmo, first, count) = range(caller, mem, &a)?;
    let (n, lo, hi) = fail_span(mem, vmo, (first, count))?;
    // (only the waits of the pages that became dirty end: the others still need their grant)
    Ok((
        n,
        Ending {
            obj: pager.obj,
            vmo,
            first: GRANT_KEY.saturating_add(lo),
            end: GRANT_KEY.saturating_add(hi),
            result: kcore::pager::encode(Ok(())),
            calls_only: false,
        },
    ))
}

/// The section of `pager_writeback_fail`: the pages in transit are dirty again; how many, and the span that holds them. A frame of its own (KT13).
#[inline(never)]
fn fail_span<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
    (first, count): (u64, u64),
) -> Result<(u64, u64, u64), Status> {
    let r = mem
        .fam(vmo)
        .vmos
        .writeback_fail_span(vmo.id, first, count)
        .map_err(map_vmo_error);
    mem.end();
    r
}

/// The status of a refused grant call's store step.
fn grant_status(e: VmoError) -> Status {
    match e {
        VmoError::Gone => Status::BadHandle,
        // (no pager names the file)
        VmoError::NotFile | VmoError::OutOfRange => Status::InvalidArgs,
        // (another pager's file)
        VmoError::Granted => Status::AccessDenied,
        // (STR4: the leaf of a trapped VMO's grant is charged to its job, and built)
        VmoError::Quota => Status::Quota,
        VmoError::NoMemory => Status::NoMemory,
        // (`offset` above the limit)
        _ => Status::BadState,
    }
}

/// What a host test runs at [`Env::race_point`].
#[cfg(feature = "host")]
pub type RaceHook = alloc::boxed::Box<dyn FnMut(&mut HostEnv)>;

/// The host tests' [`Env`] (the `host` feature, which only this crate's own tests turn on): the world's registry and kernel table, a section of its own for
/// the writes (the registry's own path: it may grow a queue under a lock, as the host's full path does) and for the closes (whose destructions it pays at
/// once), the ledger, and the threads woken (`woken`, in the order they were woken). The waiters' list is `klock::waitlist`'s, over nodes the tests keep in
/// boxes until each is ended or cancelled.
#[cfg(feature = "host")]
pub struct HostEnv {
    pub reg: alloc::sync::Arc<Registry<KObj>>,
    pub sec: kcore::observe::Section,
    pub ktable: alloc::sync::Arc<klock::htcell::HtCell>,
    pub jobs: kcore::job::Jobs,
    pub woken: Vec<Tid>,
    /// The steps of requests an ender handed over (`Env::step_requests`), for the test to run.
    pub steps: Vec<usize>,
    /// A refusal every `write` answers instead of writing (AVR6: a request refused for a reason that is neither full nor closed), or none.
    pub refuse_writes: Option<Status>,
    /// A refusal the **next** write only answers (taken), or none.
    pub refuse_once: Option<Status>,
    /// The next this many writes are refused as a full queue is (`ShouldWait`), the race hook run at each, between the refusal and the claim given back.
    pub full_for: usize,
    /// The preemption points taken (`Env::between`).
    pub betweens: usize,
    /// Run at `Env::race_point` (a second flusher's step between two holds), or none.
    pub race: Option<RaceHook>,
    /// The waits for a walk's end the steps made (`Env::fence_wait`).
    pub fences: usize,
}

#[cfg(feature = "host")]
impl HostEnv {
    /// The env of a host world: its state and its ledger.
    pub fn new(us: &UserState, jobs: &kcore::job::Jobs) -> HostEnv {
        HostEnv {
            reg: us.reg.clone(),
            sec: kcore::observe::Section::new(),
            ktable: us.ktable.clone(),
            jobs: jobs.clone(),
            // (room made now: a wake made where an allocation would be refused allocates nothing)
            woken: Vec::with_capacity(1024),
            steps: Vec::new(),
            refuse_writes: None,
            refuse_once: None,
            full_for: 0,
            betweens: 0,
            race: None,
            fences: 0,
        }
    }

    /// The requests whose steps an ender left to the test (`Env::step_requests`), in the order they were handed over.
    pub fn take_steps(&mut self) -> Vec<usize> {
        core::mem::take(&mut self.steps)
    }

    /// The threads woken since the last take, sorted.
    pub fn take_woken(&mut self) -> Vec<Tid> {
        let mut v = self.woken.clone();
        self.woken.clear();
        v.sort_unstable();
        v
    }
}

#[cfg(feature = "host")]
impl Env for HostEnv {
    fn reg(&self) -> &Registry<KObj> {
        &self.reg
    }

    fn list(&self, head: &mut PagerIndex, f: &mut dyn FnMut(&mut WaitIndex<'_>)) {
        klock::waitlist::with_index_host(head, |l| f(l));
    }

    fn fence_wait(&mut self, need: PagerNeed) {
        let _ = need;
        self.fences = self.fences.saturating_add(1);
    }

    fn between(&mut self) {
        self.betweens = self.betweens.saturating_add(1);
        self.jobs().step_point();
    }

    fn race_point(&mut self) {
        if let Some(mut f) = self.race.take() {
            f(self);
            self.race = Some(f);
        }
    }

    fn write(&mut self, end: ObjId, msg: &[u8]) -> Result<(), Status> {
        if self.full_for > 0 {
            self.full_for = self.full_for.saturating_sub(1);
            self.race_point();
            return Err(Status::ShouldWait);
        }
        if let Some(s) = self.refuse_once.take() {
            return Err(s);
        }
        if let Some(s) = self.refuse_writes {
            return Err(s);
        }
        let mut data = Vec::new();
        data.try_reserve_exact(msg.len())
            .map_err(|_| Status::NoMemory)?;
        data.extend_from_slice(msg);
        let mut objs = Kobjs::new(&self.reg, &mut self.sec);
        let mut jobs = self.jobs.clone();
        let r = ipc::hot::kernel_write(&mut objs.view(), end, data, &mut jobs);
        objs.drop_wakes();
        objs.answer().clear();
        r.map_err(|e| match e {
            ipc::HotError::Status(s) => s,
            _ => Status::ShouldWait,
        })
    }

    fn close_kernel_end(&mut self, h: Handle, job: JobId, close: ipc::PagerClose) {
        let mut objs = Kobjs::new(&self.reg, &mut self.sec);
        let _ = self.ktable.lock().close(&mut objs, h);
        while objs.take_cleanup().is_some() {}
        objs.drop_wakes();
        objs.answer().clear();
        if close.paid {
            close_paid(&mut self.jobs, job);
        }
    }

    fn wake(&mut self, tids: &[Tid]) {
        // (within the room made: a host world that is out of it drops the record, never the wake's effect, which is the node's result)
        for &t in tids {
            if self.woken.len() < self.woken.capacity() {
                self.woken.push(t);
            }
        }
    }

    fn step_requests(&mut self, reqs: &[usize]) {
        // (the host's world runs no step by itself: the test schedules each, `HostEnv::take_steps`, so that it can put a close or an end between two)
        self.steps.extend_from_slice(reqs);
    }

    fn raise_readable(&mut self, obj: ObjId) {
        let mut objs = Kobjs::new(&self.reg, &mut self.sec);
        ipc::read_request_done(&mut objs.view(), obj);
        objs.drop_wakes();
        objs.answer().clear();
    }

    fn settle_flags(&mut self, obj: ObjId, f: &mut dyn FnMut(&mut u8) -> bool) {
        let mut objs = Kobjs::new(&self.reg, &mut self.sec);
        ipc::vmo_flags_settled(&mut objs.view(), obj, |fl| f(fl));
        objs.drop_wakes();
        objs.answer().clear();
    }

    fn jobs(&mut self) -> &mut dyn JobsAt {
        &mut self.jobs
    }
}
