//! The VMO calls (TS3b): create, physical creation, size, commit, read and write. (The two-argument `vmo_create_dma` and `vmo_phys_addr`
//! are gone, with their numbers (AC1, IOMMU-SPEC 4.8): `vmo_create_dma_in` is in `iodomain`'s calls.)

use crate::{fail, Ctx, Reply};
use abi::limits::MAX_MSG_BYTES;
use abi::rights::{Rights, VmoRights};
use abi::status::Status;
use abi::syscall as nr;
use abi::Handle;
use kcore::aspace::VmoRef;
use kcore::ipc;
use kcore::job::{JobId, Payer};
use kcore::pagetable::PhysMem;
use kcore::usercopy::{copy_from_user_in, verify_writable_in};
use kcore::vmofam::MemAccess;

/// `None`: `n` is not a VMO call (the caller handles it). Each call is a frame of its own (KT13): this one only routes.
pub fn vmo_call<M: PhysMem>(n: usize, a: [u64; 6], c: &mut Ctx<'_, M>) -> Option<Reply> {
    let a = &a;
    let r = match n {
        nr::VMO_CREATE => vmo_create(a, c),
        nr::PAGER_CREATE_VMO => pager_create_vmo(a, c),
        nr::VMO_CREATE_PHYSICAL => vmo_create_physical(a, c),
        nr::VMO_COMMIT => vmo_commit(a, c),
        nr::VMO_READ | nr::VMO_WRITE => vmo_rw(n, a, c),
        _ => return None,
    };
    Some(r)
}

/// The job `value` names (0: the caller's own) as the payer of a new VMO, and whether its policy lets it make one (AC4).
fn payer<M: PhysMem>(c: &mut Ctx<'_, M>, value: u64) -> Result<Payer, Status> {
    crate::payer_admit(
        &c.objs,
        &c.handles,
        c.job,
        c.mem.ledger(),
        (value, abi::deny::VMO),
    )
}

/// What a handle to a VMO this call made carries: `rights`, without EXECUTE when the code-creation policy of the job that owns the new object (`payer`'s) says it may
/// not make executable memory (DL3, OD423, `abi::deny::MAKE_EXEC`). Not a refusal: the VMO is made, it just cannot be executed. A read of the lock-free policy.
pub fn made_rights<M: PhysMem>(mem: &mut dyn MemAccess<M>, payer: Payer, rights: Rights) -> Rights {
    if mem.ledger().at(|j| j.may_make_exec(payer.job())) {
        rights
    } else {
        Rights(rights.0 & !VmoRights::EXECUTE.bits())
    }
}

/// The object of a new VMO `id` and the caller's handle to it, with `rights`, charged to `payer`; without them the VMO goes again.
#[inline(never)]
fn vmo_publish<M: PhysMem>(c: &mut Ctx<'_, M>, id: VmoRef, rights: Rights, payer: Payer) -> Reply {
    // (the VMO's section ends before its object is made: OSP4 part 2, `OBJ` before `VMO` and the ledger's gate)
    c.mem.end();
    let mut quota = ipc::Quota::new(c.mem.ledger(), payer);
    match ipc::vmo_object_create_with(&mut c.objs, c.handles.table(), id, rights, &mut quota) {
        Ok(h) => Ok((Some(h.0), None)),
        Err(e) => {
            let f = c.mem.fam(id);
            let _ = f.vmos.release(f.mm, f.jobs, id.id);
            fail(e)
        }
    }
}

/// A **shared** read-only view of VMO `id` (T342, OD305): an object over the same VMO with a handle carrying READ, MAP, DUPLICATE, TRANSFER and INSPECT (never WRITE,
/// so no mapping is writable and no write is allowed through it; a child made from it copies on write and the original never changes), charged to `payer` as one
/// object and no page. The object takes a reference of its own on the VMO (`retain`), and gives it back if the charge or the table refuses, so the VMO outlives
/// every view and the holder of the reference that made it (the kernel's, for the device tree) keeps it for good. QUOTA, NO_MEMORY from the object's charge and the
/// handle table; BAD_STATE if the VMO is gone (not reachable while its holder holds it).
#[inline(never)]
pub fn vmo_view_object<M: PhysMem>(
    objs: &mut kcore::ipc::Kobjs,
    handles: &mut crate::Handles<'_>,
    mem: &mut dyn MemAccess<M>,
    id: VmoRef,
    payer: Payer,
) -> Result<Handle, Status> {
    let rights = Rights(
        Rights::READ.0
            | VmoRights::MAP.bits()
            | Rights::DUPLICATE.0
            | Rights::TRANSFER.0
            | Rights::INSPECT.0,
    );
    mem.fam(id)
        .vmos
        .retain(id.id)
        .map_err(|_| Status::BadState)?;
    // (the section ends before the object is made: OSP4 part 2; the object and the handle are made the hot way, ODV3: the caller's table for the insert alone)
    mem.end();
    let made = crate::iodomain::make_object(
        objs,
        handles,
        mem.ledger(),
        |v, t, room, jobs| ipc::hot::vmo_object_create(v, t, room, (id, rights), payer, jobs),
        |objs, t, q| ipc::vmo_object_create_with(objs, t, id, rights, q),
        payer,
    )
    .0;
    if made.is_err() {
        let f = mem.fam(id);
        let _ = f.vmos.release(f.mm, f.jobs, id.id);
    }
    made
}

