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
        VmoError::ReadOnly | VmoError::Sealed => Status::AccessDenied,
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
        | VmoError::Mapped
        | VmoError::ParentOpen
        | VmoError::Unclean => Status::BadState,
    }
}

/// `stream_create(vmo, flags, seek, job) -> stream`: the checks in the order of SYSCALLS.md (INVALID_ARGS for flags the call does not know or neither READ nor WRITE; then the handle, **a VMO or a File** (STR20):
/// BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for READ or WRITE the flags ask for and the handle lacks; then the job: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for no MANAGE or a creation
/// policy that denies streams; INVALID_ARGS for a seek offset past the user limit; NOT_SUPPORTED for a VMO the stream's rights cannot be served on: **the read gate** (a stream with READ only: device
/// memory) and **the write gate** (a stream with WRITE: device, DMA and LARGE VMOs, a pager's VMO that is not a file, one with a pager above it, a RESERVE child; STR18; and a **private copy** of a File, which is
/// written through a mapping only, STR20)), then QUOTA, then NO_MEMORY. Every VMO has a content size and the file's record is made here if it has none. **Nothing of the stream is left on an error**: the VMO's reference and the stream's record go back; the file's record, once made, stays until the VMO dies (it is bounded, one per VMO, and paid by
/// the VMO's own record). The stream holds one reference on the VMO.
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
    let held = ipc::vmo_or_file_of(
        objs.registry_for_call(),
        handles,
        Handle(a[0]),
        Rights(need),
    )?;
    let (vmo, have) = (held.vmo, held.rights);
    // (STR18, item 11: the stream commits a RESERVE VMO's pages only if the handle it is made from has COMMIT, or it is made from a File of a file that had a granter; review item 1: it grows a resizable VMO that has no
    // granter only if the handle has RESIZE. A File has neither right)
    let commit = have.has(VmoRights::COMMIT);
    let resize = have.has(VmoRights::RESIZE);
    let payer = crate::payer_admit(
        objs.registry_for_call(),
        handles,
        job,
        mem.ledger(),
        (a[3], abi::deny::STREAM),
    )?;
    stream_finish(
        objs,
        handles,
        mem,
        (
            vmo,
            (held.counted(), held.file, held.copy()),
            need,
            (commit, resize),
        ),
        (a, payer),
    )
}

/// [`create_in`]'s end after the job's checks: the seek offset, the record's making and the object. A frame of its own (KT13).
#[inline(never)]
fn stream_finish<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    mem: &mut dyn MemAccess<M>,
    (vmo, (view, file, copy), need, (commit, resize)): (
        VmoRef,
        (bool, bool, bool),
        u32,
        (bool, bool),
    ),
    (a, payer): (&[u64; 6], kcore::job::Payer),
) -> Result<Handle, Status> {
    let flags = a[1];
    // (STR7: a stream made from a File that `file_create` made is a holder outside the file's maker, counted from its making to its destruction. STR20: `file`: made from any File, the side the server's grants bind)
    let write = flags & abi::stream::WRITE != 0;
    if a[2] > abi::user::TOP {
        return Err(Status::InvalidArgs);
    }
    // (STR20: a private copy is written through a mapping only, whatever backs it)
    if write && copy {
        return Err(Status::NotSupported);
    }
    // (the gate first: a VMO the stream cannot be served on is NOT_SUPPORTED, whatever the room for its records (STR18, review item 10))
    stream_gate(mem, vmo, write)?;
    // (STR14: the seek hold's node in the donation graph is made before the section that publishes the stream's record, and is the record's from then on. STR18: and the node of the file's own record,
    // if the VMO has none yet: no node is made under the family's lock)
    let rec_node = rec_node_for(mem, vmo)?;
    let node = match mem.hold_nodes().make() {
        Some(n) => n,
        None => {
            retire_unused(mem, rec_node);
            return Err(Status::NoMemory);
        }
    };
    let (key, granted) = stream_key(
        mem,
        vmo,
        flags,
        a[2],
        (
            view.then_some(Hold { exec: false, write }),
            (node, rec_node),
        ),
    )?;
    // (the stream's rights are the ones its flags give: READ and WRITE only as made, INSPECT, and the right to hand it on)
    let rights = (Rights::STREAM.0 & !(Rights::READ.0 | Rights::WRITE.0)) | need;
    make_in(
        objs,
        handles,
        mem,
        (
            (vmo, key, (view, file), write),
            (commit, resize, granted && file),
            Rights(rights),
        ),
        payer,
    )
}

