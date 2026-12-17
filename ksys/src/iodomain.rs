//! The device-domain calls (IOMMU6; IOMMU-SPEC 4, 5.3, 6, 7.4, 11.2 and the amendment of 2026-11-26): `iodomain_create`, `iodomain_map`,
//! `iodomain_unmap`, `iodomain_destroy`, `iodomain_fault_read` and `vmo_create_dma_in`, over the machine's locks (`IoEnv`).
//!
//! Each call is a sequence of critical sections in the order 11.2 fixes, never one held across a wait: `OBJ` (the handles, with the
//! memory locks `VMO`, the ledger's gate and the frame guard inside it for the hold and the charge), then the domain's `IODOM` (ODV4: the frame guard
//! for table frames, and the unit's `IOMMU` inside it only to submit commands), once per `RANGE_STEP` pages of work (OD168), then the fence waited for
//! with **no lock held** (a look at `PUSHED` and the IOMMU's head: `IoEnv::fence_seen`), then `IODOM` again (complete), then the memory locks for
//! the release (the hold dropped, the record's frames and charge settled). Neither `IODOM` nor `IOMMU` is held when `VMO`, the ledger's gate or
//! `OBJ` is taken. The kernel and the host tests (`ksys/tests/iodomain_calls.rs`, with the simulated IOMMU) run the same code.

use crate::Handles;
use crate::Reply;
use abi::iodomain as io;
use abi::rights::{DomainRights, Rights, VmoRights};
use abi::status::Status;
use abi::Handle;
use iommucore::iopt::Access;
use iommucore::iova::Spare;
use iommucore::{PhysMem64, Regs, TableFrames};
use kcore::aspace::{IoHoldError, VmoError, VmoKind, Vmos};
use kcore::frame::{FrameDb, Pfn};
use kcore::handle::HandleTable;
use kcore::hview::Lookup;
use kcore::iodomain::{
    self as iod, Destroying, DomDir, DomainId, Fence, Io, IoDomains, IoError, IoFrames, MapFailed,
    MapStep, Mapped, Pending, Record, Released, Ticket, UnmapStep, RANGE_STEP,
};
use kcore::iovec::{Attached, DomainCursor, Harts, MoveError, Moved, RState, Vectors};
use kcore::ipc::hot;
use kcore::ipc::{self, HotError, KObj, Kobjs, Quota, VectorRef};
#[allow(unused_imports)]
use kcore::job::JobsAt;
use kcore::job::{JobId, Jobs, Own, Payer};
use kcore::msiid::MsiIds;
use kcore::observe::View;
use kcore::pagetable::PhysMem;
use kcore::vmofam::MemAccess;

/// What a section of a call sees (ODV3, section 1: no `OBJ0`, no `HT`): a [`View`] of the registry with the call's answer (each `kcore::ipc_dev` function takes it, and
/// each object is taken under its own lock, `OBJ`), the caller's handle table (`ht`: a lookup takes no lock, `Lookup::get`, OD276; a handle is made only in
/// [`IoEnv::create`]'s stretch of the caller's `HT`, never in this section), the caller's job, and the memory (a family at a time, T305 B, the job ledger and the frames).
pub struct IoObj<'a, M: PhysMem> {
    pub v: View<'a, KObj>,
    pub ht: Handles<'a>,
    /// The caller's job (pays for the caller's handles and objects).
    pub job: JobId,
    /// The VMOs (a family at a time, T305 B), the job ledger and the frames.
    pub mem: &'a mut dyn MemAccess<M>,
}

/// What the interrupt side of a call sees (IOMMU7, IOMMU-SPEC 11.1 and 11.2): the interrupt identities and the vector routes (`AIA`, held by the machine for the section),
/// the harts' interrupt files, the job ledger (a gate at each charge or credit), and, for a call, a [`View`] of the registry and the caller's table (ODV3: **no `HT`** is
/// held for the section, a lookup takes none, and a handle is never made under `AIA`, H4).
pub struct IrqCtx<'a> {
    /// The registry's view, for a call's closure (`None` in the device worker's environment, which has no caller: ODV1. Nothing the worker runs reads it).
    pub v: Option<View<'a, KObj>>,
    pub caller: Option<(Handles<'a>, JobId)>,
    pub jobs: &'a mut dyn JobsAt,
    pub ids: &'a mut MsiIds,
    pub vecs: &'a mut Vectors,
    pub harts: &'a mut dyn Harts,
}

/// The machine under the device-domain calls: its locks, each a closure run with exactly those held, its clock and its console.
pub trait IoEnv {
    /// The memory of the frame database (`Mm`).
    type M: PhysMem;
    /// The memory the IOMMU reads (its structures, through the direct map).
    type P: PhysMem64;
    /// The IOMMU's registers.
    type R: Regs;
    /// The directory of the domains' cells (ODV4: each cell's `IODOM` lock).
    type D: DomDir;
    /// A section over the call's objects (each under its own lock, taken as `f` reaches it) and the memory locks, `VMO`, the ledger's gate and `FRAME`, as `f` reaches
    /// them: **no `OBJ0`, no `HT` held** (a handle is made in [`IoEnv::create`]'s stretch of `HT`). `None` (and `f` not run) when there is no caller (the device
    /// worker's environment: BAD_STATE).
    fn obj<T>(&mut self, f: impl FnOnce(IoObj<'_, Self::M>) -> T) -> Option<T>;
    /// One object of the caller's and its handle, **made the hot way** (ODV3, section 1; `kcore::ipc_hot`): a section of its own, with nothing else of the call held.
    /// The room (a vacant slot) is made before any lock; then the caller's `HT` (and one epoch pin: SW1) for `hot`, which makes the object, charged to `payer`,
    /// and inserts its handle; `OBJ` and the ledger's gate are taken inside, as the order allows. When `hot` answers [`HotError::Full`] (a full table, the cap,
    /// the lists' room, a collector trigger, a room that could not be made), `full` makes it over the call's registry and charge (ORG4's room path: it settles what
    /// is owed and answers in the full path's order, QUOTA or NO_MEMORY for want of room, which the kernel's `room_decide` waits a pass for and the call is made
    /// again), never in a section on the full path. No `AIA`, `IOMMU` or memory-family lock is held while it runs. `None` when there is no caller.
    fn create<R>(
        &mut self,
        payer: Payer,
        hot: impl FnOnce(
            &mut View<'_, KObj>,
            &mut HandleTable,
            &mut hot::CreateRoom<'_>,
            &mut dyn JobsAt,
        ) -> Result<R, HotError>,
        full: impl FnOnce(&mut Kobjs, &mut HandleTable, &mut Quota) -> Result<R, Status>,
    ) -> Option<Result<R, Status>>;
    /// Close the caller's handle `h` if it still names `obj` (a grant's object the attach refused, P14 (ii) step 3): a stretch of the caller's `HT` of its own,
    /// the close's path (`handle_close`'s, no `OBJ0`). A handle that is gone, or that a sibling thread's close and a new object reused, is left alone.
    fn close_new(&mut self, h: Handle, obj: kcore::object::ObjId);
    /// `obj`, with the store's steps ([`Io`]: each takes its domain's `IODOM`, and `IOMMU` inside it only to submit, and lets them go) for `f` (no memory lock:
    /// the fault signal is changed in the same section as the ring, 7.4). An object is taken before a step or after it (OSP4 part 2: the object locks come
    /// before `IODOM` and `IOMMU`). `None` as `obj`.
    fn obj_iommu<T>(
        &mut self,
        f: impl FnOnce(&mut View<'_, KObj>, &dyn Lookup, &Self::P, &mut Io<'_, Self::D, Self::R>) -> T,
    ) -> Option<T>;
    /// The memory locks (a VMO family's, the ledger's gate and `FRAME`, as `f` reaches them: T305 B).
    fn mem<T>(&mut self, f: impl FnOnce(&mut dyn MemAccess<Self::M>, &Self::P) -> T) -> T;
    /// `FRAME` only.
    fn frame<T>(&mut self, f: impl FnOnce(&mut FrameDb, &mut Self::M, &Self::P) -> T) -> T;
    /// The store's steps (ODV4): each method of [`Io`] is one hold of its domain's `IODOM`, with `IOMMU` taken inside it only to submit (or for the unit's own
    /// state), or one hold of `IOMMU` alone for a unit step; nothing is held between two. The frame guard (table frames) for the section.
    fn iommu<T>(
        &mut self,
        f: impl FnOnce(&mut Io<'_, Self::D, Self::R>, &Self::P, &mut FrameDb) -> T,
    ) -> T;
    /// A look at fence `t` with **no lock** (ODV4, IOMMU-SPEC 6.4: `IoShared::fence_look` over `PUSHED`, then `cqh` and `cqcsr`).
    fn fence_seen(&mut self, t: Ticket) -> Fence;
    /// The command queue's progress, read with no lock: (`PUSHED`, `cqh`). A full queue is tried again only after it moved.
    fn cq_stamp(&mut self) -> (u64, u32);
    /// May a grant's or a move's step of route `v` go on, as the route's and the identities' words say with **no lock** (ODV4:
    /// `kcore::iovec::RouteWords::aim_ready`; `idle`: and no other move of it is in flight)? True on a machine without interrupt identities.
    fn aim_ready(&self, v: VectorRef, idle: bool) -> bool;
    /// Is a move of route `v` in flight (`kcore::iovec::RouteWords::moving`; no lock)? False on a machine without interrupt identities.
    fn aim_busy(&self, v: VectorRef) -> bool;
    /// Is `device_id` one the tree's `iommu-map` covers (4.2)?
    fn device_ok(&self, device_id: u64) -> bool;
    /// Has the caller's process been told to end (`process_kill`, a fault in a sibling thread; the kernel's `killed` word, read with no lock)? A call that has made something
    /// only for it that nothing published yet gives it back instead of publishing (`vmo_create_dma_in`'s build, ODV3 P13). The process's table outlives the call either way
    /// (traced through the kernel's `user::lifecycle`: a kill only marks the process and wakes its threads; `teardown`, the one place the process's record and its
    /// table leave the process table (`teardown_take`), runs from the `leave` of its last live thread or from `finish` once `threads_alive` is 0, and the calling
    /// thread is live until its own `leave`, after this call returns), so a call that goes on is not unsafe, only wasted: a handle made after this look, in a table
    /// that is then drained by the teardown, is closed with it.
    fn caller_killed(&self) -> bool;
    /// The `time` counter, and `IOMMU_FENCE_BOUND` in its ticks (6.4).
    fn now(&self) -> u64;
    fn fence_bound(&self) -> u64;
    /// Between two looks at a fence, and between the steps of a long call (no lock is held: an interrupt window, OD168).
    fn relax(&mut self);
    /// A fence did not complete within the bound or the queue failed: count it and say so (6.4), naming the device.
    fn fence_timeout(&mut self, device: Option<u32>);
    /// `OBJ` with the interrupt side, and the ledger's gate around each charge or credit (`IrqCtx::jobs`, IOMMU7). `None` (and `f` not run) on a machine
    /// without interrupt identities.
    fn irq<T>(&mut self, f: impl FnOnce(IrqCtx<'_>, &Self::P) -> T) -> Option<T>;
    /// `irq`, with the store's steps ([`Io`]: `AIA`, then a domain's `IODOM`, then `IOMMU` inside it to submit) and the frame guard (an interrupt file's
    /// frame) taken at the first reach of `f`'s [`FramesAt`]. A charge is taken with the frame guard let go (OSP4 part 2: the ledger's gate before it).
    fn irq_iommu<T>(
        &mut self,
        f: impl FnOnce(IrqCtx<'_>, &Self::P, &mut Io<'_, Self::D, Self::R>, &mut dyn FramesAt) -> T,
    ) -> Option<T>;
    /// Deferred work is pending for the device worker (a destruction begun, a vector revoked or placed again, a retire that ended a route): queue its item and
    /// kick it. Legal in any context, takes no lock and allocates nothing (ODV1, `deferred::DEVICE`).
    fn queue_device_work(&mut self);
    /// How many routes of given-up vectors are owed their give-back (identities to retire, charges to credit): read with no lock, so no take of the interrupt table's is
    /// on a call's path for it (`Vectors::owed_gauge`). 0 on a machine without interrupt identities.
    fn vec_owed(&self) -> u64;
    /// How many items or destructions the device worker has completed (a count that only grows): a caller that must wait for it reads this **before** it
    /// looks at what it waits for.
    fn device_completions(&self) -> u64;
    /// Sleep until [`IoEnv::device_completions`] differs from `seen`, lending the worker the caller's priority (the lift): no refusal and no spin. The
    /// worker is made to look at the store first, so a completion follows.
    /// `within_ns` bounds it (a wait on the clock's nanoseconds; `u64::MAX`: unbounded, a destruction is finite): a grant that waits for a retire a hart may never make passes one.
    fn wait_device_completion(&mut self, seen: u64, within_ns: u64);
    /// A destruction ended on a call's own path (a claimed one: `iodomain_destroy`'s): tell the callers waiting for the device worker's completions.
    fn destruction_ended(&mut self);
    /// How many vector moves have ended (a count that only grows, apart from the completions: a move is no progress of a destruction or a give-back): a
    /// caller that must wait for one reads this **before** it looks at the route.
    fn move_ends(&self) -> u64;
    /// Sleep until [`IoEnv::move_ends`] differs from `seen`, for `within_ns` at most, lending the device worker (a mover it may be) the caller's priority.
    fn wait_move_end(&mut self, seen: u64, within_ns: u64);
    /// A move of a vector ended (`retarget`, on every path): wake the callers waiting for one.
    fn note_move_end(&mut self);
    /// The domain whose object `tag` names has ended its destruction, its vectors' identities and charges included: raise TERMINATED on the object (an
    /// object that is gone is not an error). Takes no `OBJ0`.
    fn terminated(&mut self, tag: [u64; 2]);
}

/// The frame guard for a section of [`IoEnv::irq_iommu`]: taken at the first [`FramesAt::db`] and let go by [`FramesAt::let_go`] (a later reach takes it
/// again) or at the section's end. The ledger's gate is never taken while it is held.
pub trait FramesAt {
    /// The frame database, its guard taken if it is not held.
    fn db(&mut self) -> &mut FrameDb;
    /// Let the guard go, if it is held.
    fn let_go(&mut self);
}

/// Table frames from the frame database, zeroed through the IOMMU's view of memory (inside `FRAME`).
pub struct DbFrames<'a, P: PhysMem64> {
    pub db: &'a mut FrameDb,
    pub mem: &'a P,
}

/// The frames the IOMMU's structures hold that the store took through [`DbFrames`]: domains' roots, page tables, MSI tables and interrupt files,
/// and the pages of the device directory below its root (T294: the frame ledger's term for them). Changed with the allocation, under `FRAME`.
static IO_FRAMES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// [`IO_FRAMES`].
pub fn io_frames() -> u64 {
    IO_FRAMES.load(core::sync::atomic::Ordering::Acquire)
}

fn io_frames_add(n: u64) {
    IO_FRAMES.fetch_add(n, core::sync::atomic::Ordering::AcqRel);
}

fn io_frames_sub(n: u64) {
    IO_FRAMES.fetch_sub(n, core::sync::atomic::Ordering::AcqRel);
}

impl<P: PhysMem64> DbFrames<'_, P> {
    fn zero(&self, pa: u64, frames: u64) {
        let mut at = pa;
        let end = pa.saturating_add(frames.saturating_mul(4096));
        while at < end {
            self.mem.write(at, 0);
            at = at.saturating_add(8);
        }
    }
}

impl<P: PhysMem64> TableFrames for DbFrames<'_, P> {
    fn alloc(&mut self) -> Option<u64> {
        let pa = self.db.alloc()?.checked_mul(4096)?;
        self.zero(pa, 1);
        io_frames_add(1);
        Some(pa)
    }
    fn free(&mut self, pa: u64) {
        let freed = self.db.dec(pa / 4096);
        debug_assert!(freed.is_ok(), "a table frame the store allocated");
        if freed.is_ok() {
            io_frames_sub(1);
        }
    }
}

impl<P: PhysMem64> IoFrames for DbFrames<'_, P> {
    fn alloc_root(&mut self) -> Option<u64> {
        let pa = self
            .db
            .alloc_contiguous(iod::ROOT_FRAMES as usize)?
            .checked_mul(4096)?;
        self.zero(pa, iod::ROOT_FRAMES);
        io_frames_add(iod::ROOT_FRAMES);
        Some(pa)
    }
    fn free_root(&mut self, pa: u64) {
        for i in 0..iod::ROOT_FRAMES {
            let freed = self.db.dec((pa / 4096).saturating_add(i));
            debug_assert!(freed.is_ok(), "a root the store allocated");
            if freed.is_ok() {
                io_frames_sub(1);
            }
        }
    }
    fn alloc_msi(&mut self) -> Option<u64> {
        let pa = self
            .db
            .alloc_contiguous(iod::MSI_FRAMES as usize)?
            .checked_mul(4096)?;
        self.zero(pa, iod::MSI_FRAMES);
        io_frames_add(iod::MSI_FRAMES);
        Some(pa)
    }
    fn free_msi(&mut self, pa: u64) {
        for i in 0..iod::MSI_FRAMES {
            let freed = self.db.dec((pa / 4096).saturating_add(i));
            debug_assert!(freed.is_ok(), "an MSI table the store allocated");
            if freed.is_ok() {
                io_frames_sub(1);
            }
        }
    }
}

/// The IOMMU's own frames (T255, OD216): the device directory's pages and the domains' interrupt files are charged to the kernel's own account
/// against the commit (`kcore::job::Own::Io`), as NT charges the pool it takes them from. The store takes and frees them inside the locks
/// under which no job is charged (`IOMMU`, `FRAME`), so the calls that may take them count the single frames the store took and gave back through this
/// wrapper and settle the charge inside the ledger's gate: a create prepays the directory pages a write can link ([`DIR_PREPAY`]) and keeps what it took; a
/// grant takes a file frame only when the commit has room for one (`budget`, else the store's own NO_MEMORY); a revoke credits what it freed.
/// Roots (`alloc_root`) and MSI tables (`alloc_msi`) are a domain's, paid by its job, and not counted.
struct Counted<'f, 'a, P: PhysMem64> {
    inner: &'f mut DbFrames<'a, P>,
    /// single frames taken less single frames given back
    net: i64,
    /// single frames it may still take
    budget: u64,
}

impl<'f, 'a, P: PhysMem64> Counted<'f, 'a, P> {
    fn new(inner: &'f mut DbFrames<'a, P>, budget: u64) -> Self {
        Counted {
            inner,
            net: 0,
            budget,
        }
    }
}

impl<P: PhysMem64> TableFrames for Counted<'_, '_, P> {
    fn alloc(&mut self) -> Option<u64> {
        if self.budget == 0 {
            return None;
        }
        let pa = self.inner.alloc()?;
        self.budget = self.budget.saturating_sub(1);
        self.net = self.net.saturating_add(1);
        Some(pa)
    }
    fn free(&mut self, pa: u64) {
        self.inner.free(pa);
        self.net = self.net.saturating_sub(1);
    }
}

impl<P: PhysMem64> IoFrames for Counted<'_, '_, P> {
    fn alloc_root(&mut self) -> Option<u64> {
        self.inner.alloc_root()
    }
    fn free_root(&mut self, pa: u64) {
        self.inner.free_root(pa)
    }
    fn alloc_msi(&mut self) -> Option<u64> {
        self.inner.alloc_msi()
    }
    fn free_msi(&mut self, pa: u64) {
        self.inner.free_msi(pa)
    }
}

/// The directory pages one write of a device context can link at most (a three-level directory: its middle and leaf pages), prepaid to the
/// kernel's own account by a create.
const DIR_PREPAY: u64 = 2;

/// Settle the kernel's own IOMMU charge after a call whose store work took `net` single frames more than it gave back, `prepaid` of which were
/// charged before (the caller inside the ledger's gate). A positive balance is within what was prepaid (a grant's file frame, a create's directory pages) or,
/// for a create, its store work's own; a negative one is frames freed.
fn settle_own_io(jobs: &Jobs, prepaid: u64, net: i64) {
    let kept = u64::try_from(net).unwrap_or(0);
    let freed = u64::try_from(net.saturating_neg()).unwrap_or(0);
    if kept > prepaid {
        // (beyond the prepaid: not reached for a grant, whose budget is what it prepaid)
        let more = kept.saturating_sub(prepaid);
        let charged = jobs.charge_own(Own::Io, more);
        debug_assert!(
            charged.is_ok(),
            "an IOMMU frame the commit was checked to fit"
        );
    } else {
        jobs.credit_own(Own::Io, prepaid.saturating_sub(kept));
    }
    jobs.credit_own(Own::Io, freed);
}

fn err(s: Status) -> Reply {
    Err((s, None, None))
}

fn io_status(e: IoError) -> Status {
    match e {
        IoError::InvalidArgs => Status::InvalidArgs,
        IoError::BadState => Status::BadState,
        IoError::NoMemory | IoError::NotDone => Status::NoMemory,
    }
}

/// The handle errors come in their kinds' order whichever handle has them (4.2, 4.3): every BAD_HANDLE, then WRONG_TYPE, then
/// ACCESS_DENIED.
fn first_error(errors: &[Option<Status>]) -> Option<Status> {
    let rank = |s: Status| match s {
        Status::BadHandle => 0,
        Status::WrongType => 1,
        Status::AccessDenied => 2,
        _ => 3,
    };
    errors.iter().flatten().copied().min_by_key(|&s| rank(s))
}

/// A wait for one fence, and how to queue its commands again (`Fence::Unqueued`).
enum Waiter {
    Create(DomainId, Ticket),
    Map(DomainId, Mapped),
    Unmap(Pending),
    Destroy(Destroying),
    /// A vector's grant, move or revoke (IOMMU7): the vector's own ticket, which the store keeps (`vector_ticket`).
    Vector(DomainId, u16, Ticket),
}

impl Waiter {
    /// The ticket it waits for.
    fn ticket(&self) -> Ticket {
        match self {
            Waiter::Create(_, t) => *t,
            Waiter::Map(_, m) => m.ticket,
            Waiter::Unmap(p) => p.ticket(),
            Waiter::Destroy(x) => x.ticket(),
            Waiter::Vector(_, _, t) => *t,
        }
    }