/// `vmo_create(bytes, job, flags)`: a0 is a size in bytes, rounded up to whole pages; a1 the job the memory is charged to (a handle with
/// MANAGE), or 0 for the caller's own.
#[inline(never)]
fn vmo_create<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    if a[2] & abi::vmo_flags::LARGE != 0 {
        return vmo_create_large(a, c);
    }
    if a[0] == 0
        || a[0] > abi::user::TOP
        || a[2] & !(abi::vmo_flags::RESIZABLE | abi::vmo_flags::RESERVE) != 0
    {
        return fail(Status::InvalidArgs);
    }
    let pages = a[0].div_ceil(4096);
    let payer = match payer(c, a[1]) {
        Ok(j) => j,
        Err(e) => return fail(e),
    };
    let job = payer.job();
    let reserve = a[2] & abi::vmo_flags::RESERVE != 0;
    let id = match vmo_create_made(
        c.mem,
        (pages, a[0], job),
        (reserve, a[2] & abi::vmo_flags::RESIZABLE != 0),
    ) {
        Ok(id) => id,
        Err(e) => return fail(e),
    };
    // (the handle's object is charged to the job the memory is charged to)
    // (the VMO's section ends before its object is made: OSP4 part 2, `OBJ` before `VMO` and the ledger's gate)
    c.mem.end();
    // (OD213 (6): only a RESERVE VMO's handle carries COMMIT, the right to charge its job by committing; an ordinary one is committed with WRITE)
    let rights = made_rights(
        c.mem,
        payer,
        if reserve {
            Rights(Rights::VMO.0 | VmoRights::COMMIT.bits())
        } else {
            Rights::VMO
        },
    );
    let mut quota = ipc::Quota::new(c.mem.ledger(), payer);
    match ipc::vmo_object_create_with(&mut c.objs, c.handles.table(), id, rights, &mut quota) {
        Ok(h) => Ok((Some(h.0), None)),
        Err(e) => {
            vmo_create_unmake(c.mem, id);
            fail(e)
        }
    }
}

/// Does `vmo_create(bytes, job, flags)` take the hot path (OSP5)? Not LARGE (its blocks are made in sections of their own), and arguments `vmo_create`
/// accepts (an INVALID_ARGS is the full path's to answer, before the job's handle is looked at).
pub fn vmo_create_hot_args(a: &[u64; 6]) -> bool {
    a[2] & abi::vmo_flags::LARGE == 0
        && a[0] != 0
        && a[0] <= abi::user::TOP
        && a[2] & !(abi::vmo_flags::RESIZABLE | abi::vmo_flags::RESERVE) == 0
}

/// The store half of a `vmo_create` whose arguments [`vmo_create_hot_args`] accepted, for the kernel's hot path (OSP5): the VMO made in a section of
/// `mem`, charged to `payer`'s job (QUOTA, NO_MEMORY: nothing made), the section ended (before the object's lock, OSP4 part 2, `OBJ` before `VMO` and
/// the ledger's gate), and the id and the rights its handle carries (`vmo_create`'s). The object is the caller's to make (`ipc::hot::vmo_object_create`); if it is
/// not, [`vmo_create_unmake`] gives the VMO back.
pub fn vmo_create_store<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
    payer: Payer,
) -> Result<(VmoRef, Rights), Status> {
    let reserve = a[2] & abi::vmo_flags::RESERVE != 0;
    let id = vmo_create_made(
        mem,
        (a[0].div_ceil(4096), a[0], payer.job()),
        (reserve, a[2] & abi::vmo_flags::RESIZABLE != 0),
    )?;
    mem.end();
    let rights = made_rights(
        mem,
        payer,
        if reserve {
            Rights(Rights::VMO.0 | VmoRights::COMMIT.bits())
        } else {
            Rights::VMO
        },
    );
    Ok((id, rights))
}

/// A VMO [`vmo_create_store`] made whose object was not: it goes again (`vmo_create`'s failure path).
pub fn vmo_create_unmake<M: PhysMem>(mem: &mut dyn MemAccess<M>, id: VmoRef) {
    let f = mem.fam(id);
    let _ = f.vmos.release(f.mm, f.jobs, id.id);
    mem.end();
}

/// The pages of a LARGE `vmo_create` (T318): `bytes` is a whole number of blocks, nothing is user-visible beyond the user limit, and LARGE comes alone.
fn large_pages_of(a: &[u64; 6]) -> Result<u64, Status> {
    if a[0] == 0
        || a[0] > abi::user::TOP
        || !a[0].is_multiple_of(abi::vmo_flags::LARGE_BLOCK_BYTES)
        || a[2] != abi::vmo_flags::LARGE
    {
        return Err(Status::InvalidArgs);
    }
    Ok(a[0] / 4096)
}

/// What a store's refusal of a LARGE VMO is to a program.
fn large_status(e: kcore::aspace::VmoError) -> Status {
    match e {
        kcore::aspace::VmoError::Quota => Status::Quota,
        kcore::aspace::VmoError::OutOfRange => Status::InvalidArgs,
        _ => Status::NoMemory,
    }
}

/// The rights of a LARGE VMO's handle: a VMO's, never RESIZE (it is never resized, decommitted or copied).
fn large_rights() -> Rights {
    Rights(Rights::VMO.0 & !VmoRights::RESIZE.bits())
}

/// `vmo_create` with LARGE (T318): a VMO of whole 2 MiB blocks, every block committed at once in contiguous frames. This runs the whole in one section (the
/// host tests and callers that have no switch point to take); the kernel commits a block at a time with the locks let go between (`vmo_create_large_step`).
/// QUOTA when the job's large-page limit or its pages are spent, NO_MEMORY when the allocator has no block; nothing is left charged.
#[inline(never)]
fn vmo_create_large<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    let pages = match large_pages_of(a) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let payer = match payer(c, a[1]) {
        Ok(j) => j,
        Err(e) => return fail(e),
    };
    let id = match large_made(c.mem, pages, payer.job()) {
        Ok(id) => id,
        Err(e) => return fail(e),
    };
    // (the VMO's section ends before its object is made: OSP4 part 2, `OBJ` before `VMO` and the ledger's gate)
    c.mem.end();
    let rights = made_rights(c.mem, payer, large_rights());
    let mut quota = ipc::Quota::new(c.mem.ledger(), payer);
    match ipc::vmo_object_create_with(&mut c.objs, c.handles.table(), id, rights, &mut quota) {
        Ok(h) => Ok((Some(h.0), None)),
        Err(e) => {
            vmo_create_unmake(c.mem, id);
            fail(e)
        }
    }
}

