//! Streams and the content size of a file VMO (STR1, OD394; KERNEL-V1-SPEC amendment of 2026-12-20): the calls that make and change them. `stream_create` makes the stream's
//! record in the VMO's file (`Vmos::stream_new`), the object that names it and its handle; `stream_seek` and `stream_set_flags` change the record in one section of the VMO's family;
//! `vmo_set_content_size` resolves its handle here and its steps are the kernel's (`kernel::user::stream`, which waits for what holds a step off). The transfers
//! (`stream_readv`, `stream_writev`) are the kernel's too: they copy to and from the caller's memory and wait for the holds.
//!
//! Every status of a refused step is named in [`file_status`], so that a new `VmoError` has to be given its status here.

use abi::rights::{Rights, VmoRights};
use abi::status::Status;
use abi::Handle;
use kcore::aspace::{Hold, VmoError, VmoRef};
use kcore::ipc::{self, Kobjs, Quota};
use kcore::job::JobId;
use kcore::pagetable::PhysMem;
use kcore::vmofam::MemAccess;

/// The status a step of a file call answers for the store's refusal (every variant named). A refusal that is a pager's need (`NeedPager`, `Busy`) is the carrier the kernel waits
/// on (`ksys::refuse`).
pub fn file_status(e: VmoError) -> Status {
    match e {
        VmoError::Gone => Status::BadHandle,
        // (the range is outside what the VMO can hold, or a size past the user limit)
        VmoError::OutOfRange => Status::InvalidArgs,
        VmoError::Device | VmoError::NotFile | VmoError::Fixed => Status::NotSupported,
        VmoError::ReadOnly => Status::AccessDenied,
        VmoError::Quota => Status::Quota,
        VmoError::NoMemory => Status::NoMemory,
        VmoError::NeedPager | VmoError::Busy => crate::refuse(),
        // (the VMO's size could not change: the VMO was not made resizable, or a shrink is refused; not reached by a growth the file calls ask for)
        VmoError::NotResizable
        | VmoError::HasChildren
        | VmoError::JobMismatch
        | VmoError::NotSuppliable
        | VmoError::NotCopyable
        | VmoError::NotCommitted
        // (`NeedGrant` is the write's own carrier, which the kernel's loop takes before it maps a status; `Granted` is `pager_attach_grants`'s, mapped there)
        | VmoError::NeedGrant
        | VmoError::Granted
        | VmoError::Unclean => Status::BadState,
    }
}

/// `stream_create(vmo, flags, seek, job) -> stream`: the checks in the order of SYSCALLS.md (INVALID_ARGS for flags the call does not know or neither READ nor WRITE; then the VMO's
/// handle: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for READ or WRITE the flags ask for and the handle lacks; then the job: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for no MANAGE or a creation
/// policy that denies streams; INVALID_ARGS for a seek offset past the user limit; BAD_STATE for a VMO with no content size; NOT_SUPPORTED for one that cannot have one), then QUOTA, then
/// NO_MEMORY. **Nothing is made on an error**: the VMO's reference and the stream's record go back. The stream holds one reference on the VMO.
#[inline(never)]
pub fn create_in<M: PhysMem>(
    objs: &mut Kobjs,
    (handles, job): (&klock::htcell::HtCell, JobId),
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<Handle, Status> {
    let flags = a[1];
    if flags & !abi::stream::FLAGS != 0 || flags & (abi::stream::READ | abi::stream::WRITE) == 0 {
        return Err(Status::InvalidArgs);
    }
    let mut need = Rights::NONE.0;
    if flags & abi::stream::READ != 0 {
        need |= Rights::READ.0;
    }
    if flags & abi::stream::WRITE != 0 {
        need |= Rights::WRITE.0;
    }
    let (vmo, obj_flags) = ipc::vmo_flags_of(
        objs.registry_for_call(),
        handles,
        Handle(a[0]),
        Rights(need),
    )?;
    let payer = crate::payer_admit(
        objs.registry_for_call(),
        handles,
        job,
        mem.ledger(),
        (a[3], abi::deny::STREAM),
    )?;
    stream_finish(objs, handles, mem, (vmo, obj_flags, need), (a, payer))
}

/// [`create_in`]'s end after the job's checks: the seek offset, the record's making and the object. A frame of its own (KT13).
#[inline(never)]
fn stream_finish<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    mem: &mut dyn MemAccess<M>,
    (vmo, obj_flags, need): (VmoRef, u8, u32),
    (a, payer): (&[u64; 6], kcore::job::Payer),
) -> Result<Handle, Status> {
    let flags = a[1];
    // (STR7: a stream made from a view is a holder outside the file's maker, counted from its making to its destruction)
    let view = obj_flags & ipc::vmo_obj::VIEW != 0;
    let write = flags & abi::stream::WRITE != 0;
    if a[2] > abi::user::TOP {
        return Err(Status::InvalidArgs);
    }
    // (STR14: the seek hold's node in the donation graph is made before the section that publishes the stream's record, and is the record's from then on)
    let node = mem.hold_nodes().make().ok_or(Status::NoMemory)?;
    let key = stream_key(
        mem,
        vmo,
        flags,
        a[2],
        (view.then_some(Hold { exec: false, write }), node),
    )?;
    // (the stream's rights are the ones its flags give: READ and WRITE only as made, INSPECT, and the right to hand it on)
    let rights = (Rights::STREAM.0 & !(Rights::READ.0 | Rights::WRITE.0)) | need;
    make_in(
        objs,
        handles,
        mem,
        ((vmo, key, view, write), Rights(rights)),
        payer,
    )
}