    /// Its commands queued again (an `Unqueued` ticket: the queue was full), one hold of its domain's `IODOM` with `IOMMU` inside: `Waiting` with the new
    /// ticket, `Unqueued` if the queue is still full, `Done` if nothing is left to wait for.
    fn requeue<D: DomDir, R: Regs, P: PhysMem64>(
        &mut self,
        s: &mut Io<'_, D, R>,
        mem: &P,
    ) -> Fence {
        match self {
            Waiter::Create(d, t) => s.requeue_create(mem, *d, t),
            Waiter::Map(d, m) => s.requeue_map(mem, *d, m),
            Waiter::Unmap(p) => s.requeue_unmap(mem, p),
            Waiter::Destroy(x) => s.requeue_destroy(mem, x),
            Waiter::Vector(d, k, t) => s.requeue_vector(mem, *d, *k, t),
        }
    }

    fn domain(&self) -> DomainId {
        match self {
            Waiter::Create(d, _) | Waiter::Map(d, _) => *d,
            Waiter::Unmap(p) => p.range().0,
            Waiter::Destroy(x) => x.domain(),
            Waiter::Vector(d, _, _) => *d,
        }
    }
}

/// Wait for a fence with **no lock** (ODV4: `IoEnv::fence_seen`, a look at `PUSHED` and `cqh`), bounded by `IOMMU_FENCE_BOUND` (6.4); false if it did not
/// complete (counted and reported: the caller leaks what it guarded). A full queue is not a failure: the commands are queued again within the same bound,
/// under the domain's lock and `IOMMU`, but only after `PUSHED` or `cqh` moved since the last try (room appears only when the IOMMU consumed something), so a
/// full queue costs one take per command the IOMMU retires, not one per look.
fn wait<E: IoEnv>(e: &mut E, w: &mut Waiter) -> bool {
    let t0 = e.now();
    let bound = e.fence_bound();
    let mut tried: Option<(u64, u32)> = None;
    loop {
        // (the clock is read before the look: a thread held off between the look and the clock does not time out a fence that completed)
        let expired = e.now().wrapping_sub(t0) > bound;
        // (the negative control of the lock counts, `iodomain_calls`: each look under the unit's lock again, as before ODV4)
        #[cfg(feature = "fault-fence-look-locked")]
        let _ = e.iommu(|s, _, _| s.poll(w.ticket()));
        let f = match e.fence_seen(w.ticket()) {
            Fence::Unqueued => {
                let stamp = e.cq_stamp();
                if tried == Some(stamp) {
                    Fence::Unqueued
                } else {
                    tried = Some(stamp);
                    e.iommu(|s, mem, _| w.requeue(s, mem))
                }
            }
            f => f,
        };
        match f {
            Fence::Done => return true,
            Fence::Waiting | Fence::Unqueued if !expired => e.relax(),
            _ => {
                let d = w.domain();
                let device = e.iommu(|s, _, _| s.device_of(d));
                e.fence_timeout(device);
                return false;
            }
        }
    }
}

/// Frames `mark` reads per hold of the memory locks: half a `RANGE_STEP`, so its buffer fits the frame's stack budget (KT13).
const MARK_STEP: u64 = RANGE_STEP / 2;

/// Pin (or unpin) the frames of `pages` pages of `vmo` from `first` as named by a device mapping, `MARK_STEP` frames per hold of the memory locks
/// (T323: a device reaches these frames until its mapping's removal is fenced, so they are **pinned** for as long: reclaim never takes one, and
/// whatever else happens to the VMO the frame stays allocated, `kcore::frame`'s pins). In debug builds the frames are also marked as named by a
/// device mapping, which the frame database's `dec` asserts is never freed (IO3): the mark stays the check, the pin is the rule.
fn mark<E: IoEnv>(e: &mut E, vmo: kcore::aspace::VmoRef, first: u64, pages: u64, on: bool) {
    let mut done = 0u64;
    while done < pages {
        let n = (pages.saturating_sub(done)).min(MARK_STEP);
        e.mem(|m, _| {
            let f = m.fam(vmo);
            let (mm, vmos) = (f.mm, f.vmos);
            let mut buf = [0 as Pfn; MARK_STEP as usize];
            let Some(out) = buf.get_mut(..usize::try_from(n).unwrap_or(0)) else {
                return;
            };
            if vmos.io_frames(vmo.id, first.saturating_add(done), out) {
                for &pfn in out.iter() {
                    if on {
                        // (a pin fails only for a free frame, which a DMA VMO's never is while it is mapped, or at 2^32 references of one frame, which the
                        // quotas on objects and mappings keep out of reach (M3): there is nothing to undo for the caller)
                        let pinned = mm.db.pin(pfn);
                        debug_assert!(pinned.is_ok(), "a DMA VMO's frame is allocated");
                        #[cfg(debug_assertions)]
                        mm.db.io_mark(pfn);
                    } else {
                        #[cfg(debug_assertions)]
                        mm.db.io_unmark(pfn);
                        // (the VMO's hold, dropped after this, keeps the frame: the pin's reference is never the last)
                        let unpinned = mm.db.unpin(pfn);
                        debug_assert_eq!(
                            unpinned,
                            Ok(false),
                            "a DMA VMO's frame outlives its mapping"
                        );
                    }
                }
            }
        });
        done = done.saturating_add(n);
        if done < pages {
            e.relax(); // (between steps, with no lock held: OD168)
        }
    }
}

/// 6.1 step 4 for a record whose fence has completed: its frames unmarked, its hold dropped (which may free the VMO's frames), its table
/// frames freed and its charges credited. Allocates nothing.
fn release<E: IoEnv>(e: &mut E, rel: Released) {
    mark(e, rel.vmo(), rel.vmo_page(), rel.pages(), false);
    e.mem(|m, p| {
        let f = m.fam(rel.vmo());
        let released = f.vmos.release(f.mm, f.jobs, rel.vmo().id);
        debug_assert!(released.is_ok(), "a mapping holds its VMO");
        rel.settle(
            p,
            &mut DbFrames {
                db: &mut f.mm.db,
                mem: p,
            },
            f.jobs.ledger(),
        );
    });
}

/// Drop the call's own use of a job (taken so that the job outlives the call's charges).
fn release_job<E: IoEnv>(e: &mut E, job: JobId) {
    e.mem(|m, _| m.jobs().release(job));
}

/// Wait until no notice or acknowledgement is inside a vector file's operation (a frame of its own: KT13).
#[inline(never)]
fn wait_readers_gone<E: IoEnv>(e: &mut E) {
    while e.irq(|c, _| c.vecs.words().quiet()) == Some(false) {
        e.relax();
    }
}

/// 6.3 steps 2 to 4 for a destruction whose step 1 is done: the fence waited for with no lock held, then the domain out of the store
/// (constant work under `IOMMU`), then its records released and its tables freed a step at a time with no `IOMMU` (nothing can walk them
/// after the fence), then its charge. A fence that does not complete leaks the domain (6.4).
fn finish_destroy<E: IoEnv>(e: &mut E, x: Destroying) {
    let mut w = Waiter::Destroy(x);
    if !wait(e, &mut w) {
        let Waiter::Destroy(x) = w else { return };
        destroy_leak(e, &x);
        return;
    }
    let Waiter::Destroy(x) = w else { return };
    let Some(mut det) = destroy_detach(e, &x) else {
        return;
    };
    // (a notice or an acknowledgement that read a route's word before the routes ended is still inside its file operation: the files are freed after it, ODV2)
    wait_readers_gone(e);
    // (the release in steps, with an interrupt window between them: OD168)
    while let Some(rel) = det.next_record() {
        release(e, rel);
        e.relax();
    }
    // (the allocator's chunks, a slice at a time, with no lock held: a domain that mapped a great deal has made many)
    while !det.iova_step(IOVA_FREE_SLICE) {
        e.relax();
    }
    // (and the vectors cleared `DISABLE_SLICE` a hold: each hold does a step of both, and the interrupt window follows)
    while !e.frame(|db, _, p| {
        let tables = det.step(p, &mut DbFrames { db, mem: p });
        det.vectors_step(p) && tables
    }) {
        e.relax();
    }
    let tag = det.tag();
    let strays = e.mem(|m, p| {
        let (jobs, mm) = m.jobs_mm();
        let jobs = jobs.ledger();
        let (strays, files) = det.finish_counted(
            p,
            &mut DbFrames {
                db: &mut mm.db,
                mem: p,
            },
            jobs,
        );
        // (the interrupt files' frames are the kernel's own charge, which the grants that took them charged: T255)
        jobs.credit_own(Own::Io, files);
        strays
    });
    // (atomics: no lock)
    e.iommu(|s, _, _| {
        s.sh.count_strays(strays);
        s.sh.destroy_released()
    });
    ended(e, x.domain(), tag);
}

/// The allocator's chunks one slice of a destruction frees (each a heap free, with no lock held).
const IOVA_FREE_SLICE: u32 = 64;

/// A destruction whose fence did not complete (6.4): the domain is leaked with its vectors (IO8: their identities are never retired, an entry may stay
/// cached), and it is ended all the same: nothing more will be done for it, and no route of it is left to wait for. A frame of its own (KT13).
#[inline(never)]
fn destroy_leak<E: IoEnv>(e: &mut E, x: &Destroying) {
    let abandoned = e.irq_iommu(|_, _, s, _| {
        let tag = s.tag_of(x.domain());
        if s.destroy_abandon(x) {
            return tag;
        }
        None
    });
    // (a machine without interrupt identities has no routes to leak: the store's abandon alone)
    let abandoned = match abandoned {
        Some(t) => t,
        None => e.iommu(|s, _, _| {
            let tag = s.tag_of(x.domain());
            if s.destroy_abandon(x) {
                return tag;
            }
            None
        }),
    };
    if let Some(tag) = abandoned {
        // (the routes the domain's destruction did not end are leaked `ROUTE_SLICE` a hold of `AIA`, with a preemption point between two)
        let mut cursor = DomainCursor::default();
        while e.irq_iommu(|c, mem, _, _| c.vecs.domain_leaked_step(mem, x.domain(), &mut cursor))
            == Some(true)
        {
            e.relax();
        }
        ended(e, x.domain(), tag);
    }
}

/// 10.6 step 4, once the destruction's fence is done (no entry of the domain names an identity any more, cached or not): the domain leaves its slot (one hold of
/// its `IODOM`, with `IOMMU` once inside it for the soft-context id, the slot and the index) and the vectors' routes end and their identities are retired, in the
/// same section of `AIA`, before the files are freed. `None`: another thread completed or abandoned it, or the store could not (then it is ended all the same,
/// so no waiter sleeps for ever on a claimed domain). A frame of its own (KT13).
#[inline(never)]
fn destroy_detach<E: IoEnv>(e: &mut E, x: &Destroying) -> Option<iod::Detached> {
    // (the routes end `ROUTE_SLICE` a hold of `AIA`, a preemption point between two, while the domain is still the store's, detaching, its fence done: nothing grants
    // against it, and the files are freed after, in the same destruction: IOL5)
    /// What one hold did.
    enum Hold {
        More,
        Took(Result<Option<(iod::Detached, [u64; 2])>, kcore::iodomain::IoError>),
    }
    let mut cursor = DomainCursor::default();
    let t = loop {
        match e.irq_iommu(|c, _, s, _| {
            if s.destroy_done(x)
                && c.vecs
                    .domain_gone_step(c.ids, c.harts, x.domain(), &mut cursor)
            {
                return Hold::More;
            }
            Hold::Took(s.destroy_take(x))
        }) {
            Some(Hold::More) => e.relax(),
            Some(Hold::Took(t)) => break t,
            None => break e.iommu(|s, _, _| s.destroy_take(x)),
        }
    };
    match t {
        Ok(Some((d, _))) => Some(d),
        Ok(None) => None,
        Err(_) => {
            // (not done after all: the device worker's destruction goes back in its set for a later unit; a call's own is ended all the same, so no waiter
            // sleeps for ever on it)
            if e.iommu(|s, _, _| s.keep_dying(x.domain())) {
                e.queue_device_work();
            } else {
                // (a call's own: nothing more will be done for it, so it is abandoned (leaked and counted, its routes with it) and ended, rather than left
                // detaching for ever)
                destroy_leak(e, x);
            }
            None
        }
    }
}

/// The domain's destruction is over on the store's side (ODV1, IOMMU-SPEC 4.1 `TERMINATED`): when no vector of it is left to retire and credit, its object is
/// TERMINATED now; otherwise the device worker raises it when it gives back the last vector's charge (`Vectors::domain_released`: whichever ends last
/// raises it, exactly once), and is asked to look. Then the callers waiting for the worker's completions are woken.
fn ended<E: IoEnv>(e: &mut E, d: DomainId, tag: [u64; 2]) {
    match e.irq(|c, _| c.vecs.domain_released(d, tag)) {
        Some(None) => e.queue_device_work(),
        Some(Some(t)) => raise_terminated(e, t),
        None => raise_terminated(e, tag),
    }
    e.destruction_ended();
}

/// TERMINATED on the object `tag` names (a domain made before its object was named has none to raise it on).
fn raise_terminated<E: IoEnv>(e: &mut E, tag: [u64; 2]) {
    if tag != [0; 2] {
        e.terminated(tag);
    }
}

/// 6.3 step 1 in holds (IOL5; IOMMU-SPEC 10.6 orders the steps, the enable bits cleared before the fence, and does not ask for one hold): the first hold makes the
/// domain `Detaching` (maps, grants and moves are refused from here on); then the enable bits of its granted vectors are cleared 64 vectors a hold, a preemption point
/// between two (no lock is held there: `relax`); the last hold writes the device's context to the quarantine state and queues the invalidations and the fence. With
/// `claim` the caller finishes the destruction itself. `None`: the domain is already being destroyed or gone. Allocates nothing.
fn destroy_in_holds<E: IoEnv>(e: &mut E, d: DomainId, claim: bool) -> Option<Destroying> {
    /// What one hold did.
    enum Hold {
        Refused,
        More,
        Done(Option<Destroying>),
    }
    let (mut began, mut cursor) = (false, 0u32);
    loop {
        // (one site: the first hold begins, the next ones clear the enable bits, the last, which finds none left, writes the quarantine)
        let hold = e.iommu(|s, mem, _| {
            if !began {
                return if s.destroy_begin(d, claim) {
                    Hold::More
                } else {
                    Hold::Refused
                };
            }
            if s.disable_step(mem, d, &mut cursor) {
                Hold::More
            } else {
                Hold::Done(s.destroy_quarantine(mem, d))
            }
        });
        match hold {
            Hold::Refused => return None,
            Hold::Done(x) => return x,
            Hold::More => {
                began = true;
                e.relax();
            }
        }
    }
}

/// Destroy a domain now and wait for it (a create that cannot finish).
fn destroy_now<E: IoEnv>(e: &mut E, d: DomainId) {
    if let Some(x) = destroy_in_holds(e, d, true) {
        finish_destroy(e, x);
    }
}

/// Complete up to `max` of the destructions whose step 1 was done under another lock (a handle close, a process's teardown: 6.3), with no lock held, and
/// say how many were. The device worker's step (`device_unit`); a destruction a call began itself (`iodomain_destroy`: claimed) is that call's.
fn drain_destructions<E: IoEnv>(e: &mut E, max: usize) -> usize {
    let mut n = 0;
    while n < max {
        let Some(x) = e.iommu(|s, _, _| s.next_detaching()) else {
            break;
        };
        finish_destroy(e, x);
        n = n.saturating_add(1);
    }
    n
}

/// The last handle of a device domain went (the object's destruction, with no lock held): 6.3 step 1 in holds of the domain's `IODOM` (`IOMMU` inside the last, once),
/// which allocate nothing and wait for nothing, with a preemption point between two (IOL5). The caller drops the object's use of its job and queues the device worker's
/// item, which completes the destruction (ODV1: nothing waits for it on any call's tail).
pub fn iodomain_closed<E: IoEnv>(e: &mut E, domain: u64) {
    let _ = destroy_in_holds(e, DomainId::from_raw(domain), false);
}

/// [`IoEnv::create`]'s one implementation (the kernel's environment, its `interrupt_create` and `resource_dtb`, and the host's run it): the room made **before any
/// lock**, then one stretch of the caller's `HT` with an epoch pin (SW1: the object is made and its handle inserted in the same pin) for `hot`; on [`HotError::Full`]
/// (or no room), `full` over `objs` in a stretch of `HT` of its own (the full path of a call with no `OBJ0`, ORG4). Whether the full path ran, with the answer.
#[inline(never)]
pub fn make_object<R>(
    objs: &mut Kobjs<'_>,
    handles: &mut Handles<'_>,
    jobs: &mut dyn JobsAt,
    hot: impl FnOnce(
        &mut View<'_, KObj>,
        &mut HandleTable,
        &mut hot::CreateRoom<'_>,
        &mut dyn JobsAt,
    ) -> Result<R, HotError>,
    full: impl FnOnce(&mut Kobjs, &mut HandleTable, &mut Quota) -> Result<R, Status>,
    payer: Payer,
) -> (Result<R, Status>, bool) {
    if let Ok(mut room) = hot::CreateRoom::one(objs.registry_for_call().shared()) {
        // (`HT`, then the pin inside it, as the hot creations take them: `hot.rs`'s `create_locked`)
        match handles.with_table_mut(|t| {
            let _pin = klock::kdomain::pin();
            hot(&mut objs.view(), t, &mut room, &mut *jobs)
        }) {
            Ok(x) => return (Ok(x), false),
            Err(HotError::Status(s)) => return (Err(s), false),
            Err(HotError::Full(_) | HotError::TooSmall { .. }) => {}
        }
    }
    (
        handles.with_table_mut(|t| full(objs, t, &mut Quota::new(jobs, payer))),
        true,
    )
}

/// [`IoEnv::close_new`]'s one implementation: under the caller's `HT`, `h` is closed if it names `obj` (looked up in the same stretch, so no close and reuse can come
/// between), its reference given back on the close's bounded path (the rest on the call's list of destructions, paid at its end).
pub fn close_new(
    objs: &mut Kobjs<'_>,
    handles: &mut Handles<'_>,
    h: Handle,
    obj: kcore::object::ObjId,
) {
    handles.with_table_mut(|t| {
        if Lookup::get(&*t, h).is_ok_and(|e| e.obj == obj) {
            let _ = t.close_bounded(objs, h);
        }
    });
}

// ---- iodomain_create -------------------------------------------------------------------------------------------------------------

/// `iodomain_create(resource, device_id, job) -> domain` (4.2).
#[inline(never)] // (KT13: each call a frame of its own, not folded into the kernel's router)
pub fn iodomain_create<E: IoEnv>(e: &mut E, a: [u64; 6]) -> Reply {
    let device_ok = e.device_ok(a[1]);
    let payer = e.obj(|o| -> Result<Payer, Status> {
        let r = kcore::ipc_dev::resource_of(&o.v, &o.ht, Handle(a[0])).err();
        // (the job is pinned in the take that resolves it: a use held from here, given back at the call's end, `job_held`)
        let j = kcore::ipc_dev::job_held(&o.v, &o.ht, o.job, a[2], o.mem.ledger());
        let checked = match first_error(&[r, j.err()]) {
            Some(s) => Err(s),
            None if !device_ok => Err(Status::InvalidArgs),
            // (AC4: the job's creation policy, at the charge: ACCESS_DENIED before anything is charged or made; the domain's object takes the payer, T329)
            None => j.and_then(|job| {
                o.mem
                    .ledger()
                    .at(|l| l.admit(job, abi::deny::DEVICE_DOMAIN))
                    .map_err(|e| e.status())
            }),
        };
        if checked.is_err() {
            if let Ok(job) = j {
                o.mem.ledger().at(|l| l.release(job));
            }
        }
        checked
    });
    let payer = match payer.unwrap_or(Err(Status::BadState)) {
        Ok(j) => j,
        Err(s) => return err(s),
    };
    // (ODV1: a destruction in progress is the device worker's, not this call's, to finish. A create that the store refuses for want of what a destruction
    // in progress will give back, the device's own domain or a free soft-context id, waits for the worker with the lift and looks again: no refusal while a
    // destruction is in progress, no spin. Each look follows a completion, and the destructions are finite (6.3), so the loop ends)
    let device = u32::try_from(a[1]).ok();
    let (mut vec_tries, mut moved_tries) = (0u32, 0u32);
    // (a refusal is final only when the create that made it began after a look that found nothing in progress: whatever a destruction or a give-back was still to
    // credit when it was refused had ended by that look, each state looked at in its own section or its own atomic, so no end falls between the refusal and a look
    // unseen, and the worker's own count of completions, which follows an end by more, is not what decides)
    let mut clear = false;
    let r = loop {
        let seen = e.device_completions();
        let mut made = false;
        let r = create_in(e, a, payer, &mut made);
        let refused = match &r {
            Err((s, _, _)) if matches!(s, Status::BadState | Status::NoMemory | Status::Quota) => {
                Some(*s)
            }
            _ => None,
        };
        let Some(s) = refused else {
            break r;
        };
        if clear && s != Status::BadState {
            break r;
        }
        // (a BAD_STATE is of the device's own slot: gone since is a retry, detaching a wait, attached final, whatever else ends elsewhere)
        let (store_waits, slot_gone) = e.iommu(|st, _, _| match s {
            Status::BadState => (
                device.is_some_and(|d| st.destroying_on(d)),
                device.is_some_and(|d| st.domain_of(d).is_none()),
            ),
            _ => (st.sh.unfinished(), false),
        });
        if store_waits {
            // (a destruction of the device's own slot is finite: no bound. A quota or a memory refusal waits for any destruction in progress, which another job's churn can
            // keep going, and the create's own failure after its domain was made can itself end one: the waits count with the looks, and the refusal stands at the bound)
            if s != Status::BadState {
                if moved_tries >= MOVED_RETRIES {
                    break r;
                }
                moved_tries = moved_tries.saturating_add(1);
            }
            clear = false;
            e.queue_device_work();
            e.wait_device_completion(seen, u64::MAX);
            continue;
        }
        if s == Status::BadState {
            // (after the domain was made the slot is gone because it was ours: final)
            if slot_gone && !made {
                continue;
            }
            break r;
        }
        // (the routes of vectors given up and not yet credited: a hart's retire may never come, so the wait is bounded, as a grant's)
        if e.vec_owed() > 0 && vec_tries < GRANT_RETRIES && moved_tries < MOVED_RETRIES {
            e.queue_device_work();
            e.wait_device_completion(seen, GRANT_WAIT_NS);
            if e.device_completions() == seen {
                // (no progress in the wait: the retire waits for a hart that does not answer, and the refusal stands after the budget is spent)
                vec_tries = vec_tries.saturating_add(1);
            } else {
                // (progress, perhaps another vector's: the budget is for waits that gave nothing, and the looks are bounded as every look is)
                moved_tries = moved_tries.saturating_add(1);
            }
            clear = false;
            continue;
        }
        if made {
            break r;
        }
        // (nothing in progress at this look: one more create, which begins after it, decides)
        clear = true;
    };
    release_job(e, payer.job());
    r
}

/// `create_in`'s first hold and its charge (P10): the device reserved in the unit's first hold (a second create for it is refused there and the later holds
/// cannot lose it; the device's state is answered before the charge), then the domain's charge to `job`; on a refusal of the charge the reservation is given
/// back. The directory pages the reservation's look freed, as the net of single frames. A frame of its own (KT13).
#[inline(never)]
fn create_reserve<E: IoEnv>(
    e: &mut E,
    device: u32,
    job: JobId,
) -> Result<(iod::Reserved, i64), Reply> {
    let (reserved, net0) = e.iommu(|s, mem, db| {
        let mut f = DbFrames { db, mem };
        let mut c = Counted::new(&mut f, u64::MAX);
        let r = s.create_reserve(mem, &mut c, device);
        (r, c.net)
    });
    let reserved = match reserved {
        Ok(r) => r,
        Err(x) => {
            // (a directory page freed by the reservation's look at the dead ones)
            e.mem(|m, _| settle_own_io(m.jobs(), 0, net0));
            return Err(err(io_status(x)));
        }
    };
    if let Err(x) = e.mem(|m, _| {
        let jobs = m.jobs();
        iod::charge_create(jobs, job)?;
        // (the directory pages the context's write may link: the kernel's own, kept for good once linked, T255)
        if let Err(x) = jobs.charge_own(Own::Io, DIR_PREPAY) {
            iod::uncharge_create(jobs, job);
            return Err(x);
        }
        Ok(())
    }) {
        e.iommu(|s, _, _| s.create_undo(reserved));
        e.mem(|m, _| settle_own_io(m.jobs(), 0, net0));
        return Err(err(x.status()));
    }
    Ok((reserved, net0))
}

/// `create_in`'s store steps: the reservation and the charge (`create_reserve`), then the domain made and attached (`Io::create_finish`), and the kernel's own
/// IOMMU charge settled. `made` is set once the store made the domain. A frame of its own (KT13).
#[inline(never)]
fn create_store<E: IoEnv>(
    e: &mut E,
    device: u32,
    job: JobId,
    made_one: &mut bool,
) -> Result<(DomainId, Ticket), Reply> {
    let (reserved, net0) = create_reserve(e, device, job)?;
    let (made, net) = e.iommu(|s, mem, db| {
        let mut f = DbFrames { db, mem };
        let mut c = Counted::new(&mut f, u64::MAX);
        let made = s.create_finish(mem, &mut c, reserved, job);
        (made, c.net)
    });
    let net = net.saturating_add(net0);
    *made_one = made.is_ok();
    // (a made domain's MSI table is a block of its own, which its job pays for (`alloc_msi` is not counted here): what the store kept is directory pages)
    e.mem(|m, _| settle_own_io(m.jobs(), DIR_PREPAY, net));
    match made {
        Ok(x) => Ok(x),
        Err(x) => {
            e.mem(|m, _| iod::uncharge_create(m.jobs(), job));
            Err(err(io_status(x)))
        }
    }
}

/// `made` is set once the store made the domain: a refusal after is the create's own failure.
fn create_in<E: IoEnv>(e: &mut E, a: [u64; 6], payer: Payer, made_one: &mut bool) -> Reply {
    let job = payer.job();
    let Ok(device) = u32::try_from(a[1]) else {
        return err(Status::InvalidArgs);
    };
    let (d, t) = match create_store(e, device, job, made_one) {
        Ok(x) => x,
        Err(r) => return r,
    };
    // (from here the domain's record holds the charge and its use of the job: its destruction gives them back)
    if !wait(e, &mut Waiter::Create(d, t)) {
        destroy_now(e, d);
        return err(Status::NoMemory);
    }
    let made = e.create(
        payer,
        |v, t, room, jobs| hot::iodomain_create(v, t, room, (d.raw(), job), payer, jobs),
        |objs, t, q| ipc::iodomain_object_create_in(objs, t, d.raw(), job, q),
    );
    match made.unwrap_or(Err(Status::BadState)) {
        Ok((h, obj)) => {
            // (the tag and the signal in one section, OBJ then IOMMU: a fault the device took between the attach and here is in the
            // ring with no object named, and raises DEVICE_FAULT now, 7.4)
            let _ = e.obj_iommu(|v, _, _, s| {
                let seq = s.tag_fault_seq(d, obj.to_words());
                if seq > 0 {
                    kcore::ipc_dev::iodomain_fault_added(v, obj, seq);
                }
            });
            Ok((Some(h.0), None))
        }
        Err(s) => {
            destroy_now(e, d);
            err(s)
        }
    }
}

// ---- iodomain_map ----------------------------------------------------------------------------------------------------------------

/// `iodomain_map(domain, vmo, vmo_offset, pages, access) -> io_address` (4.3, amendment part 1).
#[inline(never)] // (KT13: each call a frame of its own, not folded into the kernel's router)
pub fn iodomain_map<E: IoEnv>(e: &mut E, a: [u64; 6]) -> Reply {
    let (offset, pages, access) = (a[2], a[3], a[4]);
    let writes = access & io::WRITE != 0;
    let resolved = e.obj(|o| map_resolve(o, &a, writes));
    let (d, job, vmo, charge) = match resolved.unwrap_or(Err(Status::BadState)) {
        Ok(x) => x,
        Err(s) => return err(s),
    };
    let first = offset / 4096;
    let r = map_in(e, (d, job), vmo, (first, pages), access, charge);
    release_job(e, job);
    r
}

/// `iodomain_map`'s first section (`OBJ`, the memory locks inside): the domain and the VMO resolved and checked (errors in the order of 4.3), the
/// charge for the map's tables and pages had, the VMO's pages held for I/O, and the call's own use of the domain's job. A frame of its own (KT13).
#[inline(never)]
fn map_resolve<M: PhysMem>(
    o: IoObj<'_, M>,
    a: &[u64; 6],
    writes: bool,
) -> Result<(DomainId, JobId, kcore::aspace::VmoRef, iod::MapCharge), Status> {
    let (d, vmo) = map_targets(&o.v, &o.ht, &mut *o.mem, a, writes)?;
    let charge = map_checked(&mut *o.mem, &d, vmo, a)?;
    Ok((DomainId::from_raw(d.domain), d.job, vmo, charge))
}

/// `map_resolve`'s checks against the VMO and the hold, in a frame of their own (KT13).
#[inline(never)]
fn map_checked<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    d: &ipc::IoDomainRef,
    vmo: kcore::aspace::VmoRef,
    a: &[u64; 6],
) -> Result<iod::MapCharge, Status> {
    let f = mem.fam(vmo);
    let (first, pages) = map_window(f.vmos, vmo.id, a)?;
    if d.destroyed {
        return Err(Status::BadState);
    }
    map_hold(f.jobs.ledger(), f.vmos, d.job, (vmo, first, pages))
}