/// The store half of `vmo_create_large`: the VMO made and its charge taken, in one section of `mem` (`Status` if the uid, the family or the store refuses).
/// A frame of its own (KT13).
#[inline(never)]
fn large_made<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    pages: u64,
    job: kcore::job::JobId,
) -> Result<VmoRef, Status> {
    let uid = mem.uids(1)?;
    let f = mem.fresh()?;
    f.vmos
        .create_large_in(f.mm, f.jobs, pages, job, uid)
        .map_err(large_status)
}

/// The store half of `vmo_create_large_begin`: room for the VMO, its uid, and the VMO made empty and charged. A frame of its own (KT13).
#[inline(never)]
fn large_prepared<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    pages: u64,
    job: kcore::job::JobId,
) -> Result<VmoRef, Status> {
    let uid = mem.uids(1)?;
    let f = mem.fresh()?;
    f.vmos.reserve_one().map_err(|_| Status::NoMemory)?;
    f.vmos
        .create_large(f.jobs, pages, job, uid)
        .map_err(large_status)
}

/// A LARGE VMO the kernel is making a block at a time (T318): charged and empty (`vmo_create_large_begin`), then every block (`vmo_create_large_step`),
/// then its handle (`vmo_create_large_finish`), or given back (`vmo_create_large_abort`).
#[derive(Clone, Copy, Debug)]
pub struct LargeMake {
    pub id: VmoRef,
    pub blocks: u64,
    /// The job charged, admitted for a VMO (T329).
    pub payer: Payer,
}

/// The first section of a chunked LARGE `vmo_create`: the arguments and the job checked, the VMO made and its charge taken (QUOTA, NO_MEMORY).
#[inline(never)]
pub fn vmo_create_large_begin<M: PhysMem, X: crate::Machine>(
    c: &mut impl crate::AsCall<M, X>,
    a: &[u64; 6],
) -> Result<LargeMake, Status> {
    let c = &mut c.call();
    let pages = large_pages_of(a)?;
    let caller = c.caller()?;
    let payer = crate::payer_admit(
        &c.objs,
        caller,
        c.job,
        c.mem.ledger(),
        (a[1], abi::deny::VMO),
    )?;
    let id = large_prepared(c.mem, pages, payer.job())?;
    Ok(LargeMake {
        id,
        blocks: pages / (abi::vmo_flags::LARGE_BLOCK_BYTES / 4096),
        payer,
    })
}

/// One block of a chunked LARGE `vmo_create`, under the memory locks (the frames are the allocator's and the VMO is not reachable by anyone yet):
/// NO_MEMORY when the allocator has no block.
#[inline(never)]
pub fn vmo_create_large_step<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    make: LargeMake,
    block: u64,
) -> Result<(), Status> {
    let f = mem.fam(make.id);
    f.vmos
        .large_commit_block(f.mm, f.jobs, make.id.id, block)
        .map_err(large_status)
}

/// The last section of a chunked LARGE `vmo_create`: the VMO's object and the caller's handle to it (without them the VMO goes again).
#[inline(never)]
pub fn vmo_create_large_finish<M: PhysMem, X: crate::Machine>(
    c: &mut impl crate::AsCall<M, X>,
    make: LargeMake,
) -> Reply {
    let c = &mut c.call();
    let Some(caller) = c.handles else {
        vmo_create_large_abort(c.mem, make);
        return fail(Status::BadState);
    };
    // (the VMO's section ends before its object is made: OSP4 part 2, `OBJ` before `VMO` and the ledger's gate)
    c.mem.end();
    let payer = make.payer;
    let rights = made_rights(&mut *c.mem, payer, large_rights());
    // (OMM3: the object made the hot way under the caller's `HT` and a pin, `ipc::hot::vmo_object_create`, or on the full path when the hot one cannot)
    let made = crate::iodomain::make_object(
        &mut c.objs,
        &mut crate::Handles::new(caller),
        c.mem.ledger(),
        |v, t, room, jobs| ipc::hot::vmo_object_create(v, t, room, (make.id, rights), payer, jobs),
        |objs, t, q| ipc::vmo_object_create_with(objs, t, make.id, rights, q),
        payer,
    )
    .0;
    match made {
        Ok(h) => Ok((Some(h.0), None)),
        Err(e) => {
            vmo_create_large_abort(c.mem, make);
            fail(e)
        }
    }
}

/// A chunked LARGE `vmo_create` given back: the frames taken and every charge go back with the VMO.
#[inline(never)]
pub fn vmo_create_large_abort<M: PhysMem>(mem: &mut dyn MemAccess<M>, make: LargeMake) {
    let f = mem.fam(make.id);
    let _ = f.vmos.release(f.mm, f.jobs, make.id.id);
}

/// `vmo_create`'s VMO, in a family of its own (T305 B): `(pages, job)`, `(RESERVE, RESIZABLE)`. A frame of its own (KT13).
#[inline(never)]
fn vmo_create_made<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (pages, bytes, job): (u64, u64, kcore::job::JobId),
    (reserve, resizable): (bool, bool),
) -> Result<VmoRef, Status> {
    // (the uid first: a refusal of it changes nothing, as `reserve_one`'s does not)
    let uid = mem.uids(1)?;
    // (STR18, U2: its content size is the byte count it is made with, and its time of change the time it is made: one read of the clock)
    let now = mem.now_ns();
    let f = mem.fresh()?;
    f.vmos.reserve_one()?;
    // (OD192) an ordinary VMO is charged its whole size now, and fails with QUOTA (a job's limit) or NO_MEMORY (the machine's commit limit),
    // changing nothing; a RESERVE one is charged nothing until `vmo_commit`
    let id = match f
        .vmos
        .create_born(f.jobs, (pages, bytes, now), (job, reserve), uid)
    {
        Ok(id) => id,
        Err(kcore::aspace::VmoError::Quota) => return Err(Status::Quota),
        Err(_) => return Err(Status::NoMemory),
    };
    if resizable {
        f.vmos.set_resizable(id.id);
    }
    Ok(id)
}