/// The end of [`create_in`], after every check and the record's making: the charge's quota, then the object and its handle; on a refusal the record and the VMO's reference go back.
/// A frame of its own (KT13).
#[inline(never)]
fn make_in<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    mem: &mut dyn MemAccess<M>,
    ((vmo, key, view, write), rights): ((VmoRef, u64, bool, bool), Rights),
    payer: kcore::job::Payer,
) -> Result<Handle, Status> {
    let body = ipc::StreamObj {
        vmo,
        key,
        view,
        write,
    };
    let mut quota = Quota::new(mem.ledger(), payer);
    let made = ipc::stream_object_create_with(objs, handles.held_mut(), body, rights, &mut quota);
    if made.is_err() {
        stream_undo(mem, body);
    }
    made
}

/// The VMO's reference and the stream's record in its file, in one section of its family: the key. A frame of its own (KT13).
#[inline(never)]
fn stream_key<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: VmoRef,
    flags: u64,
    seek: u64,
    (counted, node): (Option<Hold>, kcore::sched::Tid),
) -> Result<u64, Status> {
    let f = mem.fam(vmo);
    if f.vmos.retain(vmo.id).is_err() {
        mem.end();
        mem.hold_nodes().retire(node);
        return Err(Status::BadHandle);
    }
    match f.vmos.stream_new(vmo.id, flags as u32, seek, node) {
        Ok(k) => {
            // (STR7: counted in the section that makes the stream's record, which only a file VMO has)
            if let Some(h) = counted {
                f.vmos.file_out_add(vmo.id, h);
            }
            mem.end();
            Ok(k)
        }
        Err(e) => {
            let f = mem.fam(vmo);
            let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
            mem.end();
            // (the node was not taken into a record)
            mem.hold_nodes().retire(node);
            Err(match e {
                // (no content size: the VMO is ordinary memory a server has not said how long it is)
                VmoError::NotFile => Status::BadState,
                e => file_status(e),
            })
        }
    }
}

/// A stream whose object could not be made: its record and the VMO's reference go back. A frame of its own (KT13).
#[inline(never)]
fn stream_undo<M: PhysMem>(mem: &mut dyn MemAccess<M>, body: ipc::StreamObj) {
    let f = mem.fam(body.vmo);
    let removed = f.vmos.stream_remove(body.vmo.id, body.key);
    if body.view {
        f.vmos.file_out_drop(
            body.vmo.id,
            Hold {
                exec: false,
                write: body.write,
            },
        );
    }
    let _ = f.vmos.release(f.mm, f.jobs, body.vmo.id);
    mem.end();
    // (the record's node goes after the section that took the record out)
    if let kcore::aspace::StreamRemoved::Gone(node) = removed {
        if node != 0 {
            mem.hold_nodes().retire(node);
        }
    }
}

