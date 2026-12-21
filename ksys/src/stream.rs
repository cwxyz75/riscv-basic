//! Streams and the content size of a file VMO (STR1, OD394; KERNEL-V1-SPEC amendment of 2026-12-20): the calls that make and change them. `stream_create` makes the stream's
//! record in the VMO's file (`Vmos::stream_new`), the object that names it and its handle; `stream_seek` and `stream_set_flags` change the record in one section of the VMO's family;
//! `vmo_set_content_size` resolves its handle here and its steps are the kernel's (`kernel::user::stream`, which waits for what holds a step off). The transfers
//! (`stream_readv`, `stream_writev`) are the kernel's too: they copy to and from the caller's memory and wait for the holds.
//!
//! Every status of a refused step is named in [`file_status`], so that a new `VmoError` has to be given its status here.

use abi::rights::{Rights, VmoRights};
use abi::status::Status;
use abi::Handle;
use kcore::aspace::{VmoError, VmoRef};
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
    let vmo = ipc::vmo_of(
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
    if a[2] > abi::user::TOP {
        return Err(Status::InvalidArgs);
    }
    let key = stream_key(mem, vmo, flags, a[2])?;
    // (the stream's rights are the ones its flags give: READ and WRITE only as made, INSPECT, and the right to hand it on)
    let rights = (Rights::STREAM.0 & !(Rights::READ.0 | Rights::WRITE.0)) | need;
    make_in(
        objs,
        handles,
        mem,
        (ipc::StreamObj { vmo, key }, Rights(rights)),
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
    (body, rights): (ipc::StreamObj, Rights),
    payer: kcore::job::Payer,
) -> Result<Handle, Status> {
    let mut quota = Quota::new(mem.ledger(), payer);
    let made = ipc::stream_object_create_with(objs, handles.held_mut(), body, rights, &mut quota);
    if made.is_err() {
        stream_undo(mem, body.vmo, body.key);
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
) -> Result<u64, Status> {
    let f = mem.fam(vmo);
    f.vmos.retain(vmo.id).map_err(|_| Status::BadHandle)?;
    match f.vmos.stream_new(vmo.id, flags as u32, seek) {
        Ok(k) => {
            mem.end();
            Ok(k)
        }
        Err(e) => {
            let f = mem.fam(vmo);
            let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
            mem.end();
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
fn stream_undo<M: PhysMem>(mem: &mut dyn MemAccess<M>, vmo: VmoRef, key: u64) {
    let f = mem.fam(vmo);
    let _ = f.vmos.stream_remove(vmo.id, key);
    let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
    mem.end();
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

/// The VMO a `vmo_set_content_size` names: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for no RESIZE.
pub fn content_vmo(
    objs: &Kobjs,
    handles: &dyn kcore::hview::Lookup,
    h: Handle,
) -> Result<VmoRef, Status> {
    ipc::vmo_of(objs.registry_for_call(), handles, h, VmoRights::RESIZE)
}