/// `iodomain_map`'s offset, page count and access, checked against the VMO: its first page and its count. A frame of its own (KT13).
#[inline(never)]
fn map_window(vmos: &Vmos, vmo: u64, a: &[u64; 6]) -> Result<(u64, u64), Status> {
    let (offset, pages, access) = (a[2], a[3], a[4]);
    if pages == 0
        || offset % 4096 != 0
        || access & !(io::READ | io::WRITE) != 0
        || access & io::READ == 0
    {
        return Err(Status::InvalidArgs);
    }
    let first = offset / 4096;
    if first
        .checked_add(pages)
        .is_none_or(|end| vmos.pages(vmo).is_none_or(|n| end > n))
    {
        return Err(Status::InvalidArgs);
    }
    Ok((first, pages))
}

/// `map_resolve`'s charge (the map's tables and pages, to the domain's job) and hold on the VMO's pages; then the call's own use of the job (the
/// handle may be closed by another thread while the map runs). Nothing is kept on `Err`.
#[inline(never)]
fn map_hold(
    jobs: &Jobs,
    vmos: &mut Vmos,
    job: JobId,
    (vmo, first, pages): (kcore::aspace::VmoRef, u64, u64),
) -> Result<iod::MapCharge, Status> {
    let charge = iod::charge_map(jobs, job, pages).map_err(|e| e.status())?;
    if let Err(x) = vmos.hold_for_io(vmo.id, first, pages) {
        charge.refund(jobs);
        return Err(match x {
            IoHoldError::Gone => Status::BadHandle,
            IoHoldError::NotDma => Status::WrongType,
            IoHoldError::OutOfRange => Status::InvalidArgs,
            IoHoldError::NoMemory => Status::NoMemory,
        });
    }
    jobs.retain(job);
    Ok(charge)
}