/// What `make_in` is given of a stream: the VMO, the record's key, whether it was made from a counted File and from any File, and whether it writes; the three rights it remembers (`commit`, `resize`, `granted`); and its handle's rights.
type StreamParts = (
    (VmoRef, u64, (bool, bool), bool),
    (bool, bool, bool),
    Rights,
);

/// The end of [`create_in`], after every check and the record's making: the charge's quota, then the object and its handle; on a refusal the record and the VMO's reference go back.
/// A frame of its own (KT13).
#[inline(never)]
fn make_in<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    mem: &mut dyn MemAccess<M>,
    ((vmo, key, (view, file), write), (commit, resize, granted), rights): StreamParts,
    payer: kcore::job::Payer,
) -> Result<Handle, Status> {
    let body = ipc::StreamObj {
        vmo,
        key,
        view,
        write,
        file,
        commit,
        resize,
        granted,
    };
    let mut quota = Quota::new(mem.ledger(), payer);
    let obj = ipc::stream_object_create_with(objs, handles.held_mut(), body, rights, &mut quota);
    if obj.is_err() {
        stream_undo(mem, body);
    }
    obj
}

/// The write gate a stream's flags pass (`Vmos::stream_gate`), in one section, before anything is made. A frame of its own (KT13).
#[inline(never)]
fn stream_gate<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: VmoRef,
    write: bool,
) -> Result<(), Status> {
    let r = mem.fam(vmo).vmos.stream_gate(vmo.id, write);
    mem.end();
    r.map_err(file_status)
}

/// The hold node of the file's record, if the VMO has no record yet (STR18: made outside every section; 0: none needed). A frame of its own (KT13).
#[inline(never)]
fn rec_node_for<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: VmoRef,
) -> Result<kcore::sched::Tid, Status> {
    let has = mem.fam(vmo).vmos.has_file(vmo.id);
    mem.end();
    if has {
        return Ok(0);
    }
    mem.hold_nodes().make().ok_or(Status::NoMemory)
}

/// Retire a hold node a call made and no record took (0: none).
fn retire_unused<M: PhysMem>(mem: &mut dyn MemAccess<M>, node: kcore::sched::Tid) {
    if node != 0 {
        mem.hold_nodes().retire(node);
    }
}

