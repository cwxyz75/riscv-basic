//! The device-domain and interrupt functions of `kcore::ipc` over a [`View`] (ODV3), for the calls that run with no `OBJ0`: `iodomain_of`,
//! `iodomain_mark_destroyed`, `iodomain_fault_read_done`, `iodomain_fault_added`, `interrupt_of`, `interrupt_kind_of`, `interrupt_ack` (wired), `resource_of`,
//! `job_of` and `payer_of`, each one take of the object's own lock (`OBJ`) and no other.
//!
//! **One implementation.** The `&mut Kobjs` entry points of `kcore::ipc` (and the `&Registry` ones, which read only) run this code: the reads over the registry's slot
//! cells (`*_cells`, which a view reaches as `View::cells`), the writes over the registry's own view (`Registry::view`), as `ipc_hot` does. A lookup of a handle takes no
//! lock (`Lookup::get`, OD276); the object's lock is taken once, around the kind and rights check and the read or the change.

use crate::hview::Lookup;
use crate::ipc::{IoDomainRef, KObj, VectorRef};
use crate::job::JobId;
use crate::object::{ObjId, SlotCells};
use crate::observe::{Settled, View};
use abi::rights::{kind, Need, Rights};
use abi::signals;
use abi::status::Status;
use abi::Handle;

/// The domain of a device-domain handle that carries `need`: (object, store domain, job, whether it is marked destroyed), read in one take of the object's lock.
pub fn iodomain_of(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Domain>>,
) -> Result<IoDomainRef, Status> {
    iodomain_of_cells(v.cells(), table, h, need)
}

/// [`iodomain_of`] over the slot cells alone.
pub(crate) fn iodomain_of_cells(
    cells: &dyn SlotCells<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Domain>>,
) -> Result<IoDomainRef, Status> {
    let (r, d) = crate::ipc::resolve_in(
        cells,
        table,
        h,
        Some(abi::info::kind::DEVICE_DOMAIN),
        need.into().rights(),
        |o, _| match o {
            KObj::IoDomain(d) => Ok((d.domain, d.job, d.destroyed)),
            _ => Err(Status::WrongType),
        },
    )?;
    let (domain, job, destroyed) = d?;
    Ok(IoDomainRef {
        obj: r.id,
        domain,
        job,
        destroyed,
    })
}

/// Mark a device-domain object destroyed (`iodomain_destroy`): **one take** of the object's lock, nothing else held; true if it was not already.
pub fn iodomain_mark_destroyed(v: &mut View<'_, KObj>, obj: ObjId) -> bool {
    v.with_obj(obj, |o| match o {
        KObj::IoDomain(d) => !core::mem::replace(&mut d.destroyed, true),
        _ => false,
    })
    .unwrap_or(false)
}

/// A fault record numbered `seq` was added to the domain's ring (the fault-queue interrupt, and a create's tag section): DEVICE_FAULT is raised and **asserted**
/// (WOB3), whether or not it was up, in one take of the object's lock. False if `obj` is not a device-domain object.
pub fn iodomain_fault_added(v: &mut View<'_, KObj>, obj: ObjId, seq: u64) -> bool {
    v.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::IoDomain(d)) => {
            d.fault_added(seq);
            Settled {
                out: true,
                changed: true,
                asserted: signals::DEVICE_FAULT,
                arrived: None,
            }
        }
        _ => crate::ipc::refused(false),
    })
    .unwrap_or(false)
}

/// The read of a domain's ring that saw `seen` records ever added is done and `more` are left (`iodomain_fault_read`): DEVICE_FAULT follows, one take of the
/// object's lock (`IoDomainObj::fault_read_done`). False if `obj` is not a device-domain object.
pub fn iodomain_fault_read_done(v: &mut View<'_, KObj>, obj: ObjId, more: bool, seen: u64) -> bool {
    v.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::IoDomain(d)) => {
            let changed = d.fault_read_done(more, seen);
            Settled {
                out: true,
                changed,
                asserted: 0,
                arrived: None,
            }
        }
        _ => crate::ipc::refused(false),
    })
    .unwrap_or(false)
}