/// The domain and the VMO `iodomain_map` names (their errors in the order of 4.3).
#[inline(never)]
fn map_targets<M: PhysMem>(
    objs: &View<'_, KObj>,
    handles: &dyn Lookup,
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
    writes: bool,
) -> Result<(ipc::IoDomainRef, kcore::aspace::VmoRef), Status> {
    let d = kcore::ipc_dev::iodomain_of(objs, handles, Handle(a[0]), DomainRights::IO_MAP);
    let v = dma_vmo(objs, handles, mem, a[1], writes);
    if let Some(s) = first_error(&[d.err(), v.err()]) {
        return Err(s);
    }
    Ok((
        d.map_err(|_| Status::BadHandle)?,
        v.map_err(|_| Status::BadHandle)?,
    ))
}

/// The VMO `iodomain_map` names: a DMA VMO (WRONG_TYPE otherwise) whose handle carries DMA, READ, and WRITE for a writable mapping (IO4).
#[inline(never)]
fn dma_vmo<M: PhysMem>(
    objs: &View<'_, KObj>,
    handles: &dyn Lookup,
    mem: &mut dyn MemAccess<M>,
    h: u64,
    writes: bool,
) -> Result<kcore::aspace::VmoRef, Status> {
    let (r, id) = kcore::ipc_dev::vmo_of(objs, handles, Handle(h))?;
    if mem.fam(id).vmos.kind(id.id) != Some(VmoKind::Dma) {
        return Err(Status::WrongType);
    }
    let mut need = VmoRights::DMA | Rights::READ;
    if writes {
        need = need | Rights::WRITE;
    }
    // (the handle was checked to be a VMO's above)
    if !r.rights.contains(need.rights()) {
        return Err(Status::AccessDenied);
    }
    Ok(id)
}