/// `pager_create_vmo`'s pager: its number and object. A frame of its own (KT13).
#[inline(never)]
fn pager_vmo_pager<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
) -> Result<(u64, kcore::object::ObjId), Status> {
    ipc::pager_ref_of(&c.objs, &c.handles, Handle(a[0]), Rights::MANAGE)
}

/// `pager_create_vmo(pager, key, bytes, flags, job)`: a VMO whose pages the pager supplies (MM9); the memory and the object are charged to the job `a[4]` names
/// (a handle with MANAGE, or 0 for the caller's own, AC4). `flags` is `RESIZABLE` or 0 (OD248, T317): a resizable one can be grown and shrunk with
/// `vmo_set_size`, by a handle with RESIZE. The handles are checked in argument order (the pager, then the job), then the arguments, then the job's policy.
#[inline(never)]
fn pager_create_vmo<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    let pager = match pager_vmo_pager(a, c) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let job = match ipc::payer_of(&c.objs, &c.handles, c.job, a[4]) {
        Ok(j) => j,
        Err(e) => return fail(e),
    };
    // (STR3: with FILE `bytes` is the content size, which need not be whole pages and may be 0; the VMO's size is the largest and no call changes it, so FILE is not with RESIZABLE)
    let file = a[3] & abi::vmo_flags::FILE != 0;
    if (!file && (a[2] == 0 || !a[2].is_multiple_of(4096)))
        || a[2] > abi::user::TOP
        || a[3]
            & !(abi::vmo_flags::RESIZABLE
                | abi::vmo_flags::FILE
                | abi::vmo_flags::TRAP_DIRTY
                | abi::vmo_flags::WRITER_PAYS)
            != 0
        || (file && a[3] & abi::vmo_flags::RESIZABLE != 0)
        // (STR4: TRAP_DIRTY is a flag of a file VMO)
        || (!file && a[3] & (abi::vmo_flags::TRAP_DIRTY | abi::vmo_flags::WRITER_PAYS) != 0)
    {
        return fail(Status::InvalidArgs);
    }
    // (T324: a swap area's pager supplies swap pages only: a VMO made over it could never be served)
    if c.mem.ledger().at(|j| j.swap_is_area(pager.0)) {
        return fail(Status::BadState);
    }
    let payer = match c.mem.ledger().at(|j| j.admit(job, abi::deny::VMO)) {
        Ok(p) => p,
        Err(e) => return fail(crate::job_status(e)),
    };
    let id = match pager_vmo_make(a, c, job, pager) {
        Ok(id) => id,
        Err(e) => return fail(e),
    };
    if file {
        // (STR15: a file VMO's maker is the object this call makes, from its creation, and its handle can wait for NO_HOLDERS)
        let rights = made_rights(c.mem, payer, Rights::PAGER_FILE);
        return vmo_publish_maker(c, id, rights, payer);
    }
    let rights = made_rights(c.mem, payer, Rights::PAGER_VMO);
    vmo_publish(c, id, rights, payer)
}

/// [`vmo_publish`] for a new file VMO (STR15): the object is made with no handle, **claims the file** (it is its only object, so the claim cannot be refused: the record is new and has no maker), and only then is its
/// handle published, so no thread can name the object, close it or claim the file before the call returns. `HT`, `OBJ`, `VMO` in that order, with no `OBJ0`; the section of the VMO's family has ended
/// before the object is made. Without the object (the table or the quota refused) the VMO goes again. A frame of its own (KT13).
#[inline(never)]
fn vmo_publish_maker<M: PhysMem>(
    c: &mut Ctx<'_, M>,
    id: VmoRef,
    rights: Rights,
    payer: Payer,
) -> Reply {
    c.mem.end();
    let mut quota = ipc::Quota::new(c.mem.ledger(), payer);
    let obj = match ipc::vmo_object_make(&mut c.objs, c.handles.table(), id, &mut quota) {
        Ok(o) => o,
        Err(e) => {
            let f = c.mem.fam(id);
            let _ = f.vmos.release(f.mm, f.jobs, id.id);
            return fail(e);
        }
    };
    if let Err(e) = crate::stream::claim(&mut c.objs, &mut *c.mem, id, obj, &mut 0) {
        // (not reached: a new record, no maker, no handle to the object)
        debug_assert!(false, "the claim of a new file was refused");
        c.objs.release(obj);
        return fail(e);
    }
    let h = ipc::object_publish(&mut c.objs, c.handles.table(), obj, rights);
    Ok((Some(h.0), None))
}

/// `pager_create_vmo`'s VMO in a fresh family (its room made first). A frame of its own (KT13).
#[inline(never)]
fn pager_vmo_make<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    job: kcore::job::JobId,
    pager: (u64, kcore::object::ObjId),
) -> Result<VmoRef, Status> {
    let uid = c.mem.uids(1)?;
    if a[3] & abi::vmo_flags::FILE != 0 {
        return file_vmo_with_node(a, c, job, (pager, uid));
    }
    let f = c.mem.fresh()?;
    f.vmos.reserve_one()?;
    // (the room for the note of this VMO's going: its free, by any path, never allocates)
    f.vmos.reserve_pager_note()?;
    let id = f.vmos.create_pager_in(
        f.jobs,
        a[2] / 4096,
        job,
        (pager.0, Some(pager.1)),
        a[1],
        uid,
    );
    if a[3] & abi::vmo_flags::RESIZABLE != 0 {
        f.vmos.set_resizable(id.id);
    }
    Ok(id)
}