/// The source of an interrupt object handle that carries `need`.
pub fn interrupt_of(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(ObjId, u32), Status> {
    interrupt_of_cells(v.cells(), table, h, need)
}

/// [`interrupt_of`] over the slot cells alone.
pub(crate) fn interrupt_of_cells(
    cells: &dyn SlotCells<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(ObjId, u32), Status> {
    let (r, irq) = crate::ipc::resolve_in(
        cells,
        table,
        h,
        Some(abi::info::kind::INTERRUPT),
        need,
        |o, _| match o {
            KObj::Interrupt(i) => Ok(i.irq),
            _ => Err(Status::WrongType),
        },
    )?;
    Ok((r.id, irq?))
}

/// An interrupt object handle that carries `need`: the object and its vector route (`None` for a wired source).
pub fn interrupt_kind_of(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(ObjId, Option<VectorRef>), Status> {
    interrupt_kind_of_cells(v.cells(), table, h, need)
}

/// [`interrupt_kind_of`] over the slot cells alone.
pub(crate) fn interrupt_kind_of_cells(
    cells: &dyn SlotCells<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(ObjId, Option<VectorRef>), Status> {
    let (r, vr) = crate::ipc::resolve_in(
        cells,
        table,
        h,
        Some(abi::info::kind::INTERRUPT),
        need,
        |o, _| match o {
            KObj::Interrupt(i) => Ok(i.vector),
            _ => Err(Status::WrongType),
        },
    )?;
    Ok((r.id, vr?))
}

/// Acknowledge a wired interrupt object: BAD_STATE unless the source fired (one take of the object's lock). Returns the source to unmask and the number of claims
/// so far.
pub fn interrupt_ack(v: &mut View<'_, KObj>, obj: ObjId) -> Result<(u32, u64), Status> {
    v.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Interrupt(i)) if i.fired && i.vector.is_none() => {
            i.fired = false;
            Settled {
                out: Ok((i.irq, i.claims)),
                changed: true,
                asserted: 0,
                arrived: None,
            }
        }
        Some(KObj::Interrupt(_)) => crate::ipc::refused(Err(Status::BadState)),
        _ => crate::ipc::refused(Err(Status::BadHandle)),
    })
    .unwrap_or(Err(Status::BadHandle))
}

/// Is `id` the live interrupt object of source `irq` (one take of its lock)?
pub fn interrupt_owns(v: &View<'_, KObj>, id: ObjId, irq: u32) -> bool {
    v.with_obj(id, |o| matches!(o, KObj::Interrupt(i) if i.irq == irq))
        .unwrap_or(false)
}

/// Check that `h` is a root resource handle with MANAGE (the right to mint).
pub fn resource_of(v: &View<'_, KObj>, table: &dyn Lookup, h: Handle) -> Result<(), Status> {
    resource_of_cells(v.cells(), table, h)
}

/// [`resource_of`] over the slot cells alone.
pub(crate) fn resource_of_cells(
    cells: &dyn SlotCells<KObj>,
    table: &dyn Lookup,
    h: Handle,
) -> Result<(), Status> {
    crate::ipc::resolve_in(
        cells,
        table,
        h,
        Some(abi::info::kind::RESOURCE),
        Rights::MANAGE,
        |_, _| (),
    )
    .map(|_| ())
}

/// The job behind a job handle that carries `need`.
pub fn job_of(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Job>>,
) -> Result<JobId, Status> {
    job_of_cells(v.cells(), table, h, need)
}

/// [`job_of`] over the slot cells alone.
pub(crate) fn job_of_cells(
    cells: &dyn SlotCells<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Job>>,
) -> Result<JobId, Status> {
    let (_, j) = crate::ipc::resolve_in(
        cells,
        table,
        h,
        Some(abi::info::kind::JOB),
        need.into().rights(),
        |o, _| match o {
            KObj::Job(j) => Ok(j.id),
            _ => Err(Status::WrongType),
        },
    )?;
    j
}

/// The job a creating call charges (AC4, SYSCALLS.md P5): 0 is the caller's own job `own`; any other value must be a job handle with MANAGE (BAD_HANDLE, WRONG_TYPE,
/// ACCESS_DENIED, in that order, as `job_of` gives them).
pub fn payer_of(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    own: JobId,
    value: u64,
) -> Result<JobId, Status> {
    payer_of_cells(v.cells(), table, own, value)
}

/// [`payer_of`] over the slot cells alone.
pub(crate) fn payer_of_cells(
    cells: &dyn SlotCells<KObj>,
    table: &dyn Lookup,
    own: JobId,
    value: u64,
) -> Result<JobId, Status> {
    if value == 0 {
        Ok(own)
    } else {
        job_of_cells(cells, table, Handle(value), Rights::MANAGE)
    }
}

/// Is `id` the live interrupt object of vector route `vr` (one take of its lock)? What a grant's attach checks before the route names the object.
pub fn interrupt_is_vector(v: &View<'_, KObj>, id: ObjId, vr: VectorRef) -> bool {
    v.with_obj(
        id,
        |o| matches!(o, KObj::Interrupt(i) if i.vector == Some(vr)),
    )
    .unwrap_or(false)
}

/// A VMO handle (`iodomain_map`'s): the handle's rights and the VMO's id, in one take of the object's lock (WRONG_TYPE for an object that is not a VMO; the
/// caller checks the rights it needs, after the kind of VMO: 4.3's order).
pub fn vmo_of(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
) -> Result<(crate::ipc::ObjRef, crate::aspace::VmoRef), Status> {
    let (r, id) = crate::ipc::resolve_in(
        v.cells(),
        table,
        h,
        Some(abi::info::kind::VMO),
        Rights::NONE,
        |o, _| match o {
            KObj::Vmo(id, _) => Some(*id),
            _ => None,
        },
    )?;
    Ok((r, id.ok_or(Status::WrongType)?))
}

/// [`payer_of`], with **a use of the job taken** (`Jobs::retain`) while it is known live: for a job handle, inside the one take of the job object's lock that resolves
/// it (a live job object holds a use of its record, so the record cannot be freed and its ledger slot reused under the retain); for 0, the caller's own job, which the
/// caller's process holds a use of for as long as one of its threads is in a call. The caller gives the use back (`Jobs::release`) on every path once the creation
/// is made or refused. Why: with no `HT` held across a call's steps, a sibling's close of the job handle could otherwise free the record between the lookup and a
/// later admit, retain or charge, which would reach a freed record or a job made later in the same slot (the follow-up's review, finding 1; `hot::payer_take`'s
/// reason, OSP5 review finding 1).
pub fn job_held(
    v: &View<'_, KObj>,
    table: &dyn Lookup,
    own: JobId,
    value: u64,
    jobs: &mut dyn crate::job::JobsAt,
) -> Result<JobId, Status> {
    if value == 0 {
        // (a caller's own job has its process's use; one whose last use went (a host world's caller with no process) is refused as `admit` would refuse it)
        return if jobs.at(|j| j.try_retain(own)) {
            Ok(own)
        } else {
            Err(Status::BadState)
        };
    }
    let (_, j) = crate::ipc::resolve_in(
        v.cells(),
        table,
        Handle(value),
        Some(abi::info::kind::JOB),
        Rights::MANAGE,
        |o, _| match o {
            KObj::Job(j) => {
                // (a live job object holds a use of its record: this never fails, and the record cannot go under it)
                if jobs.at(|l| l.try_retain(j.id)) {
                    Ok(j.id)
                } else {
                    Err(Status::BadState)
                }
            }
            _ => Err(Status::WrongType),
        },
    )?;
    j
}