fn map_in<E: IoEnv>(
    e: &mut E,
    (d, job): (DomainId, JobId),
    vmo: kcore::aspace::VmoRef,
    (first, pages): (u64, u64),
    access: u64,
    charge: iod::MapCharge,
) -> Reply {
    let acc = if access & io::WRITE != 0 {
        Access::ReadWrite
    } else {
        Access::Read
    };
    // the hold is taken: the frames are pinned before any leaf names them (and marked, in debug builds), and the record is made with no lock held
    mark(e, vmo, first, pages, true);
    let Some(rec) = Record::new(vmo, first, pages, acc) else {
        undo_hold(e, (vmo, first, pages), charge);
        return err(Status::NoMemory);
    };
    let cur = match map_begin(e, (d, job), rec, pages) {
        Ok(c) => c,
        Err(s) => {
            undo_hold(e, (vmo, first, pages), charge);
            return err(s);
        }
    };
    let step = map_run(e, vmo, cur);
    map_end(e, (d, vmo, first, pages), step, charge)
}

/// One hold of `IODOM` for a map's start (the only `IOMMU` site of it, so the second try is the same one). A map that fails here wrote nothing: the status to
/// refuse with, or the record back for the chunks' detour (`MapFailed` is large: it does not leave this frame).
#[inline(never)]
fn map_start<E: IoEnv>(
    e: &mut E,
    d: DomainId,
    rec: Record,
    spare: &mut Spare,
) -> Result<iod::MapCursor, Start> {
    match e.iommu(|s, _, _| s.map_begin_with(d, rec, spare)) {
        Ok(c) => Ok(c),
        Err(MapFailed::NeedChunks(back)) => Err(Start::Chunks(back)),
        Err(MapFailed::Refused(x, _)) => Err(Start::Refused(io_status(x))),
        Err(_) => Err(Start::Refused(Status::BadState)), // (not reached: nothing is written before the first step)
    }
}

enum Start {
    Chunks(Record),
    Refused(Status),
}

/// The chunks' charge and the spare made for them, with no lock held; a refusal gives the charge back.
#[inline(never)]
fn map_charge<E: IoEnv>(
    e: &mut E,
    job: JobId,
    pages: u64,
    spare: &mut Spare,
) -> Result<iod::ChunkCharge, Status> {
    let need = iod::chunk_need(pages);
    let cc = e
        .mem(|m, _| iod::charge_chunks(m.jobs(), job, need))
        .map_err(|x| x.status())?;
    if spare.fill(need.0, need.1).is_err() {
        e.mem(|m, _| cc.settle(m.jobs(), (0, 0)));
        return Err(Status::NoMemory);
    }
    Ok(cc)
}

/// The second hold is over: what it took stays charged, the rest is credited and freed.
#[inline(never)]
fn map_settle<E: IoEnv>(e: &mut E, cc: iod::ChunkCharge, spare: &mut Spare) {
    e.mem(|m, _| cc.settle(m.jobs(), spare.used()));
    drop(core::mem::replace(spare, Spare::empty()));
}

/// `map_in`'s first hold (`IODOM`, nothing allocated), and, when the range goes into chunks of the domain's allocator that are not made (IOL6), a second
/// one after the chunks' detour: `IODOM` is let go; the chunks and groups any such range needs (`iod::chunk_need`) are charged to the domain's job in
/// kernel bytes (QUOTA or NO_MEMORY like any map's) and made with no lock held; the hold is taken again (`map_start`: the one site) and takes from them what
/// the range needs (a range that fits the chunks made by now takes none, and the rest is credited and freed). The second hold cannot answer for want of
/// chunks, whatever other maps did in between (`Iova::spare_need`); it fails only as the window is exhausted (NO_MEMORY). Gives the cursor, or the status
/// to refuse with (nothing was written). A frame of its own (KT13).
#[inline(never)]
fn map_begin<E: IoEnv>(
    e: &mut E,
    (d, job): (DomainId, JobId),
    rec: Record,
    pages: u64,
) -> Result<iod::MapCursor, Status> {
    let mut spare = Spare::empty();
    let back = match map_start(e, d, rec, &mut spare) {
        Ok(c) => return Ok(c),
        Err(Start::Refused(x)) => return Err(x),
        Err(Start::Chunks(back)) => back,
    };
    let cc = map_charge(e, job, pages, &mut spare)?;
    let step = map_start(e, d, back, &mut spare);
    map_settle(e, cc, &mut spare); // (the spare's rest freed there with no lock held)
    match step {
        Ok(c) => Ok(c),
        Err(Start::Refused(x)) => Err(x),
        Err(Start::Chunks(_)) => {
            debug_assert!(false, "a spare of chunk_need is enough");
            Err(Status::NoMemory)
        }
    }
}

/// `map_in`'s steps, to the last (`More` is never returned).
#[inline(never)]
fn map_run<E: IoEnv>(e: &mut E, vmo: kcore::aspace::VmoRef, mut cur: iod::MapCursor) -> MapStep {
    loop {
        match map_one(e, vmo, cur) {
            MapStep::More(c) => {
                cur = c;
                e.relax(); // (between steps, with no lock held: OD168)
            }
            other => return other,
        }
    }
}

/// The undo of `map_in`'s hold, before anything is written: the frames unmarked, the charge refunded, and the hold released.
#[inline(never)]
fn undo_hold<E: IoEnv>(
    e: &mut E,
    (vmo, first, pages): (kcore::aspace::VmoRef, u64, u64),
    charge: iod::MapCharge,
) {
    mark(e, vmo, first, pages, false);
    e.mem(|m, _| {
        let f = m.fam(vmo);
        charge.refund(f.jobs.ledger());
        let released = f.vmos.release(f.mm, f.jobs, vmo.id);
        debug_assert!(released.is_ok(), "the map's hold");
    });
}

/// One step of `map_in`: the frames the next step writes read under `VMO` (into a buffer of `RANGE_STEP`), then the step under `IOMMU`. A frame
/// of its own (KT13).
#[inline(never)]
fn map_one<E: IoEnv>(e: &mut E, vmo: kcore::aspace::VmoRef, cur: iod::MapCursor) -> MapStep {
    let mut buf = [0 as Pfn; RANGE_STEP as usize];
    let n = next_frames(e, vmo, &cur, &mut buf);
    let frames = buf.get(..n).unwrap_or(&[]);
    e.iommu(|s, mem, db| s.map_step(mem, &mut DbFrames { db, mem }, cur, frames))
}

/// The frames `map_one`'s step writes, read under `VMO` into `buf`: how many.
#[inline(never)]
fn next_frames<E: IoEnv>(
    e: &mut E,
    vmo: kcore::aspace::VmoRef,
    cur: &iod::MapCursor,
    buf: &mut [Pfn; RANGE_STEP as usize],
) -> usize {
    let Some((at, k)) = cur.next_frames() else {
        return 0;
    };
    let n = usize::try_from(k).unwrap_or(0).min(buf.len());
    let out = buf.get_mut(..n).unwrap_or(&mut []);
    if !e.mem(|m, _| m.fam(vmo).vmos.io_frames(vmo.id, at, out)) {
        return 0; // (not reached: the hold keeps the VMO and its frames)
    }
    n
}

/// How `map_in`'s last step ended: the charge settled with the tables the map used, and the reply. A published map waits for its fence (one that
/// fails is unmapped again: NO_MEMORY, 4.3, 6.4); a rolled-back one settles its pending unmap. A frame of its own (KT13).
#[inline(never)]
fn map_end<E: IoEnv>(
    e: &mut E,
    (d, vmo, first, pages): (DomainId, kcore::aspace::VmoRef, u64, u64),
    step: MapStep,
    charge: iod::MapCharge,
) -> Reply {
    match step {
        MapStep::Done(m) => {
            e.mem(|x, _| charge.settle(x.jobs(), m.tables));
            let iova = m.iova;
            if wait(e, &mut Waiter::Map(d, m)) {
                return Ok((Some(iova), None));
            }
            // 4.3: a map whose fence fails is unmapped again, and the call is NO_MEMORY (6.4)
            // (BAD_STATE here: the domain's destruction began meanwhile and took the mapping, which it releases after its own fence)
            let _ = unmap_in(e, d, iova, pages);
            err(Status::NoMemory)
        }
        MapStep::Failed(MapFailed::RolledBack {
            pending,
            tables,
            error,
        }) => {
            e.mem(|m, _| charge.settle(m.jobs(), tables));
            settle_pending(e, pending);
            err(io_status(error))
        }
        MapStep::Failed(MapFailed::Dropped { released, tables }) => {
            e.mem(|m, _| charge.settle(m.jobs(), tables));
            release(e, released);
            err(Status::BadState)
        }
        MapStep::Failed(MapFailed::Leaked { tables }) => {
            e.mem(|m, _| charge.settle(m.jobs(), tables));
            err(Status::BadState)
        }
        MapStep::Failed(MapFailed::Refused(..) | MapFailed::NeedChunks(_)) => {
            // (not reached: a refusal, or the need for chunks, comes from `map_begin`)
            undo_hold(e, (vmo, first, pages), charge);
            err(Status::NoMemory)
        }
        MapStep::More(_) => err(Status::BadState), // (not reached: the loop runs until the map ends)
    }
}

/// 6.1 steps 2 to 4 for a pending record: wait, complete, release; a fence that does not complete leaks the record (6.4). A record the
/// domain's destruction took is released by the destruction.
fn settle_pending<E: IoEnv>(e: &mut E, p: Pending) {
    let mut w = Waiter::Unmap(p);
    let done = wait(e, &mut w);
    let Waiter::Unmap(p) = w else { return };
    if !done {
        e.iommu(|s, _, _| s.abandon(&p));
        return;
    }
    if let Ok(Some(rel)) = e.iommu(|s, _, _| s.complete(&p)) {
        release(e, rel);
    }
}

// ---- iodomain_unmap --------------------------------------------------------------------------------------------------------------

/// `iodomain_unmap(domain, io_address, pages)` (4.4, amendment parts 1 and 3).
#[inline(never)] // (KT13: each call a frame of its own, not folded into the kernel's router)
pub fn iodomain_unmap<E: IoEnv>(e: &mut E, a: [u64; 6]) -> Reply {
    let d =
        e.obj(|o| kcore::ipc_dev::iodomain_of(&o.v, &o.ht, Handle(a[0]), DomainRights::IO_UNMAP));
    let d = match d.unwrap_or(Err(Status::BadState)) {
        Ok(d) => d,
        Err(s) => return err(s),
    };
    let (io_address, pages) = (a[1], a[2]);
    // (the order of OD171, IOMMU-SPEC amendment 2026-11-26 part 4: a destroyed domain is BAD_STATE, before the mapping is looked at)
    if d.destroyed {
        return err(Status::BadState);
    }
    if pages == 0 || io_address % 4096 != 0 {
        return err(Status::InvalidArgs);
    }
    match unmap_in(e, DomainId::from_raw(d.domain), io_address, pages) {
        Ok(()) => Ok((None, None)),
        // (a destruction begun since the handle was resolved: the domain is destroyed, OD171; one begun between the unmap's own steps
        // is OD170's OK, which `unmap_in` returns)
        Err(x) => err(io_status(x)),
    }
}

fn unmap_in<E: IoEnv>(e: &mut E, d: DomainId, io_address: u64, pages: u64) -> Result<(), IoError> {
    let mut u = e.iommu(|s, _, _| s.unmap_begin(d, io_address, pages))?;
    loop {
        match e.iommu(|s, mem, _| s.unmap_step(mem, u)) {
            UnmapStep::More(n) => {
                u = n;
                e.relax(); // (between steps, with no lock held: OD168)
            }
            // OD170: the destruction took the record; what the caller asked for is guaranteed by it
            UnmapStep::Taken => return Ok(()),
            UnmapStep::Queued(p) => {
                settle_pending(e, p);
                return Ok(());
            }
        }
    }
}

// ---- iodomain_destroy ------------------------------------------------------------------------------------------------------------

/// `iodomain_destroy(domain)` (4.5): 6.3 step 1 in the same section as the object's mark (OBJ, then IOMMU), then steps 2 to 4 with no
/// lock held. A destroyed domain's destroy is OK and does nothing.
#[inline(never)] // (KT13: each call a frame of its own, not folded into the kernel's router)
pub fn iodomain_destroy<E: IoEnv>(e: &mut E, a: [u64; 6]) -> Reply {
    // (ODV3, F9: the object's mark is **one take** of its lock, with nothing else held; the store's step follows with `OBJ` let go. A destroy that comes between a map's or an
    // unmap's look at the flag and its store step is OD170's case: the destruction took the record)
    let marked = e
        .obj(|mut o| -> Result<Option<ipc::IoDomainRef>, Status> {
            let d =
                kcore::ipc_dev::iodomain_of(&o.v, &o.ht, Handle(a[0]), DomainRights::IO_DESTROY)?;
            Ok(kcore::ipc_dev::iodomain_mark_destroyed(&mut o.v, d.obj).then_some(d))
        })
        .unwrap_or(Err(Status::BadState));
    let d = match marked {
        Ok(d) => d,
        Err(s) => return err(s),
    };
    if let Some(d) = d {
        let dom = DomainId::from_raw(d.domain);
        // (the object's name, set here as `iodomain_create` sets it: a sibling thread that destroys the new handle before the create's own `set_tag` ran must still raise
        // TERMINATED on this object when the destruction is over)
        e.iommu(|s, _, _| s.set_tag(dom, d.obj.to_words()));
        // (this call finishes the destruction itself, claimed in the first hold: the device worker's drain leaves it alone, so the mappings are released when the
        // call returns)
        let started = destroy_in_holds(e, dom, true);
        if let Some(x) = started {
            finish_destroy(e, x);
        }
    }
    // (ODV1: the domain's vectors' identities are retired by their harts and their charges credited by the device worker, which is asked to look;
    // TERMINATED rises on the object when all of it is done)
    e.queue_device_work();
    Ok((None, None))
}