/// `pager_create_vmo`'s file VMO with its record's hold node: the node is made before the section that publishes the record (STR14), and retired if the VMO is not made. A frame of its own (KT13).
#[inline(never)]
fn file_vmo_with_node<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    job: kcore::job::JobId,
    (pager, uid): ((u64, kcore::object::ObjId), u64),
) -> Result<VmoRef, Status> {
    let node = c.mem.hold_nodes().make().ok_or(Status::NoMemory)?;
    let r = file_vmo_in_fresh(a, c, job, (pager, uid), node);
    if r.is_err() {
        // (outside every section: the epoch's retire may reclaim)
        c.mem.end();
        c.mem.hold_nodes().retire(node);
    }
    r
}

/// `pager_create_vmo`'s file VMO in a fresh family, given the hold node made for its record. A frame of its own (KT13).
#[inline(never)]
fn file_vmo_in_fresh<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    job: kcore::job::JobId,
    (pager, uid): ((u64, kcore::object::ObjId), u64),
    node: kcore::sched::Tid,
) -> Result<VmoRef, Status> {
    let now = c.timer.now;
    let mut f = c.mem.fresh()?;
    f.vmos.reserve_one()?;
    // (the room for the note of this VMO's going: its free, by any path, never allocates)
    f.vmos.reserve_pager_note()?;
    // (STR3: a file VMO: the largest size, and the content size `bytes`, made before the VMO so that a refusal makes nothing)
    file_vmo_make(&mut f, (a[1], a[2], a[3]), (pager, job, now), (uid, node))
}

/// The file VMO of `pager_create_vmo` (`(key, content size, flags)`), in the fresh family `f` (STR3, STR4: with `TRAP_DIRTY` no page of it goes dirty without the server's grant). A frame of its own (KT13).
#[inline(never)]
fn file_vmo_make<M: PhysMem>(
    f: &mut kcore::vmofam::Sec<'_, M>,
    (key, bytes, flags): (u64, u64, u64),
    (pager, job, now): ((u64, kcore::object::ObjId), kcore::job::JobId, u64),
    (uid, node): (u64, kcore::sched::Tid),
) -> Result<VmoRef, Status> {
    let made = f
        .vmos
        .create_pager_file_in(
            f.jobs,
            job,
            (pager.0, Some(pager.1)),
            key,
            (bytes, now),
            uid,
            node,
        )
        .map_err(|e| match e {
            kcore::aspace::VmoError::OutOfRange => Status::InvalidArgs,
            _ => Status::NoMemory,
        })?;
    // (STR4: a page of this VMO goes dirty only with the server's grant)
    if flags & abi::vmo_flags::TRAP_DIRTY != 0 {
        f.vmos.set_trap_dirty(made.id);
    }
    // (STR5: the writer of a page pays for it only in a VMO made with the flag)
    if flags & abi::vmo_flags::WRITER_PAYS != 0 {
        f.vmos.set_writer_pays(made.id);
    }
    Ok(made)
}

/// `vmo_create_physical(resource, pa, bytes, job)`: a VMO over device memory inside one of the device windows (PL5). The VMO's object (it has no pages to
/// charge) is charged to the job `a[3]` names (AC4). The handles are checked in argument order (the resource, then the job), then the range (the window,
/// then `MAX_PHYSICAL_PAGES`), then the policy.
#[inline(never)]
fn vmo_create_physical<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    match physical_store(
        a,
        (&c.objs.view(), &c.handles, c.job),
        &mut *c.mem,
        c.windows,
    ) {
        Ok((id, rights, payer)) => {
            let r = vmo_publish(c, id, rights, payer);
            // (the use of the job `physical_store` held, given back once the object is made or refused)
            c.mem.ledger().at(|j| j.release(payer.job()));
            r
        }
        Err(e) => fail(e),
    }
}

/// `vmo_create_physical`'s checks and its store half (the call's everything but the object and the handle, which the caller makes: the full path's `vmo_publish`, or the
/// device calls' own, `iodomain::vmo_create_physical`, with no `OBJ0`): the resource and the job, the range, the policy, then the VMO in a family of its own over
/// the pages. The id, the rights its handle carries, and the payer, **with a use of its job held** (`ipc_dev::job_held`: pinned in the take that resolved it), which the
/// caller gives back once the object is made or refused (on `Err` it is given back here). **No address space** is reached: a physical VMO maps nothing at creation (ODV3).
/// A frame of its own (KT13).
#[inline(never)]
pub(crate) fn physical_store<M: PhysMem>(
    a: &[u64; 6],
    (objs, handles, caller): (
        &kcore::observe::View<'_, ipc::KObj>,
        &dyn kcore::hview::Lookup,
        kcore::job::JobId,
    ),
    mem: &mut dyn MemAccess<M>,
    windows: &[(u64, u64)],
) -> Result<(VmoRef, Rights, Payer), Status> {
    kcore::ipc_dev::resource_of(objs, handles, Handle(a[0]))?;
    let job = kcore::ipc_dev::job_held(objs, handles, caller, a[3], mem.ledger())?;
    let r = physical_held(a, job, mem, windows);
    if r.is_err() {
        mem.ledger().at(|j| j.release(job));
    }
    r
}