/// The stream a handle names, with no right needed (`stream_seek` and `stream_set_flags` change the stream's own words, which every handle to it shares): BAD_HANDLE, WRONG_TYPE.
pub fn stream_named(
    objs: &Kobjs,
    handles: &dyn kcore::hview::Lookup,
    h: Handle,
) -> Result<ipc::StreamObj, Status> {
    ipc::stream_of(objs.registry_for_call(), handles, h, Rights::NONE)
}

/// `stream_seek(stream, whence, offset) -> position`: INVALID_ARGS for a `whence` the call does not know or a position below 0 or past the user limit.
#[inline(never)]
pub fn seek_in<M: PhysMem>(
    objs: &Kobjs,
    handles: &dyn kcore::hview::Lookup,
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<u64, Status> {
    let s = stream_named(objs, handles, Handle(a[0]))?;
    if a[1] > abi::stream::SEEK_END {
        return Err(Status::InvalidArgs);
    }
    let r = mem
        .fam(s.vmo)
        .vmos
        .stream_seek(s.vmo.id, s.key, a[1], a[2] as i64);
    mem.end();
    r.map_err(file_status)
}

/// `stream_set_flags(stream, flags)`: sets or clears APPEND, and nothing else (`flags` other than APPEND is INVALID_ARGS: READ and WRITE are the stream's for life).
#[inline(never)]
pub fn set_flags_in<M: PhysMem>(
    objs: &Kobjs,
    handles: &dyn kcore::hview::Lookup,
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<(), Status> {
    let s = stream_named(objs, handles, Handle(a[0]))?;
    if a[1] & !abi::stream::APPEND != 0 {
        return Err(Status::InvalidArgs);
    }
    let on = a[1] & abi::stream::APPEND != 0;
    let found = mem.fam(s.vmo).vmos.stream_set_append(s.vmo.id, s.key, on);
    mem.end();
    if found {
        Ok(())
    } else {
        Err(Status::BadHandle)
    }
}

/// The VMO a `vmo_set_content_size` names: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for no RESIZE. (A size claims nothing, STR15.)
pub fn content_vmo(
    objs: &Kobjs,
    handles: &dyn kcore::hview::Lookup,
    h: Handle,
) -> Result<VmoRef, Status> {
    ipc::vmo_object_of(objs.registry_for_call(), handles, h, VmoRights::RESIZE)
        .map(|(v, _, _, _)| v)
}

/// The claim (STR15): `obj`, an object of VMO `vmo` that is made and **not yet published** (no handle names it, so nothing can race it with a second claim or a close), becomes the **maker** of the
/// file: the one place a file gets a maker (`pager_create_vmo` with FILE, `vmo_create_maker`). Under the object's `OBJ`, in one take: in **one section of the family**, the claim in the file's record
/// (`Vmos::file_claim`: a file record, and no maker) and the count of holders outside read there; then SERVER on the object's flags and the level NO_HOLDERS made to match that count
/// (`kcore::holders::claim`). BAD_STATE (nothing changed) if the VMO has no file record or the file has a maker. Run with no `OBJ0`, from the caller's own `HT` (`HT`, `OBJ`, `VMO`).
#[inline(never)]
pub fn claim<M: PhysMem>(
    objs: &mut Kobjs,
    mem: &mut dyn MemAccess<M>,
    vmo: VmoRef,
    obj: kcore::object::ObjId,
) -> Result<(), Status> {
    let mut claimed = false;
    ipc::vmo_flags_settled(&mut objs.view(), obj, |fl| {
        if *fl & (ipc::vmo_obj::VIEW | ipc::vmo_obj::SERVER) != 0 {
            return false;
        }
        let n = mem.fam(vmo).vmos.file_claim(vmo.id, obj);
        mem.end();
        let Some(n) = n else {
            return false;
        };
        kcore::holders::claim(fl, n);
        claimed = true;
        true
    });
    if claimed {
        Ok(())
    } else {
        Err(Status::BadState)
    }
}

/// `vmo_create_maker(vmo, job) -> maker` (STR15): a new object on the same VMO, made the file's maker, its handle carrying the source's rights and WAIT, charged to `job` (0: the caller's own) as one object and no
/// page; it holds one reference on the VMO. BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (no RESIZE or no DUPLICATE; a view), the job's errors (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, QUOTA), BAD_STATE (the VMO has no
/// content size; the file has a maker whose object is not destroyed), QUOTA, NO_MEMORY. Nothing is made on an error. In order: the handle and the job; the pre-check in one section of the family (so the BAD_STATE
/// comes before any charge); the object, made with no handle (`vmo_object_make`); the claim, which looks again (a claim that lost a race unmakes the object and answers BAD_STATE); the handle's publication.
#[inline(never)]
pub fn create_maker_in<M: PhysMem>(
    objs: &mut Kobjs,
    (handles, job): (&klock::htcell::HtCell, JobId),
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<Handle, Status> {
    let (vmo, _, flags, have) = ipc::vmo_object_of(
        objs.registry_for_call(),
        handles,
        Handle(a[0]),
        VmoRights::RESIZE | Rights::DUPLICATE,
    )?;
    // (a view is outside by definition and is never a maker, whatever rights it was given)
    if flags & ipc::vmo_obj::VIEW != 0 {
        return Err(Status::AccessDenied);
    }
    let payer = crate::payer_admit(
        objs.registry_for_call(),
        handles,
        job,
        mem.ledger(),
        (a[1], abi::deny::VMO),
    )?;
    maker_precheck(mem, vmo)?;
    let rights = Rights(have.0 | Rights::WAIT.0);
    maker_made(objs, handles, mem, vmo, (rights, payer))
}

/// `create_maker_in`'s pre-check, in one section of the VMO's family: a file record (a content size) and no maker. A frame of its own (KT13).
#[inline(never)]
fn maker_precheck<M: PhysMem>(mem: &mut dyn MemAccess<M>, vmo: VmoRef) -> Result<(), Status> {
    let r = match mem.fam(vmo).vmos.file_claimable(vmo.id) {
        Some(true) => Ok(()),
        Some(false) | None => Err(Status::BadState),
    };
    mem.end();
    r
}

/// `create_maker_in`'s end: the reference on the VMO, the object made with no handle, the claim, then the handle. Nothing is left on a refusal. A frame of its own (KT13).
#[inline(never)]
fn maker_made<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    mem: &mut dyn MemAccess<M>,
    vmo: VmoRef,
    (rights, payer): (Rights, kcore::job::Payer),
) -> Result<Handle, Status> {
    mem.fam(vmo)
        .vmos
        .retain(vmo.id)
        .map_err(|_| Status::BadHandle)?;
    // (the section ends before the object is made: `OBJ` before `VMO`)
    mem.end();
    let mut quota = Quota::new(mem.ledger(), payer);
    let obj = match ipc::vmo_object_make(objs, handles.held_mut(), vmo, &mut quota) {
        Ok(o) => o,
        Err(e) => {
            let f = mem.fam(vmo);
            let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
            mem.end();
            return Err(e);
        }
    };
    if let Err(e) = claim(objs, mem, vmo, obj) {
        // (a claim that lost a race since the pre-check: the object, its charge and its reference go; no handle was published)
        objs.release(obj);
        return Err(e);
    }
    Ok(ipc::object_publish(objs, handles.held_mut(), obj, rights))
}

/// `vmo_create_view(vmo, rights, job) -> view` (STR7, OD396): a second object on the same VMO, its handle carrying `rights` (`Rights::SAME`: the source's), charged to `job` as one object and no page.
/// BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (the handle lacks DUPLICATE; or `rights` are not a subset of the handle's: a view never has a right its source handle lacked, EXECUTE included, as a
/// duplicate has none), INVALID_ARGS (a bit no VMO handle has), the job's errors (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, QUOTA), BAD_STATE (the VMO has no content size: it is not a file), QUOTA, NO_MEMORY.
/// The view is counted in the file's `outside` (and `exec_out`, `write_out` as its rights say) from the section that makes it until its object's destruction; if it is the first, the maker's
/// level NO_HOLDERS falls in this call, before it returns.
#[inline(never)]
pub fn create_view_in<M: PhysMem>(
    objs: &mut Kobjs,
    (handles, job): (&klock::htcell::HtCell, JobId),
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<Handle, Status> {
    let (vmo, _, _, have) = ipc::vmo_object_of(
        objs.registry_for_call(),
        handles,
        Handle(a[0]),
        Rights::DUPLICATE,
    )?;
    let rights = view_rights(have, a[1])?;
    let payer = crate::payer_admit(
        objs.registry_for_call(),
        handles,
        job,
        mem.ledger(),
        (a[2], abi::deny::VMO),
    )?;
    let mut flags = ipc::vmo_obj::VIEW;
    if rights.has(VmoRights::EXECUTE) {
        flags |= ipc::vmo_obj::EXEC;
    }
    if rights.contains(Rights::WRITE) {
        flags |= ipc::vmo_obj::WRITE;
    }
    let server = view_counted(mem, vmo, flags)?;
    view_made(objs, handles, mem, (vmo, flags, server), (rights, payer))
}

/// `create_view_in`'s end, with the view counted: the object and its handle, then the level; on a refusal the count and the reference go back. A frame of its own (KT13).
#[inline(never)]
fn view_made<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    mem: &mut dyn MemAccess<M>,
    (vmo, flags, server): (VmoRef, u8, Option<kcore::object::ObjId>),
    (rights, payer): (Rights, kcore::job::Payer),
) -> Result<Handle, Status> {
    let mut quota = Quota::new(mem.ledger(), payer);
    let made =
        ipc::vmo_object_create_flags(objs, handles.held_mut(), (vmo, flags), rights, &mut quota);
    if made.is_err() {
        view_undo(mem, vmo, flags);
        return made;
    }
    // (the first view takes the level down, in this call: under the maker's `OBJ`, from the count read there. A maker that is gone, or none, has no level)
    if let Some(obj) = server {
        ipc::vmo_flags_settled(&mut objs.view(), obj, |fl| {
            let n = mem.fam(vmo).vmos.file_outside(vmo.id);
            mem.end();
            kcore::holders::settle(fl, || n, false)
        });
    }
    made
}

/// The rights of a view from the source handle's `have` and the `want` of the call: `Rights::SAME`, or a subset of `have` that a VMO handle may carry.
fn view_rights(have: Rights, want: u64) -> Result<Rights, Status> {
    let want = u32::try_from(want).map_err(|_| Status::InvalidArgs)?;
    let want = Rights(want);
    if want == Rights::SAME {
        return Ok(have);
    }
    if !want.is_valid_for(VmoRights::MASK.bits()) {
        return Err(Status::InvalidArgs);
    }
    if !want.is_subset_of(have) {
        return Err(Status::AccessDenied);
    }
    Ok(want)
}

/// The view's reference on the VMO and its place in the file's counts, in one section of the VMO's family (BAD_STATE for a VMO that has no content size); the object of the file's maker, if
/// it has one. A frame of its own (KT13).
#[inline(never)]
fn view_counted<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: VmoRef,
    flags: u8,
) -> Result<Option<kcore::object::ObjId>, Status> {
    let f = mem.fam(vmo);
    f.vmos.retain(vmo.id).map_err(|_| Status::BadHandle)?;
    let hold = Hold {
        exec: flags & ipc::vmo_obj::EXEC != 0,
        write: flags & ipc::vmo_obj::WRITE != 0,
    };
    if !f.vmos.file_out_add(vmo.id, hold) {
        let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
        mem.end();
        return Err(Status::BadState);
    }
    let server = f.vmos.file_server(vmo.id);
    mem.end();
    Ok(server)
}

/// A view whose object could not be made: its reference and its place in the counts go back. A frame of its own (KT13).
#[inline(never)]
fn view_undo<M: PhysMem>(mem: &mut dyn MemAccess<M>, vmo: VmoRef, flags: u8) {
    let f = mem.fam(vmo);
    f.vmos.file_out_drop(
        vmo.id,
        Hold {
            exec: flags & ipc::vmo_obj::EXEC != 0,
            write: flags & ipc::vmo_obj::WRITE != 0,
        },
    );
    let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
    mem.end();
}