// ---- iodomain_fault_read ---------------------------------------------------------------------------------------------------------

/// `iodomain_fault_read(domain) -> (cause | direction << 16 | dropped << 32, io_address)` (7.4). The ring and the DEVICE_FAULT signal
/// change in one section (OBJ, then IOMMU), so a fault stored meanwhile is never hidden.
#[inline(never)] // (KT13: each call a frame of its own, not folded into the kernel's router)
pub fn iodomain_fault_read<E: IoEnv>(e: &mut E, a: [u64; 6]) -> Reply {
    e.obj_iommu(|v, handles, _, store| -> Reply {
        let d = kcore::ipc_dev::iodomain_of(v, handles, Handle(a[0]), Rights::INSPECT)
            .map_err(|x| (x, None, None))?;
        let dom = DomainId::from_raw(d.domain);
        // (the records ever added, in the same take of the domain's `IODOM` as the look at the ring: the clear below does not pass a raise that came after it,
        // P11; no `IOMMU`)
        let (read, seen) = store.fault_read_seen(dom);
        let more = read.is_some_and(|r| r.more);
        kcore::ipc_dev::iodomain_fault_read_done(v, d.obj, more, seen);
        let Some(r) = read else {
            return err(Status::ShouldWait);
        };
        fault_reply(&r)
    })
    .unwrap_or(Err((Status::BadState, None, None)))
}

/// The words `iodomain_fault_read` returns for the record `r` (a frame of its own, KT13).
#[inline(never)]
fn fault_reply(r: &kcore::iodomain::FaultRead) -> Reply {
    let dir = match r.record.ttype.direction() {
        "read" => io::DIR_READ,
        "write" => io::DIR_WRITE,
        "exec" => io::DIR_EXEC,
        _ => io::DIR_NONE,
    };
    let word = u64::from(r.record.cause)
        | dir << io::DIRECTION_SHIFT
        | u64::from(r.dropped) << io::DROPPED_SHIFT;
    Ok((Some(word), Some(r.record.iotval)))
}

// ---- vmo_create_dma_in -----------------------------------------------------------------------------------------------------------

/// `vmo_create_dma_in(resource, pages, job) -> vmo` (4.7; amendment part 1 point 5: the frames are taken and zeroed `RANGE_STEP` at a
/// time under `FRAME` only, while no handle names the VMO).
#[inline(never)] // (KT13: each call a frame of its own, not folded into the kernel's router)
pub fn vmo_create_dma_in<E: IoEnv>(e: &mut E, a: [u64; 6]) -> Reply {
    // (the build stays in this one place from its beginning to its end: it is not copied through the steps' frames, KT13)
    let mut slot = None;
    let payer = match e
        .obj(|o| dma_resolve(o, &a, &mut slot))
        .unwrap_or(Err(Status::BadState))
    {
        Ok(j) => j,
        Err(s) => return err(s),
    };
    let job = payer.job();
    let built = dma_build(e, &mut slot);
    // (P13: the caller's process may be told to end while the frames are taken: what was built is given back and nothing is published)
    let fate = if !built {
        Fate::NoMemory
    } else if e.caller_killed() {
        Fate::CallerGone
    } else {
        Fate::Publish
    };
    let r = dma_publish(e, &mut slot, fate, payer);
    release_job(e, job);
    r
}

/// `vmo_create_dma_in`'s frames, taken and zeroed `RANGE_STEP` at a time under `FRAME` only: whether they all were.
#[inline(never)]
fn dma_build<E: IoEnv>(e: &mut E, slot: &mut Option<kcore::aspace::DmaBuild>) -> bool {
    let Some(b) = slot.as_mut() else {
        return false; // (not reached: `dma_resolve` put the build there)
    };
    loop {
        match e.frame(|db, mem, _| b.step_with(db, mem)) {
            Ok(false) => e.relax(), // (between steps, with no lock held: OD168)
            Ok(true) => return true,
            Err(_) => return false,
        }
    }
}

/// `vmo_create_dma_in`'s first section: the resource and the job resolved (errors in the order of 4.7), the build begun (the VMO's charge) into
/// `slot`, and the call's own use of the job. A frame of its own (KT13).
#[inline(never)]
fn dma_resolve<M: PhysMem>(
    o: IoObj<'_, M>,
    a: &[u64; 6],
    slot: &mut Option<kcore::aspace::DmaBuild>,
) -> Result<Payer, Status> {
    let pages = a[1];
    // (the job pinned in the take that resolves it, `job_held`: the call's use, given back at its end; on a refusal here, now)
    let job = dma_job(&o.v, &o.ht, o.job, a, o.mem.ledger())?;
    // (AC4: the job's creation policy, at the charge, before the build is begun; the VMO's object takes the payer, T329)
    // (a DMA VMO is a family of its own, T305 B: the build is begun in it, and finished there, `DmaBuild::family_id`)
    let r = dma_admit(o.mem.ledger(), job)
        .and_then(|payer| dma_start(&mut *o.mem, pages, job, slot).map(|()| payer));
    if r.is_err() {
        o.mem.ledger().at(|j| j.release(job));
    }
    r
}

/// The build of `dma_resolve` begun into `slot`. A frame of its own (KT13).
#[inline(never)]
fn dma_start<M: PhysMem>(
    mem: &mut dyn kcore::vmofam::MemAccess<M>,
    pages: u64,
    job: JobId,
    slot: &mut Option<kcore::aspace::DmaBuild>,
) -> Result<(), Status> {
    let uid = mem.uids(1)?;
    let f = mem.fresh()?;
    match f.vmos.dma_begin(f.jobs, pages, job, uid) {
        Ok(b) => *slot = Some(b),
        Err(VmoError::OutOfRange) => return Err(Status::InvalidArgs),
        Err(VmoError::Quota) => return Err(Status::Quota),
        Err(_) => return Err(Status::NoMemory),
    }
    Ok(())
}

/// The creation policy of `job` for a DMA VMO (AC4). A frame of its own (KT13).
#[inline(never)]
fn dma_admit(jobs: &mut dyn JobsAt, job: JobId) -> Result<Payer, Status> {
    jobs.at(|jobs| jobs.admit(job, abi::deny::VMO).map_err(|e| e.status()))
}

/// `vmo_create_dma_in`'s resource and job (errors in the order of 4.7): the job the VMO is charged to. A frame of its own (KT13).
#[inline(never)]
fn dma_job(
    objs: &View<'_, KObj>,
    handles: &dyn Lookup,
    caller: JobId,
    a: &[u64; 6],
    jobs: &mut dyn JobsAt,
) -> Result<JobId, Status> {
    let r = kcore::ipc_dev::resource_of(objs, handles, Handle(a[0])).err();
    let j = kcore::ipc_dev::job_held(objs, handles, caller, a[2], jobs);
    if let Some(s) = first_error(&[r, j.err()]) {
        if let Ok(job) = j {
            jobs.at(|l| l.release(job));
        }
        return Err(s);
    }
    j
}

/// What becomes of `vmo_create_dma_in`'s build: published, given back for want of memory, or given back because the caller's process was told to end (P13).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    Publish,
    NoMemory,
    CallerGone,
}

/// `vmo_create_dma_in`'s last steps: the build finished in its family's section (or, `fate` not `Publish`, given back: NO_MEMORY, or BAD_STATE for a caller told to
/// end, P13), then the VMO's object and the caller's handle made the hot way ([`IoEnv::create`]) after that section ends (OSP4 part 2). A frame of its own (KT13).
#[inline(never)]
fn dma_publish<E: IoEnv>(
    e: &mut E,
    slot: &mut Option<kcore::aspace::DmaBuild>,
    fate: Fate,
    payer: Payer,
) -> Reply {
    let Some(b) = slot.take() else {
        return err(Status::BadState);
    };
    let id = e.mem(|m, _| {
        // (the family the build was begun in, by its tag: no VMO exists yet to check a uid against, `MemAccess::family_of`)
        let f = m.family_of(kcore::aspace::VmoRef {
            id: b.family_id(),
            uid: 0,
        });
        if fate != Fate::Publish {
            f.vmos.dma_abort(f.mm, f.jobs, b);
            return Err(if fate == Fate::NoMemory {
                Status::NoMemory
            } else {
                Status::BadState
            });
        }
        f.vmos
            .dma_finish(f.mm, f.jobs, b)
            .map_err(|_| Status::NoMemory)
    });
    match id {
        Ok(id) => dma_handle(e, id, payer),
        Err(s) => err(s),
    }
}

/// The DMA VMO's object and the caller's handle to it (`dma_publish`); without them the VMO goes again. A frame of its own (KT13).
#[inline(never)]
fn dma_handle<E: IoEnv>(e: &mut E, id: kcore::aspace::VmoRef, payer: Payer) -> Reply {
    let rights = Rights(
        (Rights::VMO.0 & !(VmoRights::EXECUTE.bits() | VmoRights::RESIZE.bits()))
            | VmoRights::DMA.bits(),
    );
    vmo_handle(e, id, rights, payer)
}

/// A new VMO's object and the caller's handle with `rights` (the DMA VMO's and the physical VMO's), made the hot way with no section of the VMO's held; on a
/// refusal the VMO is released (its family's section of its own). A frame of its own (KT13).
#[inline(never)]
fn vmo_handle<E: IoEnv>(
    e: &mut E,
    id: kcore::aspace::VmoRef,
    rights: Rights,
    payer: Payer,
) -> Reply {
    let made = e.create(
        payer,
        |v, t, room, jobs| hot::vmo_object_create(v, t, room, (id, rights), payer, jobs),
        |objs, t, q| ipc::vmo_object_create_with(objs, t, id, rights, q),
    );
    match made.unwrap_or(Err(Status::BadState)) {
        Ok(h) => Ok((Some(h.0), None)),
        Err(s) => {
            e.mem(|m, _| {
                let f = m.fam(id);
                let _ = f.vmos.release(f.mm, f.jobs, id.id);
            });
            err(s)
        }
    }
}

/// `vmo_create_physical(resource, pa, bytes, job) -> vmo` (PL5) with no `OBJ0` and **no address space** (ODV3: a physical VMO maps nothing at creation): the checks and the
/// store half are `vmo::physical_store`'s (the resource, the job and the device windows are read with no lock; the VMO's own family's lock is taken for `reserve_one` and
/// `create_physical`), then the object and the handle the hot way, after the VMO's section ends.
#[inline(never)] // (KT13: each call a frame of its own, not folded into the kernel's router)
pub fn vmo_create_physical<E: IoEnv>(e: &mut E, windows: &[(u64, u64)], a: [u64; 6]) -> Reply {
    let stored = e.obj(|o| crate::vmo::physical_store(&a, (&o.v, &o.ht, o.job), o.mem, windows));
    match stored.unwrap_or(Err(Status::BadState)) {
        // (the VMO's section ended with `obj`'s: the object is made after it, OSP4 part 2)
        Ok((id, rights, payer)) => {
            let r = vmo_handle(e, id, rights, payer);
            // (the use of the job `physical_store` held across the creation)
            release_job(e, payer.job());
            r
        }
        Err(s) => err(s),
    }
}

// ---- interrupt vectors (IOMMU7; IOMMU-SPEC 8.3 to 8.5, 6.2, 10.6, 11.2) ---------------------------------------------------------------

/// Wait for a vector's fence with no lock held; false if it did not complete (counted and reported).
fn wait_vector<E: IoEnv>(e: &mut E, d: DomainId, index: u16) -> bool {
    let Some(t) = e.iommu(|s, _, _| s.vector_ticket(d, index)) else {
        return true; // (it waits for no fence: a destruction's covers it)
    };
    wait(e, &mut Waiter::Vector(d, index, t))
}

/// Wait (no lock held, `relax` between looks, at most a fence bound) until `ready` says the step can go on; false on the bound. ODV4: `look` first, with no
/// lock (the route's and the identities' words: `IoEnv::aim_ready`), and `ready`, which takes its locks, only when the look says the step can go on.
fn wait_until<E: IoEnv>(
    e: &mut E,
    look: impl Fn(&E) -> bool,
    mut ready: impl FnMut(&mut E) -> bool,
) -> bool {
    let t0 = e.now();
    let bound = e.fence_bound();
    loop {
        let expired = e.now().wrapping_sub(t0) > bound;
        if look(e) && ready(e) {
            return true;
        }
        if expired {
            return false;
        }
        e.relax();
    }
}

/// A move's wait for its turn: [`wait_until`] of the route idle and its identity open, but **a route another thread is moving is slept for**,
/// not spun for. That thread may be preempted on this hart at a priority below the caller's (the device worker is below every default
/// thread), and a spin there never lets it run. The sleep lends the worker the caller's priority, and the end of every move is noted
/// (`retarget`). `seen` is read before the look, so a move that ends between the two is not missed.
fn wait_move<E: IoEnv>(e: &mut E, v: VectorRef, mut ready: impl FnMut(&mut E) -> bool) -> bool {
    let t0 = e.now();
    let bound = e.fence_bound();
    loop {
        let seen = e.move_ends();
        let gone = e.now().wrapping_sub(t0);
        let expired = gone > bound;
        if e.aim_ready(v, true) && ready(e) {
            return true;
        }
        if expired {
            return false;
        }
        if e.aim_busy(v) {
            // (what is left of the bound, in nanoseconds)
            let left = u128::from(bound.saturating_sub(gone));
            let ns = u128::from(MOVE_WAIT_NS)
                .saturating_mul(left)
                .checked_div(u128::from(bound))
                .unwrap_or(0);
            e.wait_move_end(seen, u64::try_from(ns).unwrap_or(MOVE_WAIT_NS));
        } else {
            e.relax(); // (the identity is opened by its hart's interrupt, which needs no thread)
        }
    }
}