/// [`physical_store`] once the job is held: the range, the policy, the VMO. A frame of its own (KT13).
#[inline(never)]
fn physical_held<M: PhysMem>(
    a: &[u64; 6],
    job: kcore::job::JobId,
    mem: &mut dyn MemAccess<M>,
    windows: &[(u64, u64)],
) -> Result<(VmoRef, Rights, Payer), Status> {
    let (pa, bytes) = (a[1], a[2]);
    if !kcore::devwin::in_window(windows, pa, bytes) {
        return Err(Status::InvalidArgs);
    }
    // (KW1, AC7: the page index is built here a page at a time, so the range is capped, before the policy and any charge)
    if bytes / 4096 > abi::limits::MAX_PHYSICAL_PAGES {
        return Err(Status::TooBig);
    }
    let payer = mem
        .ledger()
        .at(|j| j.admit(job, abi::deny::VMO))
        .map_err(crate::job_status)?;
    let uid = mem.uids(1)?;
    let f = mem.fresh()?;
    f.vmos.reserve_one()?;
    let id = f.vmos.create_physical(f.jobs, pa >> 12, bytes >> 12, uid);
    let rights = Rights(
        Rights::READ.0
            | Rights::WRITE.0
            | VmoRights::MAP.bits()
            | Rights::DUPLICATE.0
            | Rights::TRANSFER.0
            | Rights::INSPECT.0, // (its size: `object_get_info`'s VMO topic, AC5)
    );
    Ok((id, rights, payer))
}

/// `vmo_commit(vmo, offset, length)`: (offset, length) in bytes, page aligned: commit those pages now (slice V).
#[inline(never)]
fn vmo_commit<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    let (id, rights) = match vmo_and_rights(&c.objs, &c.handles, Handle(a[0])) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    vmo_commit_resolved(&mut *c.mem, id, rights, a[1], a[2])
}

/// The VMO handle `h` names and the handle's rights, with no right required (`vmo_commit`, whose right depends on the VMO's kind: `commit_right`).
#[inline(never)]
pub fn vmo_and_rights(
    objs: &ipc::Kobjs,
    handles: &dyn kcore::hview::Lookup,
    h: Handle,
) -> Result<(VmoRef, Rights), Status> {
    let (r, id) = ipc::resolve_with(
        objs,
        handles,
        h,
        Some(abi::info::kind::VMO),
        Rights::NONE,
        |o| match o {
            ipc::KObj::Vmo(id, _) => Some(*id),
            _ => None,
        },
    )?;
    Ok((id.ok_or(Status::WrongType)?, r.rights))
}

/// The right `vmo_commit` needs on a handle to VMO `id` (OD213 (6), OD159, T307 B): COMMIT for a RESERVE VMO, whose commit is where its job is charged
/// (only the creator's handle has it, and a creator narrows it away before handing the VMO on), and for any VMO that is not plain anonymous memory or
/// whose pages a pager supplies (their handles never have it: a commit would put zeros where the pager's data belongs, and device and DMA memory is
/// fixed); WRITE for an ordinary VMO, which was charged whole when it was made, so committing it only takes frames already paid for. `None`: the VMO
/// is gone (the commit says so).
pub fn commit_right(vmos: &kcore::aspace::Vmos, id: u64) -> Option<Rights> {
    let plain = vmos.kind(id)? == kcore::aspace::VmoKind::Plain;
    Some(if plain && !vmos.is_tracked(id) {
        Rights::WRITE
    } else {
        VmoRights::COMMIT.rights()
    })
}

#[inline(never)]
fn vmo_rw<M: PhysMem>(n: usize, a: &[u64; 6], c: &mut Ctx<'_, M>) -> Reply {
    let writing = n == nr::VMO_WRITE;
    let need = if writing { Rights::WRITE } else { Rights::READ };
    let (id, flags) = match ipc::vmo_flags_of(&c.objs, &c.handles, Handle(a[0]), need) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let view = flags & ipc::vmo_obj::VIEW != 0;
    vmo_rw_view(writing, c.aspace, &mut *c.mem, (id, c.job, view), *a)
}

/// The most parent links `debug_stat` 396 counts.
pub const LINKS_STAT_MAX: u64 = 16;

/// `debug_stat` 396 (VID5): the parent links above VMO `id` (at most `LINKS_STAT_MAX`), in a section of the VMO's family; all ones for a VMO that is gone. A test's
/// reading of how deep a forking parent's chain is.
pub fn vmo_links<M: PhysMem>(mem: &mut dyn MemAccess<M>, id: VmoRef) -> u64 {
    mem.fam(id)
        .vmos
        .links_above(id.id, LINKS_STAT_MAX)
        .unwrap_or(u64::MAX)
}

/// `vmo_commit` once the handle is resolved (`id`): the part that touches the VMO store, the job ledger and the frames, so a caller may run it with the memory
/// locks only (L20, T215: the pages are zeroed outside any object's lock).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the length is bounded (commit pages <= MAX_COMMIT_PAGES) before any sum
pub fn vmo_commit_resolved<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    id: VmoRef,
    rights: Rights,
    offset: u64,
    len: u64,
) -> Reply {
    // (the right is checked first, as a handle's rights are, but against the VMO's kind, which only the store knows)
    if commit_right(mem.fam(id).vmos, id.id).is_some_and(|need| !rights.contains(need)) {
        return fail(Status::AccessDenied);
    }
    if !offset.is_multiple_of(4096) || !len.is_multiple_of(4096) {
        return fail(Status::InvalidArgs);
    }
    // (bounded: the call zeroes every frame it takes)
    if len / 4096 > abi::limits::MAX_COMMIT_PAGES {
        return fail(Status::TooBig);
    }
    match commit_sliced(mem, id, (offset / 4096, len / 4096)) {
        Ok(()) => Ok((None, None)),
        Err(kcore::aspace::VmoError::Gone) => fail(Status::BadHandle),
        Err(kcore::aspace::VmoError::NoMemory) => fail(Status::NoMemory),
        Err(kcore::aspace::VmoError::Quota) => fail(Status::Quota),
        // (OD192) a RESERVE VMO's page that was never committed, written by the kernel for the caller: nothing is committed by a write
        Err(kcore::aspace::VmoError::NotCommitted) => fail(Status::BadState),
        // (MM9) a page of a pager's VMO that is not there: the kernel asks the pager and waits, then makes the call again
        Err(kcore::aspace::VmoError::NeedPager) => fail(crate::refuse()),
        // (T305 B) the VMO is the source of a `pager_supply` under way: its pages are moving; try again
        Err(kcore::aspace::VmoError::Busy) => fail(crate::refuse()),
        // (OD213 (9)) a read-only child is never committed (its handle has no WRITE: not reached through the call)
        Err(kcore::aspace::VmoError::ReadOnly) => fail(Status::AccessDenied),
        Err(_) => fail(Status::InvalidArgs),
    }
}