/// The VMO's reference and the stream's record in its file (made here if the VMO has none, with `rec_node`), in one section of its family: the key. The nodes the record did not take are retired
/// after the section. A frame of its own (KT13).
#[inline(never)]
fn stream_key<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: VmoRef,
    flags: u64,
    seek: u64,
    (counted, (node, mut rec_node)): (Option<Hold>, (kcore::sched::Tid, kcore::sched::Tid)),
) -> Result<(u64, bool), Status> {
    let f = mem.fam(vmo);
    if f.vmos.retain(vmo.id).is_err() {
        mem.end();
        mem.hold_nodes().retire(node);
        retire_unused(mem, rec_node);
        return Err(Status::BadHandle);
    }
    match f
        .vmos
        .stream_new(vmo.id, (flags as u32, seek), (node, &mut rec_node))
    {
        Ok(k) => {
            // (STR7: counted in the section that makes the stream's record: the file's record is there now)
            if let Some(h) = counted {
                f.vmos.file_out_add(vmo.id, h);
            }
            // (the file's granter as of this stream's making, which only this stream's commit rights read: review item 2; the record is this call's if its node was taken)
            let granted = f.vmos.file_has_granter(vmo.id);
            mem.end();
            // (a record another call made meanwhile leaves this one's node unused)
            retire_unused(mem, rec_node);
            Ok((k, granted))
        }
        Err(e) => {
            let f = mem.fam(vmo);
            let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
            mem.end();
            // (the nodes were not taken into a record)
            mem.hold_nodes().retire(node);
            retire_unused(mem, rec_node);
            Err(file_status(e))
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
/// file: the one place a file gets a maker (`pager_create_vmo`, `vmo_create_maker`). Under the object's `OBJ`, in one take: in **one section of the family**, the claim in the file's record
/// (`Vmos::file_claim`: a file record, and no maker) and the count of holders outside read there; then SERVER on the object's flags and the level NO_HOLDERS made to match that count
/// (`kcore::holders::claim`). BAD_STATE (nothing changed) if the file has a maker, NO_MEMORY (nothing changed) if its record cannot be made (STR18: `Vmos::file_claim` makes it with `node`). Run with no `OBJ0`, from the caller's own `HT` (`HT`, `OBJ`, `VMO`).
#[inline(never)]
pub fn claim<M: PhysMem>(
    objs: &mut Kobjs,
    mem: &mut dyn MemAccess<M>,
    vmo: VmoRef,
    obj: kcore::object::ObjId,
    node: &mut kcore::sched::Tid,
) -> Result<(), Status> {
    let mut claimed = Err(Status::BadState);
    ipc::vmo_flags_settled(&mut objs.view(), obj, |fl| {
        if *fl & ipc::vmo_obj::SERVER != 0 {
            return false;
        }
        let n = mem.fam(vmo).vmos.file_claim(vmo.id, obj, node);
        mem.end();
        let n = match n {
            Ok(Some(n)) => n,
            Ok(None) => return false,
            Err(e) => {
                claimed = Err(file_status(e));
                return false;
            }
        };
        kcore::holders::claim(fl, n);
        claimed = Ok(());
        true
    });
    claimed
}

/// `vmo_create_maker(vmo, job) -> maker` (STR15): a new object on the same VMO, made the file's maker, its handle carrying the source's rights and WAIT, charged to `job` (0: the caller's own) as one object and no
/// page; it holds one reference on the VMO. BAD_HANDLE, WRONG_TYPE (a File: a File is never a maker, STR20), ACCESS_DENIED (no RESIZE or no DUPLICATE), the job's errors (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, QUOTA), BAD_STATE (the file has a maker whose object is not destroyed), QUOTA, NO_MEMORY. Nothing is made on an error. In order: the handle and the job; the pre-check in one section of the family (so the BAD_STATE
/// comes before any charge); the object, made with no handle (`vmo_object_make`); the claim, which looks again (a claim that lost a race unmakes the object and answers BAD_STATE); the handle's publication.
#[inline(never)]
pub fn create_maker_in<M: PhysMem>(
    objs: &mut Kobjs,
    (handles, job): (&klock::htcell::HtCell, JobId),
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
) -> Result<Handle, Status> {
    // (a File is outside by definition and is never a maker, whatever rights it was given: the resolver of a VMO answers WRONG_TYPE for one)
    let (vmo, _, _, have) = ipc::vmo_object_of(
        objs.registry_for_call(),
        handles,
        Handle(a[0]),
        VmoRights::RESIZE | Rights::DUPLICATE,
    )?;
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

/// `create_maker_in`'s pre-check, in one section of the VMO's family: no maker (the VMO need not have a file record yet: the claim makes it, STR18). A frame of its own (KT13).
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
    // (STR18: the claim makes the file's record if the VMO has none: its hold node is made here, outside every section)
    let mut node = match rec_node_for(mem, vmo) {
        Ok(n) => n,
        Err(e) => {
            let f = mem.fam(vmo);
            let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
            mem.end();
            return Err(e);
        }
    };
    let r = maker_claimed(objs, handles, mem, vmo, (rights, payer), &mut node);
    // (the node the record took is 0; one left over (a record made meanwhile, or a refusal) is retired)
    retire_unused(mem, node);
    r
}

/// `maker_made`'s object and claim: the object made with no handle (its reference is the one `maker_made` took), the claim, the handle. On a refusal the object, its charge and the
/// reference are gone. A frame of its own (KT13).
#[inline(never)]
fn maker_claimed<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    mem: &mut dyn MemAccess<M>,
    vmo: VmoRef,
    (rights, payer): (Rights, kcore::job::Payer),
    node: &mut kcore::sched::Tid,
) -> Result<Handle, Status> {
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
    if let Err(e) = claim(objs, mem, vmo, obj, node) {
        // (a claim that lost a race since the pre-check, or found no room for the record: the object, its charge and its reference go; no handle was published)
        objs.release(obj);
        return Err(e);
    }
    Ok(ipc::object_publish(objs, handles.held_mut(), obj, rights))
}

/// The rights of a File made over `vmo` from a handle that holds `have`, `asked` as `file_rights` takes it. (STR22: a pager's VMO handle has no TRANSFER, so that no program is sent one; a File over it may be sent: the file
/// server's clients are handed Files, so its File may carry TRANSFER whatever the maker's handle lacks: INVARIANTS H3. The widening is for a pager's VMO alone: an ordinary VMO's handle that lacks TRANSFER makes a File that lacks it.)
/// A handle that has TRANSFER needs no look. Otherwise takes the file's family for the look and ends the section. A frame of its own (KT13).
#[inline(never)]
fn file_rights_over<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
    have: Rights,
    asked: u64,
) -> Result<Rights, Status> {
    if have.contains(Rights::TRANSFER) {
        return file_rights(have, asked);
    }
    let is_pager = mem.fam(vmo).vmos.is_pager(vmo.id);
    mem.end();
    let have = if is_pager {
        Rights(have.0 | Rights::TRANSFER.0)
    } else {
        have
    };
    file_rights(have, asked)
}

/// `file_create(vmo, rights, job) -> file` (STR7, OD396; STR20, OD445): a File over the same VMO, its handle carrying `rights` (`Rights::SAME`: the source's, narrowed to what a File may carry), charged to `job` as one object and no page.
/// BAD_HANDLE, WRONG_TYPE (a File is no source: duplicate the File, or make it from the VMO), ACCESS_DENIED (the handle lacks DUPLICATE; or `rights` are not a subset of the handle's: a File never has a right its source handle
/// lacked, EXECUTE included, as a duplicate has none, **but for TRANSFER on a pager's VMO**: that handle has none, and its Files may: INVARIANTS H3), INVALID_ARGS (a bit no File carries: COMMIT, RESIZE, WAIT, DMA and the rest of what a VMO has), the job's errors (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, QUOTA), QUOTA, NO_MEMORY
/// (the room for the file's record, made here if the VMO has none: STR18). The File is counted in the file's `outside` (and `exec_out`, `write_out` as its rights say) from the section that makes it until its object's destruction;
/// if it is the first, the maker's level NO_HOLDERS falls in this call, before it returns.
#[inline(never)]
pub fn create_file_in<M: PhysMem>(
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
    let rights = file_rights_over(mem, vmo, have, a[1])?;
    let payer = crate::payer_admit(
        objs.registry_for_call(),
        handles,
        job,
        mem.ledger(),
        (a[2], abi::deny::VMO),
    )?;
    let mut flags = ipc::file_obj::COUNTED;
    if rights.has(abi::rights::FileRights::EXECUTE) {
        flags |= ipc::file_obj::EXEC;
    }
    if rights.contains(Rights::WRITE) {
        flags |= ipc::file_obj::WRITE;
    }
    let server = file_counted(mem, vmo, flags)?;
    file_made(objs, handles, mem, (vmo, flags, server), (rights, payer))
}

/// `create_file_in`'s end, with the File counted: the object and its handle, then the level; on a refusal the count and the reference go back. A frame of its own (KT13).
#[inline(never)]
fn file_made<M: PhysMem>(
    objs: &mut Kobjs,
    handles: &klock::htcell::HtCell,
    mem: &mut dyn MemAccess<M>,
    (vmo, flags, server): (VmoRef, u8, Option<kcore::object::ObjId>),
    (rights, payer): (Rights, kcore::job::Payer),
) -> Result<Handle, Status> {
    let mut quota = Quota::new(mem.ledger(), payer);
    let made = ipc::file_object_create(objs, handles.held_mut(), (vmo, flags), rights, &mut quota);
    if made.is_err() {
        file_undo(mem, vmo, flags);
        return made;
    }
    // (the first File takes the level down, in this call: under the maker's `OBJ`, from the count read there. A maker that is gone, or none, has no level)
    if let Some(obj) = server {
        ipc::vmo_flags_settled(&mut objs.view(), obj, |fl| {
            let n = mem.fam(vmo).vmos.file_outside(vmo.id);
            mem.end();
            kcore::holders::settle(fl, || n, false)
        });
    }
    made
}

/// The rights of a File from the source handle's `have` and the `want` of the call: `Rights::SAME` (the source's, narrowed to what a File may carry), or a subset of `have` that a File may carry (`Rights::FILE`).
fn file_rights(have: Rights, want: u64) -> Result<Rights, Status> {
    let want = u32::try_from(want).map_err(|_| Status::InvalidArgs)?;
    let want = Rights(want);
    if want == Rights::SAME {
        return Ok(Rights(have.0 & Rights::FILE.0));
    }
    // (a bit no File has, COMMIT, RESIZE, WAIT and the rest, is INVALID_ARGS, before the source handle is looked at again)
    if want.0 & !Rights::FILE.0 != 0 {
        return Err(Status::InvalidArgs);
    }
    if !want.is_subset_of(have) {
        return Err(Status::AccessDenied);
    }
    Ok(want)
}

/// The File's reference on the VMO and its place in the file's counts, in one section of the VMO's family (the file's record is made there if the VMO has none, with a node made before the section:
/// STR18; NO_MEMORY changes nothing); the object of the file's maker, if it has one. A frame of its own (KT13).
#[inline(never)]
fn file_counted<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: VmoRef,
    flags: u8,
) -> Result<Option<kcore::object::ObjId>, Status> {
    let mut node = rec_node_for(mem, vmo)?;
    let f = mem.fam(vmo);
    if f.vmos.retain(vmo.id).is_err() {
        mem.end();
        retire_unused(mem, node);
        return Err(Status::BadHandle);
    }
    let hold = Hold {
        exec: flags & ipc::file_obj::EXEC != 0,
        write: flags & ipc::file_obj::WRITE != 0,
    };
    match f.vmos.file_rec_ensure(vmo.id, &mut node) {
        Ok(_) => {}
        Err(e) => {
            let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
            mem.end();
            retire_unused(mem, node);
            return Err(file_status(e));
        }
    }
    let counted = f.vmos.file_out_add(vmo.id, hold);
    debug_assert!(counted, "the file's record was just made");
    // (STR24: a File is being made from the VMO: from here it is a file's VMO, for good, a fact `file_mark` sets once in this section and nothing clears)
    f.vmos.file_mark(vmo.id);
    let server = f.vmos.file_server(vmo.id);
    mem.end();
    // (a record another call made meanwhile leaves this one's node unused)
    retire_unused(mem, node);
    Ok(server)
}

/// A File whose object could not be made: its reference and its place in the counts go back. A frame of its own (KT13).
#[inline(never)]
fn file_undo<M: PhysMem>(mem: &mut dyn MemAccess<M>, vmo: VmoRef, flags: u8) {
    let f = mem.fam(vmo);
    f.vmos.file_out_drop(
        vmo.id,
        Hold {
            exec: flags & ipc::file_obj::EXEC != 0,
            write: flags & ipc::file_obj::WRITE != 0,
        },
    );
    let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
    mem.end();
}