/// The domain a grant's handle names (its own frame: KT13).
#[inline(never)]
fn grant_domain(c: &mut IrqCtx<'_>, h: u64) -> Result<ipc::IoDomainRef, Status> {
    let (handles, _) = c.caller.as_ref().ok_or(Status::BadState)?;
    let v = c.v.as_ref().ok_or(Status::BadState)?;
    kcore::ipc_dev::iodomain_of(v, handles, Handle(h), DomainRights::IO_GRANT)
}

/// The grant's first section, under `OBJ` and `IOMMU` (a frame of its own: KT13): the domain, its vector index, the charge and the route's beginning.
#[inline(never)]
fn grant_begin_in<D: DomDir, R: Regs>(
    mut c: IrqCtx<'_>,
    s: &mut Io<'_, D, R>,
    a: [u64; 6],
    index: u64,
) -> Result<(VectorRef, DomainId, u16, Payer), Status> {
    let d = grant_domain(&mut c, a[0])?;
    let k = u16::try_from(index)
        .ok()
        .filter(|&k| u64::from(k) < iod::IO_VECTOR_PAGES)
        .ok_or(Status::InvalidArgs)?;
    let dom = DomainId::from_raw(d.domain);
    // (one hold of the domain's `IODOM`, let go before the charge's gate: no `IOMMU`)
    let free = s.vector_state(dom, k) == Some(iod::VectorState::Free);
    if d.destroyed || !free {
        return Err(Status::BadState);
    }
    // (AC4: the interrupt this makes is charged to the domain's job, which may forbid interrupts: ACCESS_DENIED, nothing charged; the object takes
    // the payer, T329)
    let payer = c.jobs.at(|j| -> Result<Payer, Status> {
        let p = j
            .admit(d.job, abi::deny::INTERRUPT)
            .map_err(|e| e.status())?;
        iod::charge_vector(j, d.job).map_err(|e| e.status())?;
        Ok(p)
    })?;
    match c.vecs.grant_begin(c.ids, c.harts, dom, k, d.job) {
        Ok(v) => Ok((v, dom, k, payer)),
        Err(_) => {
            c.jobs.at(|j| iod::credit_vector(j, d.job));
            Err(Status::NoMemory)
        }
    }
}

/// How many times, and for how long each, a refused grant waits for the retires and credits of vectors already given up before it answers (ODV1).
const GRANT_RETRIES: u32 = 4;
/// How many times a create refused for want of what a destruction or a give-back ended meanwhile looks again before the refusal stands.
const MOVED_RETRIES: u32 = 16;
const GRANT_WAIT_NS: u64 = 50_000_000;
/// The fence bound in nanoseconds: all the sleeps of one [`wait_move`] together, as the move waited for has one fence to wait for.
const MOVE_WAIT_NS: u64 = 100_000_000;

/// `iodomain_grant_vector(domain, index) -> (interrupt, msi_address)` (8.3; the MSI-X data word is always `abi::iodomain::MSI_DATA`,
/// 1). The order of 11.2: under `OBJ` (with `IOMMU` inside for the index's state) the handle, the charge (the ledger under `OBJ`) and an
/// identity; its hart opens it; under `OBJ` then `IOMMU` the entry; the fence waited for with no lock held; under `OBJ` the object.
#[inline(never)] // (KT13: each call a frame of its own, not folded into the kernel's router)
pub fn iodomain_grant_vector<E: IoEnv>(e: &mut E, a: [u64; 6]) -> Reply {
    let index = a[1];
    // (ODV1: a refusal for the job's vector limit or for want of an identity or a route, while the vectors a close or a destroy gave up are still being retired and
    // credited, is not final: the grant helps that work along (asks the worker to look, lends it its priority) and looks again, a few times and each wait bounded, since a
    // hart may be slow to retire an identity. So `close` then `grant` at the limit does not fail for the worker's lateness)
    let mut tries = 0u32;
    let begun = loop {
        let seen = e.device_completions();
        let r = e
            .irq_iommu(|c, _, s, _| grant_begin_in(c, s, a, index))
            .unwrap_or(Err(Status::NotSupported));
        let refused = matches!(r, Err(Status::Quota | Status::NoMemory)) && tries < GRANT_RETRIES;
        // (the work a refusal waits for may end between the refusal and the look: a completion since `seen` says the refusal was of a state that is gone)
        let retry = refused
            && (e.irq(|c, _| c.vecs.settling() > 0).unwrap_or(false)
                || e.device_completions() != seen);
        if !retry {
            break r;
        }
        tries = tries.saturating_add(1);
        e.queue_device_work();
        e.wait_device_completion(seen, GRANT_WAIT_NS);
        // (a wait that ended with no completion made no progress: the retire waits for a hart that does not answer, and the refusal is final)
        if e.device_completions() == seen {
            tries = GRANT_RETRIES;
        }
    };
    let (v, d, k, payer) = match begun {
        Ok(x) => x,
        Err(s) => return err(s),
    };
    let r = grant_in(e, v, d, k, payer);
    // (a grant that failed gave its route back: its identity is retired and its charge credited by the device worker, in the background, ODV1)
    if r.is_err() {
        e.queue_device_work();
    }
    r
}

fn grant_in<E: IoEnv>(e: &mut E, v: VectorRef, d: DomainId, k: u16, payer: Payer) -> Reply {
    let cancel = |e: &mut E| {
        let _ = e.irq(|c, _| c.vecs.grant_cancel(c.ids, c.harts, v));
    };
    // the entry, once the identity is open (its hart opens it; a hart going offline meanwhile places it again; a hart that does not
    // answer within the bound: an identity on the calling hart instead, opened at once)
    let mut written = None;
    for attempt in 0..2 {
        if attempt == 1 {
            match e.irq(|c, _| c.vecs.grant_here(c.ids, c.harts, v)) {
                Some(Ok(())) => {}
                Some(Err(x)) => {
                    cancel(e);
                    return err(io_status(x));
                }
                None => {
                    cancel(e);
                    return err(Status::BadState);
                }
            }
        }
        if grant_written(e, v, &mut written) {
            break;
        }
    }
    match written {
        Some(Ok(_)) => {}
        Some(Err(x)) => {
            cancel(e);
            return err(io_status(x));
        }
        None => {
            // (not reached: an identity on the calling hart is open at once)
            cancel(e);
            return err(Status::NoMemory);
        }
    }
    if !wait_vector(e, d, k) {
        // 6.4: the vector is leaked (IO8) and the call is NO_MEMORY
        let _ = e.irq_iommu(|c, mem, s, _| c.vecs.abandon(s, mem, v));
        return err(Status::NoMemory);
    }
    let live = e.irq_iommu(|c, _, s, _| c.vecs.fenced(c.ids, c.harts, s, v));
    if live != Some(Ok(true)) {
        // (the domain's destruction began meanwhile: it ends the route after its own fence, 10.6)
        return err(Status::BadState);
    }
    resettle(e);
    grant_attach(e, v, k, payer)
}

/// The grant's entry, written once its identity is open (bounded): true when the write was tried (`written` says how it went).
fn grant_written<E: IoEnv>(
    e: &mut E,
    v: VectorRef,
    written: &mut Option<Result<Ticket, IoError>>,
) -> bool {
    wait_until(
        e,
        |e| e.aim_ready(v, false),
        |e| {
            let w = e.irq_iommu(|c, mem, s, fr| {
                // (a file frame, the first grant of its group of eight, only if the commit has room for it: T255. It is **prepaid** here, the ledger's gate before
                // the frame guard and the domain's lock, and settled after: the ledger is let go between the two, and another hart's fault could take the last
                // commit meanwhile, OSP4 part 2 review M2)
                let room = u64::from(c.jobs.at(|j| j.charge_own(Own::Io, 1).is_ok()));
                let mut f = DbFrames { db: fr.db(), mem };
                let mut k = Counted::new(&mut f, room);
                let r = c.vecs.grant_write(c.ids, &*c.harts, s, mem, &mut k, v);
                let net = k.net;
                fr.let_go();
                c.jobs.at(|j| settle_own_io(j, room, net));
                r
            });
            match w {
                Some(Err(IoError::NotDone)) => false,
                Some(x) => {
                    *written = Some(x);
                    true
                }
                None => {
                    *written = Some(Err(IoError::BadState));
                    true
                }
            }
        },
    )
}

/// 8.3, the end (ODV3, P14 (ii)): the object and the caller's handle are made first **with no `AIA`** (`hot::vector_create`: the caller's `HT` for the insert alone, then the
/// object's own lock; H4); then, in one hold of the interrupt table, `Vectors::attach` checks the route still live and the object still live, names the object and arms the
/// file. A route no longer live (a revoke, or its domain's destruction, came between): the new handle is closed and the call answers BAD_STATE (the object's burial calls
/// `revoke_begin`, which does nothing for a route that never had the object). An object closed already (a thread of the caller guessed the handle): the route is revoked as an
/// orphan in the same hold. No object (a full table, the quota): the route is revoked as an orphan (`AIA` + `IOMMU`), and the device worker completes the revoke (ODV1).
/// (AC4: the interrupt object is charged to `payer`, the domain's job, as the vector is)
fn grant_attach<E: IoEnv>(e: &mut E, v: VectorRef, k: u16, payer: Payer) -> Reply {
    // 1. the object and the handle: no `AIA`, no `IOMMU` held
    let made = e.create(
        payer,
        |view, t, room, jobs| hot::vector_create(view, t, room, v, payer, jobs),
        |objs, t, q| ipc::vector_object_create_in(objs, t, v, q),
    );
    let (h, obj) = match made.unwrap_or(Err(Status::BadState)) {
        Ok(x) => x,
        Err(x) => {
            // (no object: the vector is revoked like a closed one, and the call's drain completes it)
            let _ = e.irq_iommu(|c, mem, s, _| {
                let _ = c.vecs.revoke_orphan(s, mem, v);
            });
            return err(x);
        }
    };
    // 2. one hold of the interrupt table: the route and the object checked, the route named, the file armed
    let attached = e.irq_iommu(|c, mem, s, _| {
        let Some(mut view) = c.v else {
            // (not reached: a call's section has its view. The route is not left live with no object all the same)
            let _ = c.vecs.revoke_orphan(s, mem, v);
            return Attached::Refused;
        };
        let r = c.vecs.attach(&mut view, mem, v, obj);
        if r == Attached::ObjectGone {
            let _ = c.vecs.revoke_orphan(s, mem, v);
        }
        r
    });
    if attached == Some(Attached::Done) {
        return Ok((Some(h.0), Some(IoDomains::vector_address(k))));
    }
    // (`attached` None: a machine with no interrupt table, which has no routes either: the grant's earlier sections did not run, so there is no route to revoke)
    // 3. refused: the new handle goes (it may be gone already), and the call answers as a revoked route does
    #[cfg(not(feature = "fault-grant-keeps-handle"))]
    e.close_new(h, obj);
    err(Status::BadState)
}

/// The last handle of a vector object went (its cleanup, under `OBJ`, may run inside another call's critical section): 8.5 revoke,
/// steps 1 to 3 under `IOMMU` (nothing waits). The kernel's drain (`settle_vectors`) completes it with no lock held before the call
/// that closed the handle returns.
pub fn vector_closed<D: DomDir, P: PhysMem64, R: Regs>(
    vecs: &mut Vectors,
    s: &mut Io<'_, D, R>,
    mem: &P,
    v: VectorRef,
) {
    let _ = vecs.revoke_begin(s, mem, v);
}

/// The device worker's unit of work (ODV1; the `run` of `deferred::DEVICE_UNIT`), each part bounded: the destructions begun under other locks (at most 4
/// domains), the moves a hart's evacuation began (at most 64 vectors), then the vectors' revokes whose fences are outstanding (at most 16: each waited for with
/// no lock held, then the file freed and the identities ended) and the charges of the routes whose identities are all free. **Nothing here waits for another
/// hart's retire**: a route whose identity is still being retired comes back with the item the hart's retire queues (`aia::deliver`). True when any of it made
/// progress, and whether a part hit its cap, so the caller queues the item again while a destruction is unfinished or a cap was hit (`More`).
pub fn device_unit<E: IoEnv>(e: &mut E) -> (bool, bool) {
    device_unit_capped(e, UNIT_CAPS)
}

/// How much one unit does of each part: destructions, moves, vector revokes.
pub const UNIT_CAPS: (usize, usize, usize, usize) = (4, 64, 16, 64);

/// [`device_unit`] with its caps given (the host test of the cap rule runs it with small ones: the identity pool of the test machine has fewer than 64 vectors).
pub fn device_unit_capped<E: IoEnv>(e: &mut E, caps: (usize, usize, usize, usize)) -> (bool, bool) {
    let (d, m, v, p) = (
        drain_destructions(e, caps.0),
        settle_moves_n(e, caps.1),
        settle_vectors_unit(e, caps.2),
        place_vectors(e, caps.3),
    );
    // (progress, and whether more is to do: a part stopped at its cap, the kernel adds that a destruction is unfinished: the item is queued again)
    let progress = d.saturating_add(m).saturating_add(v).saturating_add(p) > 0;
    (
        progress,
        d >= caps.0 || m >= caps.1 || v >= caps.2 || p >= caps.3,
    )
}