/// The commit of `vmo_commit`: the plan sliced, the apply in the section where it ended (VID4, as `vmo_write`'s). A frame of its own (KT13).
#[inline(never)]
fn commit_sliced<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    id: VmoRef,
    range: (u64, u64),
) -> Result<(), kcore::aspace::VmoError> {
    let mut at = kcore::aspace::PlanAt::NEW;
    loop {
        let f = mem.fam(id);
        if f.vmos
            .commit_step(f.mm, f.jobs, id.id, range, false, &mut at)?
        {
            return Ok(());
        }
        mem.end();
    }
}

/// `vmo_read` and `vmo_write` once the handle is resolved (`id`, with READ or WRITE checked): the copy between the caller's memory (its address space, the
/// caller holds its lock) and the VMO, with the memory locks only (L20, T215: no object lock for the copy).
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: a is [u64; 6] and every index is a constant below 6; len <= MAX_MSG_BYTES before any sum, and `checked_add` guards the VMO range
pub fn vmo_rw_resolved<M: PhysMem>(
    writing: bool,
    aspace: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    (id, job): (VmoRef, JobId),
    a: [u64; 6],
) -> Reply {
    vmo_rw_view(writing, aspace, mem, (id, job, false), a)
}

/// [`vmo_rw_resolved`] for a handle that may name a **view** (STR4): a `vmo_write` through a view of a VMO made with `TRAP_DIRTY` waits for the server's grant of each page it dirties (the write is
/// refused with `refuse()` and its need posted, then made again, as a page nobody has supplied is; a refused grant is the call's status). Through the server's own object it needs none.
pub fn vmo_rw_view<M: PhysMem>(
    writing: bool,
    aspace: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn MemAccess<M>,
    (id, job, view): (VmoRef, JobId, bool),
    a: [u64; 6],
) -> Reply {
    match vmo_rw_in(writing, (aspace, mem), (id, job, view), &a) {
        Ok(()) => Ok((None, None)),
        Err(e) => fail(e),
    }
}

/// The checks of `vmo_read` and `vmo_write` on the VMO: not device memory, the length within what one call moves, and the range inside the VMO. The length
/// as a `usize`. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: a VMO's pages times 4096 fits a u64 (its size is below the user limit), and `checked_add` guards the range
#[inline(never)]
fn rw_range<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    id: VmoRef,
    offset: u64,
    len: u64,
) -> Result<usize, Status> {
    if mem.fam(id).vmos.kind(id.id) == Some(kcore::aspace::VmoKind::Device) {
        // device memory is reached only by mapping it, never through the kernel
        return Err(Status::NotSupported);
    }
    if len > MAX_MSG_BYTES as u64 {
        return Err(Status::TooBig);
    }
    // (STR3: a file VMO a pager made ends at its last page that holds content: a read or a write through the handle past it is refused, as the pages are no one's)
    let size = mem
        .fam(id)
        .vmos
        .file_end_pages(id.id)
        .ok_or(Status::BadHandle)?
        * 4096;
    if offset.checked_add(len).is_none_or(|end| end > size) {
        return Err(Status::InvalidArgs);
    }
    Ok(len as usize)
}

/// `vmo_rw_resolved`'s checks, then the copy (a frame of its own: KT13).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: len <= MAX_MSG_BYTES before any sum, and `checked_add` guards the VMO range
#[inline(never)]
fn vmo_rw_in<M: PhysMem>(
    writing: bool,
    (aspace, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    (id, job, view): (VmoRef, JobId, bool),
    a: &[u64; 6],
) -> Result<(), Status> {
    let (offset, buf, len) = (a[1], a[2], a[3]);
    let len = rw_range(mem, id, offset, len)?;
    if writing {
        let data = copy_from_user_in(aspace, mem, buf, len)?;
        write_claim(mem, id, job)?;
        vmo_write_bytes(mem, id, offset, &data, (view, job))
    } else {
        vmo_read_out((aspace, mem), id, (offset, buf, len))
    }
}

/// A write through `vmo_write` by a caller of job `job`, under the code-creation policy (T384, KERNEL-V1-SPEC amendment of 2026-12-19): when `job` may not make
/// executable memory (`abi::deny::MAKE_EXEC`), the write is ACCESS_DENIED while the VMO has an executable mapping anywhere (the bytes would be code the moment they
/// land), and otherwise marks the VMO written for good, so that no mapping of it is made executable by a job under the policy (`process_map`, `process_protect`). One
/// read of the lock-free policy and one constant-time look at the VMO; a job that is not under the policy changes nothing. A frame of its own (KT13).
#[inline(never)]
pub fn write_claim<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    id: VmoRef,
    job: JobId,
) -> Result<(), Status> {
    if mem.ledger().at(|j| j.may_make_exec(job)) {
        return Ok(());
    }
    if mem.fam(id).vmos.claim_code_write(id.id) {
        Ok(())
    } else {
        Err(Status::AccessDenied)
    }
}

/// `vmo_write`'s write of the bytes copied in. A frame of its own (KT13).
#[inline(never)]
fn vmo_write_bytes<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    id: VmoRef,
    offset: u64,
    data: &[u8],
    (view, job): (bool, JobId),
) -> Result<(), Status> {
    // (the plan of the write is sliced, VID4: a slice that spends its budget ends the section, and the next opens by the VmoRef; the apply is one section, and its effect is
    // what an unsliced write at that moment would have done)
    let mut at = kcore::aspace::PlanAt::NEW;
    // (STR4: through a view of a trapped VMO the apply finds each page dirty or granted, or refuses with the need of the grant)
    at.set_trap(view);
    // (STR5: the caller's job pays for the pages of a pager's VMO the write makes dirty)
    at.set_actor(job);
    loop {
        let f = mem.fam(id);
        if f.vmos
            .write_step(f.mm, f.jobs, id.id, offset, data, &mut at)
            .map_err(write_status)?
        {
            return Ok(());
        }
        mem.end();
    }
}

/// The status a `vmo_write` answers for the store's refusal. The handle's lookup and the write take the memory locks separately, so the VMO can go (its last
/// handle closed on another hart), or be shrunk, in between: SYSCALLS "Where the call takes effect" answers BAD_HANDLE for a VMO that went meanwhile (it was
/// NO_MEMORY, a status no write of a VMO that goes can have) and INVALID_ARGS for a range a shrink has taken. `Busy` is the SNAPSHOT fence (`FaultError::Fenced`:
/// a SNAPSHOT's walk, or a `pager_supply`'s source, is under way): a refusal, and the trap path sleeps on the fence and makes the call again (`need_restart`); it
/// was NO_MEMORY too. Every variant is named, so a new one must be given its status here.
pub(crate) fn write_status(e: kcore::aspace::VmoError) -> Status {
    use kcore::aspace::VmoError as E;
    match e {
        E::Gone => Status::BadHandle,
        E::OutOfRange => Status::InvalidArgs,
        E::Device => Status::NotSupported,
        E::Busy | E::NeedPager => crate::refuse(),
        E::Quota => Status::Quota,
        E::NotCommitted => Status::BadState,
        // (OD213 (9): a read-only child's handle has no WRITE, so this is not reached through the call)
        E::ReadOnly => Status::AccessDenied,
        E::NoMemory => Status::NoMemory,
        // (not reached: the store's `write` is not a file's)
        E::NotFile => Status::BadState,
        // (not reached: the store's write returns none of these; NO_MEMORY as before)
        E::NeedGrant
        | E::Granted
        | E::Fixed
        | E::NotResizable
        | E::JobMismatch
        | E::HasChildren
        | E::NotSuppliable
        | E::NotCopyable
        | E::Unclean => Status::NoMemory,
    }
}

/// The status a `vmo_read` answers for the store's refusal (every variant named). The VMO that went between the lookup and the read is BAD_HANDLE, as for a write.
/// `Device` is NOT_SUPPORTED as for a write (`vmo_rw_in` answers it before the read is made, so it is not reached here).
pub(crate) fn read_status(e: kcore::aspace::VmoError) -> Status {
    use kcore::aspace::VmoError as E;
    match e {
        E::Gone => Status::BadHandle,
        // (VID5: a staged page of a shallow SNAPSHOT's child is held off until the walk's end: a refusal, the trap path sleeps on the fence, `need_restart`)
        E::NeedPager | E::Busy => crate::refuse(),
        E::OutOfRange => Status::InvalidArgs,
        E::Device => Status::NotSupported,
        // (not reached: the store's read returns none of these; INVALID_ARGS as before)
        E::NoMemory
        | E::Quota
        | E::Fixed
        | E::NotResizable
        | E::JobMismatch
        | E::HasChildren
        | E::NotSuppliable
        | E::NotCopyable
        | E::NotCommitted
        | E::ReadOnly
        | E::NotFile
        | E::NeedGrant
        | E::Granted
        | E::Unclean => Status::InvalidArgs,
    }
}

/// `vmo_read`'s copy: the destination checked, the bytes read into a buffer (allocated first), then copied out.
#[inline(never)]
fn vmo_read_out<M: PhysMem>(
    (aspace, mem): (&mut dyn kcore::usercopy::SpaceAt, &mut dyn MemAccess<M>),
    id: VmoRef,
    (offset, buf, len): (u64, u64, usize),
) -> Result<(), Status> {
    verify_writable_in(aspace, mem, buf, len)?;
    let mut data: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    data.try_reserve_exact(len).map_err(|_| Status::NoMemory)?;
    data.resize(len, 0);
    // (the walk up the VMO's chain is sliced, VID4: a slice that spends its budget ends the section, and the next opens by the VmoRef; a read of a deep chain is not one
    // atomic look at its pages)
    let mut at = kcore::aspace::ReadAt::NEW;
    loop {
        let f = mem.fam(id);
        if f.vmos
            .read_step(f.mm, id.id, offset, &mut data, &mut at)
            .map_err(read_status)?
        {
            break;
        }
        // (the section ends between slices: `fam` goes on with an open section of the same family, VID4)
        mem.end();
    }
    kcore::usercopy::copy_to_user_verified_in(aspace, mem, buf, &data)
}

#[cfg(test)]
mod read_status_tests {
    use super::read_status;
    use abi::status::Status;
    use kcore::aspace::VmoError;

    /// VID5 (review): a `vmo_read` of a page staged for a shallow SNAPSHOT's copy is held off until the walk's end: the store answers `Busy`, which is the refusal
    /// carrier here (its need is posted, the trap path sleeps on the fence and reads again), not INVALID_ARGS.
    #[test]
    fn a_read_held_off_by_the_fence_is_a_refusal() {
        assert_eq!(read_status(VmoError::Busy), crate::refuse());
        assert_eq!(read_status(VmoError::NeedPager), crate::refuse());
        assert_eq!(read_status(VmoError::OutOfRange), Status::InvalidArgs);
    }
}