/// The vectors' share of the unit: every revoke whose fence is outstanding (waited for, then its file freed and its identities ended: `revoke_end`), up to
/// `max`, then the charges of the routes whose identities are all free (`take_spent`, which also names the object of a domain whose last route this was:
/// TERMINATED rises on it). Returns how many things it did. Polls nothing.
fn settle_vectors_unit<E: IoEnv>(e: &mut E, max: usize) -> usize {
    let mut did = 0usize;
    // (the revoking list: the next route after the one this step looks at, taken before it, since the step may take its route off the list; a route that left the list
    // meanwhile loses the place, and the look starts again at the head. Bounded by `max` routes looked at and by the same count of restarts)
    let mut next: Option<Option<VectorRef>> = None;
    let mut looks = 0usize;
    while did < max && looks < max.saturating_mul(2) {
        looks = looks.saturating_add(1);
        let Some(Some((v, after))) = e.irq(|c, _| {
            let v = match next {
                None => c.vecs.next_revoking(),
                Some(None) => None,
                Some(Some(n)) if c.vecs.state(n) == Some(RState::Revoking) => Some(n),
                Some(Some(_)) => c.vecs.next_revoking(),
            }?;
            // (the route after it, taken in the same hold: the step may take its route off the list)
            Some((v, c.vecs.revoking_after(v)))
        }) else {
            break;
        };
        next = Some(after);
        let Some(Some((d, k))) = e.irq(|c, _| c.vecs.vector_of(v)) else {
            continue;
        };
        did = did.saturating_add(1);
        if !wait_vector(e, d, k) {
            let _ = e.irq_iommu(|c, mem, s, _| c.vecs.revoke_abandon(s, mem, v));
            continue;
        }
        let ended = e.irq_iommu(|c, mem, s, fr| {
            let mut f = DbFrames { db: fr.db(), mem };
            let mut k = Counted::new(&mut f, 0);
            let r = c.vecs.revoke_end(c.ids, c.harts, s, mem, &mut k, v);
            let net = k.net;
            fr.let_go(); // (the credit's gate comes before the frame guard)
            c.jobs.at(|j| settle_own_io(j, 0, net));
            r
        });
        if !matches!(ended, Some(Ok(()))) {
            did = did.saturating_sub(1); // (a destruction's, not over: the unit does not count it, and the revokes behind it go first next time)
            let _ = e.irq(|c, _| c.vecs.revoking_to_back(v));
        }
    }
    // the charges of routes whose identities are all free: the harts' retires that finished them queued this item (a route still retiring comes back with its
    // hart's queue; the unit does not wait for it)
    loop {
        let more = e.irq(|c, _| {
            let (job, term) = c.vecs.take_spent_term()?;
            c.jobs.at(|j| iod::credit_vector(j, job));
            c.vecs.credited();
            Some(term)
        });
        match more {
            Some(Some(term)) => {
                did = did.saturating_add(1);
                if let Some(tag) = term {
                    // (the domain's last route: its destruction is over on both sides. Raised after the credit, outside the table's lock)
                    raise_terminated(e, tag);
                }
            }
            _ => break,
        }
    }
    if did > 0 {
        e.destruction_ended();
    }
    did
}

/// The placements the first waits and acknowledgements requested (ODV2, owner answer 4), at most `max`: each `next_request` names a route and the file the caller's hart
/// had, and `move_vector_to` moves the route there (an identity on that file, the entry rewritten with one store, the fence, the old identity retired). A placement the
/// file had no room for, or that stayed busy past its bound, or whose fence timed out, is asked again: the route is unplaced, and the next first wait or acknowledgement
/// requests it once more. A route that ended meanwhile is nobody's. Returns how many it looked at.
fn place_vectors<E: IoEnv>(e: &mut E, max: usize) -> usize {
    let mut did = 0usize;
    while did < max {
        let Some(Some((v, f))) = e.irq(|c, _| c.vecs.words().next_request()) else {
            break;
        };
        did = did.saturating_add(1);
        // (cancelled by an `interrupt_deliver_here` since the request was taken: nothing to do)
        if e.irq(|c, _| c.vecs.words().still_taken(v)) != Some(true) {
            continue;
        }
        let r = move_vector_to(e, v, Some(f));
        // (the worker's own account: `debug_stat` 371 and 372)
        let _ = e.irq(|c, _| {
            let w = c.vecs.words();
            match r {
                Ok(()) => {
                    if w.finish_place(v) {
                        w.count_placed();
                    }
                }
                Err(MoveError::Dead) => {}
                Err(MoveError::NoMemory | MoveError::Busy) => w.unplace(v),
            }
        });
    }
    did
}

/// Move vector `v` to the calling hart (`interrupt_deliver_here`: 8.5): an identity here, the entry's notice rewritten with one store, the fence, then the old
/// identity retired. A move already in flight is waited for first (bounded).
pub fn move_vector_here<E: IoEnv>(e: &mut E, v: VectorRef) -> Result<(), MoveError> {
    move_vector_to(e, v, None)
}

/// [`move_vector_here`], or the move to file `to` (the device worker's placement).
fn move_vector_to<E: IoEnv>(e: &mut E, v: VectorRef, to: Option<u16>) -> Result<(), MoveError> {
    let mut started = Err(MoveError::Busy);
    wait_move(e, v, |e| {
        started = e
            .irq(|c, _| match to {
                // (a placement the worker took is made in the same section of `AIA` that checks it was not cancelled: an `interrupt_deliver_here` that cancels it then
                // moves under `AIA` itself, so its move is the later one)
                Some(_) if !c.vecs.words().still_taken(v) => Ok(Moved::Stays),
                Some(f) => c.vecs.move_to(c.ids, c.harts, v, f),
                None => c.vecs.move_here(c.ids, c.harts, v),
            })
            .unwrap_or(Err(MoveError::Dead));
        !matches!(started, Err(MoveError::Busy))
    });
    let r = match started? {
        Moved::Stays => Ok(()),
        Moved::Retarget => retarget(e, v),
    };
    resettle(e);
    r
}

/// A fence named an identity its route had moved away from meanwhile (a hart went offline during a grant or a move): the moves are
/// settled now, before the call returns (8.5).
fn resettle<E: IoEnv>(e: &mut E) {
    if e.irq(|c, _| c.vecs.take_resettle()) == Some(true) {
        e.queue_device_work();
    }
}

/// A busy route's retarget (8.5, a move): the entry rewritten to the route's open identity, the fence, then the identities it left
/// retired. A route that is not open yet is waited for (bounded); a revoke or a destruction meanwhile ends the move. `Ok` when the
/// entry names the route's open identity; `Busy` when it did not open within the bound (the move is left to the settle that its
/// opening asks for); `Dead` when the vector is being revoked or its domain destroyed, or the fence did not complete (leaked).
fn retarget<E: IoEnv>(e: &mut E, v: VectorRef) -> Result<(), MoveError> {
    let r = retarget_busy(e, v);
    e.note_move_end(); // (the route is idle again, whatever `r` says: a `wait_move` may sleep for it)
    r
}

fn retarget_busy<E: IoEnv>(e: &mut E, v: VectorRef) -> Result<(), MoveError> {
    let mut queued = None;
    let ok = wait_until(
        e,
        |e| e.aim_ready(v, false),
        |e| {
            let r = e.irq_iommu(|c, mem, s, _| c.vecs.retarget_begin(c.ids, &*c.harts, s, mem, v));
            match r {
                Some(Err(IoError::NotDone)) => false,
                Some(x) => {
                    queued = Some(x);
                    true
                }
                None => true,
            }
        },
    );
    if !ok {
        let _ = e.irq(|c, _| c.vecs.unbusy(v));
        return Err(MoveError::Busy);
    }
    match queued {
        Some(Ok(Some(_))) => {}
        Some(Ok(None)) => return Ok(()), // (the entry names it already)
        _ => return Err(MoveError::Dead), // (the vector is being revoked or its domain destroyed)
    }
    let Some(Some((d, k))) = e.irq(|c, _| c.vecs.vector_of(v)) else {
        let _ = e.irq(|c, _| c.vecs.unbusy(v));
        return Err(MoveError::Dead);
    };
    if !wait_vector(e, d, k) {
        let _ = e.irq_iommu(|c, mem, s, _| c.vecs.abandon(s, mem, v));
        return Err(MoveError::Dead);
    }
    match e.irq_iommu(|c, _, s, _| c.vecs.fenced(c.ids, c.harts, s, v)) {
        Some(Ok(true)) => Ok(()),
        // (a refused `fenced` left the route as it was: still ours to free)
        Some(Err(_)) => {
            let _ = e.irq(|c, _| c.vecs.unbusy(v));
            Err(MoveError::Dead)
        }
        _ => Err(MoveError::Dead),
    }
}

/// Finish the moves a hart's evacuation began (8.5, hart offline: `hart_set_online`, with no lock held after the evacuation): for
/// each live vector whose entry does not name its open identity, the retarget. Bounded by the vectors.
pub fn settle_moves<E: IoEnv>(e: &mut E) {
    let _ = settle_moves_n(e, 4096);
}

/// [`settle_moves`] for at most `max` vectors: how many it retargeted.
fn settle_moves_n<E: IoEnv>(e: &mut E, max: usize) -> usize {
    let mut n = 0;
    while n < max {
        let Some(Some(v)) = e.irq(|c, _| {
            c.vecs.take_resettle();
            c.vecs.next_to_settle(c.ids)
        }) else {
            break;
        };
        let _ = retarget(e, v);
        n = n.saturating_add(1);
    }
    n
}

/// `interrupt_ack` on an interrupt object (8.5): for a vector, the file protocol in one take of the object's lock and, the first time, the request that the vector be
/// placed on the calling hart's file (the device worker makes it, ODV2); `None` for a wired source (the kernel's own path). The kernel runs this over the call's own
/// view (`iommu::interrupt_ack_vector`, no `OBJ0`); this is the same steps over an environment's `irq` section, for the host tests.
#[inline(never)] // (KT13: each call a frame of its own, not folded into the kernel's router)
pub fn interrupt_ack_vector<E: IoEnv>(e: &mut E, a: [u64; 6]) -> Option<Reply> {
    let r = e.irq(|c, mem| -> Option<Result<(u64, bool), Status>> {
        let (Some((handles, _)), Some(mut objs)) = (c.caller, c.v) else {
            return Some(Err(Status::BadState));
        };
        let (obj, kind) = match kcore::ipc_dev::interrupt_kind_of(
            &objs,
            &handles,
            Handle(a[0]),
            Rights::MANAGE,
        ) {
            Ok(x) => x,
            Err(s) => return Some(Err(s)),
        };
        let v = kind?;
        let rw = c.vecs.words();
        Some(kcore::iovec::ack_call(
            &rw,
            &mut objs,
            mem,
            obj,
            v,
            c.harts.here(),
        ))
    })??;
    Some(match r {
        Ok((claims, requested)) => {
            if requested {
                e.queue_device_work();
            }
            Ok((Some(claims), None))
        }
        Err(s) => err(s),
    })
}

/// `interrupt_deliver_here(interrupt)` on a vector (8.5): needs the acknowledge right (MANAGE); BAD_STATE for a dead vector, NO_MEMORY
/// when the calling hart has no free identity. `None` for a wired source (the kernel re-aims it as an acknowledgement does).
#[inline(never)] // (KT13: each call a frame of its own, not folded into the kernel's router)
pub fn interrupt_deliver_here_vector<E: IoEnv>(e: &mut E, a: [u64; 6]) -> Option<Reply> {
    let r = e.irq(|c, _| -> Option<Result<(VectorRef, bool), Status>> {
        let (Some((handles, _)), Some(objs)) = (c.caller, c.v) else {
            return Some(Err(Status::BadState));
        };
        match kcore::ipc_dev::interrupt_kind_of(&objs, &handles, Handle(a[0]), Rights::MANAGE) {
            Ok((_, Some(v))) => {
                if c.vecs.state(v) != Some(RState::Live) {
                    return Some(Err(Status::BadState)); // (a dead vector: its route ended or is ending)
                }
                // (an explicit placement is the vector's placement: no first wait moves it again)
                Some(Ok((v, c.vecs.words().mark_placed(v))))
            }
            Ok((_, None)) => None,
            Err(s) => Some(Err(s)),
        }
    })??;
    Some(match r {
        Ok((v, cancelled)) => {
            let r = deliver_here_move(e, v);
            if r.is_err() && cancelled {
                // (nothing changed: the placement it cancelled is asked again by the next wait)
                let _ = e.irq(|c, _| c.vecs.words().restore_unplaced(v));
            }
            r
        }
        Err(s) => err(s),
    })
}

/// The move of `interrupt_deliver_here` for vector `v`, which returns OK only when the entry names an identity on this hart: another move holding the vector past the
/// bound ends within its own fence bound, completed or leaked, so it is tried again, a few times.
pub fn deliver_here_move<E: IoEnv>(e: &mut E, v: VectorRef) -> Reply {
    let mut r = Err(MoveError::Busy);
    for _ in 0..4 {
        r = move_vector_here(e, v);
        if !matches!(r, Err(MoveError::Busy)) {
            break;
        }
    }
    match r {
        Ok(()) => Ok((None, None)),
        Err(MoveError::NoMemory) => err(Status::NoMemory),
        Err(MoveError::Dead | MoveError::Busy) => err(Status::BadState),
    }
}

/// The first `object_wait` on a vector object (8.5, placement): the request that it be placed on the calling hart's file, once (ODV2: the device worker makes the
/// placement). One look when no vector is unplaced. The kernel runs this over the call's view with no `OBJ0` (`iommu::request_placement`); this is the same over an
/// environment's `irq` section, for the host tests.
pub fn first_wait_vector<E: IoEnv>(e: &mut E, h: Handle) {
    let asked = e.irq(|c, _| {
        if c.vecs.unplaced() == 0 {
            return false;
        }
        let (Some((handles, _)), Some(objs)) = (c.caller, c.v) else {
            return false;
        };
        let Ok((_, Some(v))) = kcore::ipc_dev::interrupt_kind_of(&objs, &handles, h, Rights::WAIT)
        else {
            return false;
        };
        c.vecs.words().claim_place(v, c.harts.here().unwrap_or(0))
    });
    if asked == Some(true) {
        e.queue_device_work();
    }
}
