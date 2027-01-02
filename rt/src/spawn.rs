//! Building and starting a process from an ELF image in userland (S4-SPEC sections 5, 6, 10):
//! the kernel never parses an executable for this. It is the core of the launcher service and
//! of `init`, which has to start the first services without one.
//!
//! Two ways to read the image. The one-shot `spawn_*` functions read it synchronously (a [`Source`]; [`spawn_from_vmo_in`] and the others) and are for a **trusted**
//! image: the boot image, init's and the tests' starts. [`Load`] is for a **client's** image: the same load as a state machine over read requests
//! (`crate::aread`), which holds no thread while it waits for the image and is bound on the server's port; the machine itself, and the steps both share, are
//! `svc::aload`, tested on the host.
//!
//! **A dynamic program** (DL1: its `PT_INTERP` names `libos.so`) is started as this process's image of `libos.so` ([`set_interpreter`]; DL8: a one-shot
//! start by a spawner that holds none takes the `lib/libos.so` of the boot image the program itself lies in, so every starter from the boot image starts
//! one), which is given the
//! program and the loader service in the startup message: the channel its asker named, else a new one of this process's loader service ([`set_loader_service`]).
//!
//! **What is shared** (DL4, `svc::aload::segment_plan`): text and plain read-only data of the boot image, and of a File of the file protocol's exec form given to [`Load`], are
//! mapped from it into the new process; the rest is copied into ordinary memory of the process's job.

use crate::sys;
use abi::rights::{Rights, VmoRights};
use core::sync::atomic::{AtomicU64, Ordering};
use kshared::elf::{self, Backing, Origin, Source};
use svc::aload::{self, LoaderRole, RoleFault};

/// An ELF image in a VMO, read in pieces (KLIM4: a program is never copied whole into the spawner's heap, so its size is the VMO's and the job's quota bounds
/// what it can hold). The VMO handle is the caller's; it is only read.
pub struct VmoSource {
    vmo: u64,
    base: u64,
    len: u64,
}

impl VmoSource {
    /// The `len` bytes of `vmo` from `offset`; `None` if they are not inside the VMO or File (or it cannot be asked its size: `sys::bytes_held`, STR20). The extent check takes either; the reads below are `vmo_read`s,
    /// which are a VMO's (a File's image is read with read requests: `Load`, the launcher's).
    pub fn new(vmo: u64, offset: u64, len: u64) -> Option<VmoSource> {
        let size = sys::bytes_held(vmo);
        if size.status != 0 || offset.checked_add(len)? > size.a1 as u64 {
            return None;
        }
        Some(VmoSource {
            vmo,
            base: offset,
            len,
        })
    }
}

impl Source for VmoSource {
    fn len(&self) -> u64 {
        self.len
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> bool {
        let Some(end) = offset.checked_add(buf.len() as u64) else {
            return false;
        };
        if end > self.len {
            return false;
        }
        if buf.is_empty() {
            return true;
        }
        sys::vmo_read(self.vmo, self.base + offset, buf.as_mut_ptr(), buf.len()).status == 0
    }
    /// What [`image_backing`] says. (This source reads with `vmo_read`, which refuses a File: a File is [`Load`]'s.)
    fn backing(&self) -> Option<Backing> {
        image_backing(self.vmo, self.base)
    }
    fn origin(&self) -> Option<Origin> {
        Some(Origin {
            vmo: self.vmo,
            offset: self.base,
            len: self.len,
        })
    }
}

// ---- the interpreter of dynamic programs (DL1) ----

/// The boot-image VMO `lib/libos.so` is an entry of (ours; 0: none), where in it and how long. Set once, at a program's start.
static INTERPRETER_VMO: AtomicU64 = AtomicU64::new(0);
static INTERPRETER_AT: AtomicU64 = AtomicU64::new(0);
static INTERPRETER_LEN: AtomicU64 = AtomicU64::new(0);

/// Give this process's spawns their interpreter: `lib/libos.so` of the boot image held in `image` (READ, MAP, EXECUTE, DUPLICATE, INSPECT: the
/// handle is taken, and kept for as long as the process runs). It is for a spawner whose programs are not entries of a boot image that has one (a
/// client's File or VMO: [`Load`]); without it such a dynamic program is refused (`BadElf`). `false`, with the handle closed: the
/// image has no such entry, or an interpreter is held already.
pub fn set_interpreter(image: u64) -> bool {
    // (TRANSFER was for getting the handle here: it is not kept)
    let kept = rights_of(image).map(|r| r & view_rights() & !Rights::TRANSFER.0);
    let image = match kept.map(|keep| sys::handle_replace(image, keep)) {
        Ok(r) if r.status == 0 => r.a1 as u64,
        _ => {
            sys::handle_close(image);
            return false;
        }
    };
    let found = boot_entry(image, INTERPRETER_ENTRY);
    let set = found.is_some_and(|e| {
        let first = INTERPRETER_VMO.load(Ordering::Acquire) == 0;
        if first {
            INTERPRETER_AT.store(e.offset, Ordering::Release);
            INTERPRETER_LEN.store(e.len, Ordering::Release);
            INTERPRETER_VMO.store(e.vmo, Ordering::Release);
        }
        first
    });
    if !set {
        sys::handle_close(image);
    }
    set
}

/// This process's channel of the loader service its spawns' dynamic programs are served by (0: none). Set once, at a program's start.
static LOADER_SERVICE: AtomicU64 = AtomicU64::new(0);

/// Give this process's spawns their loader service: a new channel of the one on `ch` is made for each dynamic program whose asker named none
/// (`proto::ldsvc::Request::Clone`, a call the service answers at once; the service is **trusted**, as whoever gave this process the role is: it is waited on
/// with no deadline). The handle is taken, and kept for as long as the process runs. `false`, with it
/// closed: one is held already.
pub fn set_loader_service(ch: u64) -> bool {
    let set = LOADER_SERVICE
        .compare_exchange(0, ch, Ordering::AcqRel, Ordering::Acquire)
        .is_ok();
    if !set {
        sys::handle_close(ch);
    }
    set
}

/// The boot image's entry of [`svc::aload::INTERPRETER`].
const INTERPRETER_ENTRY: &[u8] = b"lib/libos.so";

fn interpreter() -> Option<ImageRef> {
    let vmo = INTERPRETER_VMO.load(Ordering::Acquire);
    (vmo != 0).then(|| ImageRef {
        vmo,
        offset: INTERPRETER_AT.load(Ordering::Acquire),
        len: INTERPRETER_LEN.load(Ordering::Acquire),
    })
}

/// The rights of `h`, or the kernel's status.
fn rights_of(h: u64) -> Result<u32, i32> {
    let b = sys::handle_basic(h).map_err(|r| r.status)?;
    Ok(b.rights as u32)
}

/// A duplicate of the boot-image handle `image` with no more than a holder of the interpreter needs ([`set_interpreter`]), and TRANSFER to be sent on.
pub fn interpreter_image(image: u64) -> Result<u64, i32> {
    let keep = view_rights() & rights_of(image)?;
    let d = sys::handle_duplicate(image, keep);
    if d.status != 0 {
        return Err(d.status);
    }
    Ok(d.a1 as u64)
}

/// What a loader does with an image's handle: read it, map it (to execute), duplicate it narrowed, ask what it is, and send it.
fn view_rights() -> u32 {
    Rights::READ.0
        | VmoRights::MAP.bits()
        | VmoRights::EXECUTE.bits()
        | Rights::DUPLICATE.0
        | Rights::TRANSFER.0
        | Rights::INSPECT.0
}

/// The program's handle for its interpreter (`Role::ProgramImage`): the handle itself narrowed, if the program is at its start; else a read-only child
/// of the extent, its content size the program's length, charged to `job` (a VMO's only: nothing gives a part of a File but a private copy of it, and a
/// File's program starts at its start). A program at offset 0 is taken to be all that its handle names: what follows it there is given with it (it is the
/// asker's own handle, so nothing is widened beyond what the asker chose).
fn program_view(program: Origin, job: u64) -> Result<u64, i32> {
    let keep = view_rights();
    if program.offset == 0 {
        let d = sys::handle_duplicate(program.vmo, keep & rights_of(program.vmo)?);
        return if d.status != 0 {
            Err(d.status)
        } else {
            Ok(d.a1 as u64)
        };
    }
    let c = sys::vmo_create_child(
        program.vmo,
        program.offset,
        program.len,
        job,
        abi::child_flags::PRIVATE,
    );
    if c.status != 0 {
        return Err(c.status);
    }
    let child = c.a1 as u64;
    let narrowed = rights_of(child).and_then(|had| {
        let r = sys::handle_replace(child, keep & had);
        if r.status != 0 {
            Err(r.status)
        } else {
            Ok(r.a1 as u64)
        }
    });
    narrowed.inspect_err(|_| {
        sys::handle_close(child);
    })
}

fn startup_role(role: LoaderRole) -> proto::startup::Role {
    match role {
        LoaderRole::ProgramImage => proto::startup::Role::ProgramImage,
        LoaderRole::LoaderService => proto::startup::Role::LoaderService,
    }
}

/// Is `image` a File this process may not run: one without EXECUTE (DL4, OD517)? What a file server hands a client is a File (STR20), and it has EXECUTE only by the
/// exec form of `GETVMO` on a connection that has the EXECUTE right, so this is how a connection without it cannot run a file it can read. A VMO is not a file
/// of a server's: it is memory its holder made or was given, and what is in it runs (a holder of READ can always copy bytes into its own).
fn may_not_run(image: u64) -> bool {
    sys::handle_basic(image).is_ok_and(|b| {
        b.kind == abi::info::kind::FILE && b.rights & u64::from(VmoRights::EXECUTE.bits()) == 0
    })
}

/// [`Source::backing`] of the image at `at` in `vmo`: what the kernel says of the object and of this handle to it. A kernel call that fails says no (the
/// image is then copied). Two kinds of image are mapped: a VMO sealed against writes (the boot image, which the kernel holds every holder to), and a **File with
/// EXECUTE and no WRITE**, the shape of the file protocol's exec form, whose server refuses writers while it is held. **That is the server's promise, not the
/// kernel's:** a client can make such a File over memory it can still write, or over its own pager's, and then the program it started is not the bytes that were
/// checked, and it can change them or hold them back. That hurts its own program only, which holds what that client forwarded and nothing more, in a job of that
/// client's; the loader touches none of it.
fn image_backing(vmo: u64, at: u64) -> Option<Backing> {
    let basic = sys::handle_basic(vmo).ok()?;
    let has = |r: u32| basic.rights & u64::from(r) != 0;
    // (a File's rights are numbered as a VMO's, STR20)
    if !has(VmoRights::MAP.bits()) || !has(Rights::DUPLICATE.0) {
        return None;
    }
    let held = basic.kind == abi::info::kind::FILE;
    let exec = has(VmoRights::EXECUTE.bits());
    if held {
        if !exec || has(Rights::WRITE.0) {
            return None;
        }
    } else {
        // (SHRINK too: a VMO sealed against writes alone can still be shrunk and grown again, and its bytes are then zeros)
        let need = abi::info::vmo_info_flags::SEAL_WRITE | abi::info::vmo_info_flags::SEAL_SHRINK;
        if sys::vmo_record(vmo).ok()?.flags & need != need {
            return None;
        }
    }
    Some(Backing {
        vmo,
        at,
        exec,
        held,
    })
}

/// The bytes a copy of an image's segment from its source to the segment's VMO moves at a time (KLIM4).
const COPY_PIECE: usize = svc::aload::COPY_PIECE;

pub use svc::aload::{caller_rights, SpawnError};

const PF_R: u64 = 1;
const PF_W: u64 = 2;
const PF_X: u64 = 4;

/// The ABI version of the running kernel (`sys_abi_version`, `a1` the major and `a2` the minor), or `None` if the call failed or the numbers are not `u32`.
fn running_abi() -> Option<(u32, u32)> {
    let v = crate::library::abi_version();
    (v.status == 0)
        .then(|| u32::try_from(v.a1).ok().zip(u32::try_from(v.a2).ok()))
        .flatten()
}

/// Whether `image` may run on this kernel: it carries an ABI note whose pair fits (`kshared::elf::abi_fits`, P10). A program with no note was not built by
/// this tree's rules and is refused (AC1b). The check every path that makes a process from an ELF makes: [`spawn_in_exact`] before it creates anything,
/// and [`map_image`] for a caller that builds the process itself.
pub fn check_abi(image: &[u8]) -> Result<(), SpawnError> {
    check_abi_src(image)
}

/// [`check_abi`] of an image a [`Source`] holds (the note is walked in place, a piece at a time).
pub fn check_abi_src<S: Source + ?Sized>(image: &S) -> Result<(), SpawnError> {
    match (running_abi(), elf::abi_note_source(image)) {
        (_, Err(elf::NoteError::NoMemory)) => {
            Err(SpawnError::Sys(abi::status::Status::NoMemory.code()))
        }
        (Some(running), Ok(built)) if abi::version::compatible(built, running) => Ok(()),
        _ => Err(SpawnError::AbiMismatch),
    }
}

/// Create a process from `image`, send `startup` with `handles` (they move into the child's
/// bootstrap message), and start it. Returns the process handle narrowed to
/// [`caller_rights`]. **The handles are consumed in every case**: they move into the child's
/// message, or (on failure before that) are closed here. On failure everything created here is
/// released.
pub fn spawn(image: &[u8], startup: &[u8], handles: &[u64]) -> Result<u64, SpawnError> {
    spawn_in(image, startup, handles, 0)
}

/// `spawn` with exactly the startup message and handles given: the child gets **no** debug resource (HD4). The launcher uses this for the programs it
/// starts on a client's behalf; `spawn` and `spawn_in` hand the caller's own debug resource on, for the trusted services a supervisor starts.
pub fn spawn_exact(image: &[u8], startup: &[u8], handles: &[u64]) -> Result<u64, SpawnError> {
    spawn_in_exact(image, startup, handles, 0)
}

/// The startup message and handles with a duplicate of this process's debug resource added (HD4), if it has one and the message is one it can
/// extend (`proto::startup::with_role_handle`, which is host-tested under the failing allocator); otherwise copies of the ones given. The handles are consumed
/// either way, as `spawn` consumes them: closed here if the copies cannot be made (`Sys(NO_MEMORY)`).
fn with_debug(
    startup: &[u8],
    handles: &[u64],
) -> Result<(falloc::FVec<u8>, falloc::FVec<u64>), SpawnError> {
    use proto::startup::{with_role_handle, Role};
    let dbg = crate::debug::handle();
    let made = if dbg == 0 {
        falloc::FVec::try_from_slice(startup)
            .and_then(|st| Ok((st, falloc::FVec::try_from_slice(handles)?)))
    } else {
        with_role_handle(startup, handles, Role::Debug, || {
            let d = sys::handle_duplicate(dbg, Rights::SAME.0);
            (d.status == 0).then_some(d.a1 as u64)
        })
    };
    made.map_err(|_| {
        for &h in handles {
            sys::handle_close(h);
        }
        SpawnError::Sys(abi::status::Status::NoMemory.code())
    })
}

/// Like [`spawn`], with the process and all the memory built for it charged to `job` (a job
/// handle with MANAGE; 0 means the caller's own job). The new process lives in `job`, so its
/// limits are the program's limits.
pub fn spawn_in(
    image: &[u8],
    startup: &[u8],
    handles: &[u64],
    job: u64,
) -> Result<u64, SpawnError> {
    let (bytes, hs) = with_debug(startup, handles)?;
    spawn_in_exact(image, &bytes, &hs, job)
}

/// `spawn_in` with exactly the startup message and handles given (no debug resource is added).
pub fn spawn_in_exact(
    image: &[u8],
    startup: &[u8],
    handles: &[u64],
    job: u64,
) -> Result<u64, SpawnError> {
    spawn_src_exact(image, startup, handles, job)
}

/// Create a process from the ELF image in `len` bytes of `vmo` from `offset`, streamed segment by segment from the VMO (KLIM4): `spawn` for an image that is
/// not in memory. The image has no size of its own: the job's quota refuses what it cannot hold, where the segment's memory is made. A VMO that does not hold
/// the extent is `BadElf`. The handles are consumed as `spawn` consumes them.
pub fn spawn_from_vmo(
    vmo: u64,
    offset: u64,
    len: u64,
    startup: &[u8],
    handles: &[u64],
) -> Result<u64, SpawnError> {
    spawn_from_vmo_in(vmo, offset, len, startup, handles, 0)
}

/// [`spawn_from_vmo`] charged to `job` (a job handle with MANAGE; 0: the caller's own), as [`spawn_in`].
pub fn spawn_from_vmo_in(
    vmo: u64,
    offset: u64,
    len: u64,
    startup: &[u8],
    handles: &[u64],
    job: u64,
) -> Result<u64, SpawnError> {
    let (bytes, hs) = with_debug(startup, handles)?;
    spawn_from_vmo_exact(vmo, offset, len, &bytes, &hs, job)
}

/// [`spawn_from_vmo_in`] with exactly the startup message and handles given, as [`spawn_in_exact`].
pub fn spawn_from_vmo_exact(
    vmo: u64,
    offset: u64,
    len: u64,
    startup: &[u8],
    handles: &[u64],
    job: u64,
) -> Result<u64, SpawnError> {
    let Some(src) = VmoSource::new(vmo, offset, len) else {
        for &h in handles {
            sys::handle_close(h);
        }
        return Err(SpawnError::BadElf);
    };
    spawn_src_exact(&src, startup, handles, job)
}

/// `spawn_in_exact` for an image a [`Source`] holds: the one-shot loader (`svc::aload::spawn_sync`) over the system calls, which reads the image
/// synchronously: for a **trusted** image (the boot image, init's and the tests' starts). A client's image is [`Load`]'s.
fn spawn_src_exact<S: Source + ?Sized>(
    image: &S,
    startup: &[u8],
    handles: &[u64],
    job: u64,
) -> Result<u64, SpawnError> {
    aload::spawn_sync(&mut SysEnv::default(), image, startup, handles, job)
}

/// Give the new process (the full handle, before it is narrowed) a display name from the program's name in the startup message: the last path component
/// of `args[0]`. **A label only (NM1)**: a dump or `ps` prints it; nothing looks a process up by it. Errors are ignored (an unnamed process is valid).
fn label_process(proc: u64, startup: &[u8], handles: &[u64]) {
    let Ok(head) = proto::startup::Startup::decode_head(startup, handles.len()) else {
        return;
    };
    // (the first string is all that is wanted: inline it follows the head, and in a VMO it is at its start, one read of a length word and the name's
    // first 255 bytes, from the spawner's own VMO or the one it was sent: a label read that fails or is refused gives an unnamed process)
    let mut name = [0u8; 4 + 255];
    let first: &[u8] = match head.strings_handle {
        None => startup.get(head.head_len..).unwrap_or(&[]),
        Some(at) => {
            let Some(&h) = handles.get(at as usize) else {
                return;
            };
            let want = head.strings_len.min(name.len());
            if want < 4 {
                return;
            }
            if sys::vmo_read_all(h, 0, &mut name[..want]) != 0 {
                return;
            }
            &name[..want]
        }
    };
    if head.argc == 0 || first.len() < 4 {
        return;
    }
    let n = u32::from_le_bytes([first[0], first[1], first[2], first[3]]) as usize;
    let Some(arg0) = first.get(4..4 + n.min(first.len() - 4)) else {
        return;
    };
    // (a name cut short by the 255 bytes read is a label of its tail: the last component of what was read)
    let base = arg0.rsplit(|&b| b == b'/').next().unwrap_or(&[]);
    if let Ok(s) = core::str::from_utf8(base) {
        let _ = crate::name::set_fitted(proc, s);
    }
}

/// Map `parsed` (the ELF in `image`) and a stack into `proc`, which has not started, charged to `job` (0: the caller's own); returns the entry point and the initial
/// stack pointer to start it with. `rt::spawn` and the suite's hand-built children (which start theirs with their own arguments) share it.
pub fn map_image(
    proc: u64,
    parsed: &elf::Image,
    image: &[u8],
    job: u64,
) -> Result<(u64, u64), SpawnError> {
    map_image_src(proc, parsed, image, job)
}

/// [`map_image`] for an image a [`Source`] holds (a [`VmoSource`], or a slice): each segment's file bytes are copied from the source to the segment's VMO through
/// one buffer of 32 KiB (KLIM4), so nothing the size of the image is held in the spawner's heap. A static-PIE's relocations are applied **in place** in the
/// segment's VMO, which is mapped read-write into the spawner for the length of that and unmapped.
pub fn map_image_src<S: Source + ?Sized>(
    proc: u64,
    parsed: &elf::Image,
    image: &S,
    job: u64,
) -> Result<(u64, u64), SpawnError> {
    check_abi_src(image)?;
    aload::map_sync(&mut SysEnv::default(), proc, parsed, image, job)
}

/// A static-PIE segment's relocations applied in place (KLIM4): `vmo` (`pages` pages, the segment's bytes at `lead`) is mapped read-write into the caller, the
/// relocations of the segment are written into it, and it is unmapped again. The work is the segment's relocations (`Image::relocate` finds them by search).
fn relocate_in_place(
    parsed: &elf::Image,
    seg: &elf::Segment,
    vmo: u64,
    (pages, lead): (u64, u64),
    base: u64,
) -> Result<(), i32> {
    let me = sys::process_self();
    if me.status != 0 {
        return Err(me.status);
    }
    let me = me.a1 as u64;
    let m = sys::process_map_anywhere(me, vmo, 0, pages * 4096, PF_R | PF_W);
    if m.status != 0 {
        sys::handle_close(me);
        return Err(m.status);
    }
    let at = m.a1 as u64;
    // SAFETY: `[at, at + pages * 4096)` was just mapped read-write into this process from `vmo`, which holds the segment's `filesz` bytes from `lead`
    // (`parse` checked `lead + filesz` inside the segment's pages); nothing else maps the VMO, which no handle but ours names, until it is unmapped below.
    let bytes =
        unsafe { core::slice::from_raw_parts_mut((at + lead) as *mut u8, seg.filesz as usize) };
    parsed.relocate(seg, bytes, base);
    let gone = sys::process_unmap_range(me, at, pages * 4096).status;
    sys::handle_close(me);
    if gone != 0 {
        return Err(gone);
    }
    Ok(())
}

/// The loader's window on the kernel (`svc::aload::Env`): each call is the system call of its name. With a [`crate::pid::Gate`] the new process
/// is bound to the process server before it starts.
#[derive(Default)]
pub struct SysEnv {
    pub gate: Option<crate::pid::Gate>,
}

impl aload::Env for SysEnv {
    type Interpreter = VmoSource;
    fn interpreter(&mut self) -> Option<VmoSource> {
        interpreter().and_then(|i| VmoSource::new(i.vmo, i.offset, i.len))
    }
    fn interpreter_beside(&mut self, program: Origin) -> Result<Option<VmoSource>, i32> {
        let Some(i) = try_boot_entry(program.vmo, INTERPRETER_ENTRY)? else {
            return Ok(None);
        };
        Ok(VmoSource::new(i.vmo, i.offset, i.len))
    }
    fn program_view(&mut self, program: Origin, job: u64) -> Result<u64, i32> {
        program_view(program, job)
    }
    fn loader_service(&mut self, job: u64) -> Result<Option<u64>, i32> {
        match LOADER_SERVICE.load(Ordering::Acquire) {
            0 => Ok(None),
            ch => crate::ldsvc::clone_of(ch, job).map(Some),
        }
    }
    fn names_role(&mut self, startup: &[u8], handles: usize, role: LoaderRole) -> bool {
        proto::startup::Startup::decode_head(startup, handles)
            .is_ok_and(|h| h.handle_of(startup_role(role)).is_some())
    }
    fn with_role(
        &mut self,
        startup: &[u8],
        handles: &[u64],
        role: LoaderRole,
        h: u64,
    ) -> Result<(falloc::FVec<u8>, falloc::FVec<u64>), RoleFault> {
        use proto::startup::{with_required_role, RoleRefused};
        match with_required_role(startup, handles, startup_role(role), || Some(h)) {
            Ok((bytes, hs)) if hs.len() > handles.len() => Ok((bytes, hs)),
            // (a message that does not decode is given back as it was: there is nowhere in it to name the program)
            Ok(_) | Err(RoleRefused::NoRoom) => Err(RoleFault::NoRoom),
            Err(RoleRefused::NoMemory | RoleRefused::NoHandle) => Err(RoleFault::NoMemory),
        }
    }
    fn running_abi(&mut self) -> Option<(u32, u32)> {
        running_abi()
    }
    fn process_create(&mut self, job: u64) -> Result<u64, i32> {
        let p = sys::process_create_in(job);
        if p.status != 0 {
            Err(p.status)
        } else {
            Ok(p.a1 as u64)
        }
    }
    fn label(&mut self, proc: u64, startup: &[u8], handles: &[u64]) {
        label_process(proc, startup, handles);
    }
    fn reserve(&mut self, proc: u64, bytes: u64, job: u64) -> Result<u64, i32> {
        reserve(proc, bytes, job)
    }
    fn unmap_range(&mut self, proc: u64, addr: u64, bytes: u64) -> i32 {
        sys::process_unmap_range(proc, addr, bytes).status
    }
    fn vmo_create(&mut self, pages: u64, job: u64) -> Result<u64, i32> {
        let v = sys::vmo_create_in(pages, job);
        if v.status != 0 {
            Err(v.status)
        } else {
            Ok(v.a1 as u64)
        }
    }
    fn vmo_create_reserve(&mut self, pages: u64, job: u64) -> Result<u64, i32> {
        let v = sys::vmo_create_flags(pages, job, abi::vmo_flags::RESERVE);
        if v.status != 0 {
            Err(v.status)
        } else {
            Ok(v.a1 as u64)
        }
    }
    fn vmo_commit(&mut self, vmo: u64, offset: u64, len: u64) -> i32 {
        sys::vmo_commit(vmo, offset, len).status
    }
    fn vmo_write(&mut self, vmo: u64, at: u64, buf: &[u8]) -> i32 {
        sys::vmo_write(vmo, at, buf.as_ptr(), buf.len()).status
    }
    fn relocate(
        &mut self,
        vmo: u64,
        parsed: &elf::Image,
        seg: &elf::Segment,
        pages: u64,
        lead: u64,
        base: u64,
    ) -> i32 {
        relocate_in_place(parsed, seg, vmo, (pages, lead), base)
            .err()
            .unwrap_or(0)
    }
    fn map(&mut self, proc: u64, vmo: u64, addr: u64, len: u64, flags: u64) -> i32 {
        sys::process_map(proc, vmo, addr, 0, len, flags).status
    }
    fn map_image(
        &mut self,
        proc: u64,
        image: Backing,
        offset: u64,
        addr: u64,
        len: u64,
        exec: bool,
    ) -> i32 {
        // (a mapping's ceiling is its handle's rights: a handle narrowed to what the segment is, so that read-only data cannot be raised to execute)
        let mut rights = Rights::READ.0 | VmoRights::MAP.bits();
        // (MAY_WAIT: a File's pages can come from a server's or a client's pager, and it is the new process that waits for them, not this one,
        // which never touches the mapping)
        let mut flags = PF_R | abi::map_flags::MAY_WAIT;
        if exec {
            rights |= VmoRights::EXECUTE.bits();
            flags |= PF_X;
        }
        let d = sys::handle_duplicate(image.vmo, rights);
        if d.status != 0 {
            return d.status;
        }
        let h = d.a1 as u64;
        let m = sys::process_map(proc, h, addr, offset, len, flags).status;
        sys::handle_close(h);
        m
    }
    fn channel_create(&mut self) -> Result<(u64, u64), i32> {
        let c = sys::channel_create();
        if c.status != 0 {
            Err(c.status)
        } else {
            Ok((c.a1 as u64, c.a2 as u64))
        }
    }
    fn channel_write(&mut self, ch: u64, bytes: &[u8], handles: &[u64]) -> i32 {
        sys::channel_write(
            ch,
            bytes.as_ptr(),
            bytes.len(),
            handles.as_ptr(),
            handles.len(),
        )
        .status
    }
    fn process_start(&mut self, proc: u64, entry: u64, stack_top: u64, arg: u64) -> i32 {
        sys::process_start(proc, entry, stack_top, arg, 0).status
    }
    fn handle_replace(&mut self, h: u64, rights: u32) -> Result<u64, i32> {
        let r = sys::handle_replace(h, rights);
        if r.status != 0 {
            Err(r.status)
        } else {
            Ok(r.a1 as u64)
        }
    }
    fn process_kill(&mut self, proc: u64) {
        sys::process_kill(proc, -1);
    }
    fn close(&mut self, h: u64) {
        sys::handle_close(h);
    }
    fn before_start(&mut self, proc: u64) -> i32 {
        self.gate.as_mut().map_or(0, |g| g.pass(proc))
    }
    fn has_an_ender(&mut self, _proc: u64) -> bool {
        // (the process server, which holds the right to end what is bound to it and no right to start it)
        self.gate.is_some()
    }
}

/// Where the kernel would put `bytes` of address space in `proc`: map a RESERVE VMO ANYWHERE and note the address; the caller unmaps it (the reservation
/// stands until then). A RESERVE VMO is charged nothing until it is committed and this one never is (OD192: an ordinary VMO would be charged its whole size
/// to `job` for as long as the reservation stands). Only where nobody else maps between this and the mappings that follow: a process that has not started,
/// or the caller's own if each mapping that follows is a `REPLACE` of part of the reservation, which is still there (the dynamic loader, DL1, DL7).
pub fn reserve(proc: u64, bytes: u64, job: u64) -> Result<u64, i32> {
    let v = sys::vmo_create_flags(bytes / 4096, job, abi::vmo_flags::RESERVE);
    if v.status != 0 {
        return Err(v.status);
    }
    let vmo = v.a1 as u64;
    let m = sys::process_map_anywhere(proc, vmo, 0, bytes, PF_R);
    sys::handle_close(vmo);
    if m.status != 0 {
        return Err(m.status);
    }
    Ok(m.a1 as u64)
}

// ---- a load that can be resumed (AVR3) ----

/// What [`Load::advance`] says.
#[derive(Debug, PartialEq, Eq)]
pub enum LoadStep {
    /// The load goes on, waiting for the read request [`Load::handle`] names. `rebind`: that is a new request's handle (bind it under the same key); else the request is the same one and its binding is to be armed again (`Core::rearm_read`).
    Waiting { rebind: bool },
    /// The load is over: the started process's handle (narrowed to [`caller_rights`]), or the error. Everything the load made is released on an error.
    Done(Result<u64, SpawnError>),
}

/// A spawn from a **client's** image that holds no thread while it waits for the image: `spawn_from_vmo_exact` as a state machine over read requests
/// (`svc::aload::Machine` and [`crate::aread::Reader`]). The reads are the header and tables (a `Vec`), then each segment's bytes into the segment's VMO; between two
/// of them the machine does what the one-shot loader does between two reads of its source (make the VMOs, relocate, map, build the stack), none of which waits for
/// the image. The requests are charged to the `job` the program runs in.
///
/// The caller binds [`Load::handle`] under a key of its own (`Core::bind_load`), calls [`Load::advance`] when the key fires, and binds again when it says `rebind` (else arms the binding again).
/// **Dropping a `Load` cancels it**: the pending request is closed and what the load made (the process, the VMOs) is released, its handles closed. The one-shot
/// `spawn_*` functions, which read a trusted image, do not use it.
pub struct Load {
    machine: aload::Machine,
    reader: Option<crate::aread::Reader>,
    image: ImageRef,
    job: u64,
    env: SysEnv,
    /// The read in flight goes to a VMO (else a `Vec`).
    to_vmo: bool,
}

impl Load {
    /// Begin spawning the program in `image` (a VMO extent the caller keeps the handle to) with exactly `startup` and `handles` (no debug resource is added; the
    /// handles are consumed in every case, as [`spawn_exact`]'s), charged to `job` (a job handle with MANAGE; 0: the caller's own). The first read is made.
    /// An image that is a File without EXECUTE is refused with ACCESS_DENIED before anything is made.
    pub fn start(
        image: ImageRef,
        startup: &[u8],
        handles: &[u64],
        job: u64,
        gate: Option<crate::pid::Gate>,
    ) -> Result<Load, SpawnError> {
        let early = |e: SpawnError| {
            for &h in handles {
                sys::handle_close(h);
            }
            Err(e)
        };
        // (as `VmoSource::new`: the extent must be inside the VMO)
        let size = sys::bytes_held(image.vmo);
        if size.status != 0
            || image
                .offset
                .checked_add(image.len)
                .is_none_or(|e| e > size.a1 as u64)
        {
            return early(SpawnError::BadElf);
        }
        if may_not_run(image.vmo) {
            return early(SpawnError::Sys(abi::status::Status::AccessDenied.code()));
        }
        let (Ok(st), Ok(hs)) = (
            falloc::FVec::try_from_slice(startup),
            falloc::FVec::try_from_slice(handles),
        ) else {
            return early(SpawnError::Sys(abi::status::Status::NoMemory.code()));
        };
        let mut load = Load {
            // (DL4: what can be shared is mapped from the image's File, in the new process, and never read)
            machine: aload::Machine::new(image.len, job, st, hs)
                .backed(image_backing(image.vmo, image.offset))
                .program(Some(Origin {
                    vmo: image.vmo,
                    offset: image.offset,
                    len: image.len,
                })),
            reader: None,
            image,
            job,
            env: SysEnv { gate },
            to_vmo: false,
        };
        let first = load.machine.advance(&mut load.env, aload::Fed::Start);
        match load.apply(first) {
            None => Ok(load),
            Some(r) => r.map(|_| load),
        }
    }

    /// The handle of the read request the load waits for, to bind (READABLE, `ONESHOT`); `None` once the load is over.
    pub fn handle(&self) -> Option<u64> {
        self.reader.as_ref().and_then(crate::aread::Reader::handle)
    }

    /// The PID the program was bound with (0: it had no gate, or has not been bound).
    pub fn pid(&self) -> u32 {
        self.env.gate.as_ref().map_or(0, |g| g.pid)
    }

    /// Whether the load is waiting for a read.
    pub fn is_waiting(&self) -> bool {
        self.reader.is_some()
    }

    /// Called when the key the request is bound under fires: takes the read's result, and goes on to the next step (which may be the next read).
    pub fn advance(&mut self) -> LoadStep {
        let Some(reader) = self.reader.as_mut() else {
            return LoadStep::Done(Err(SpawnError::BadElf));
        };
        let a = reader.advance();
        let fed = match a.poll {
            core::task::Poll::Pending => return LoadStep::Waiting { rebind: a.rebind },
            core::task::Poll::Ready(Ok(())) if self.to_vmo => aload::Fed::Vmo,
            core::task::Poll::Ready(Ok(())) => match falloc::FVec::try_from_slice(&reader.take()) {
                Ok(bytes) => aload::Fed::Vec(bytes),
                Err(_) => aload::Fed::Sink(abi::status::Status::NoMemory.code()),
            },
            core::task::Poll::Ready(Err(c)) if reader.sink_failed() => aload::Fed::Sink(c),
            core::task::Poll::Ready(Err(c)) => aload::Fed::Failed(c),
        };
        self.reader = None;
        let step = self.machine.advance(&mut self.env, fed);
        match self.apply(step) {
            None => LoadStep::Waiting { rebind: true },
            Some(r) => LoadStep::Done(r),
        }
    }

    /// Act on the machine's step: start the read it wants (`None`), or the load is over (`Some`).
    fn apply(&mut self, step: aload::Step) -> Option<Result<u64, SpawnError>> {
        match step {
            aload::Step::Done(h) => Some(Ok(h)),
            aload::Step::Failed(e) => Some(Err(e)),
            aload::Step::Read(w) => {
                self.to_vmo = matches!(w.sink, aload::Sink::Vmo { .. });
                let sink = match w.sink {
                    aload::Sink::Vec => crate::aread::Sink::to_vec(w.len),
                    aload::Sink::Vmo { vmo, at } => Ok(crate::aread::Sink::ToVmo { vmo, at }),
                };
                // (DL1: a dynamic program's segments are its interpreter's, which this process holds)
                let from = match w.of {
                    aload::Of::Program => Some(self.image),
                    aload::Of::Interpreter => interpreter(),
                };
                let r = sink.and_then(|sink| {
                    let from = from.ok_or(abi::status::Status::BadState.code())?;
                    crate::aread::Reader::start(
                        from.vmo,
                        from.offset + w.offset,
                        w.len,
                        self.job,
                        sink,
                    )
                });
                match r {
                    Ok(reader) => {
                        self.reader = Some(reader);
                        None
                    }
                    Err(c) => {
                        // (a refusal of the request, or of the room for the bytes: the load ends, and releases what it made)
                        self.machine.abort(&mut self.env);
                        Some(Err(SpawnError::Sys(c)))
                    }
                }
            }
        }
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        // (the pending request is closed first (the cancel), then what the load made: the process and its VMOs)
        self.reader = None;
        self.machine.abort(&mut self.env);
    }
}

/// Where a program's image is: `len` bytes of `vmo` from `offset` (an entry of the boot image, say). Spawning from it streams the image from the VMO
/// (KLIM4): a service keeps the extent, and no copy of the image, for as long as it may start the program again. The VMO handle is the holder's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageRef {
    pub vmo: u64,
    pub offset: u64,
    pub len: u64,
}

impl ImageRef {
    /// [`spawn_from_vmo`] of this image.
    pub fn spawn(&self, startup: &[u8], handles: &[u64]) -> Result<u64, SpawnError> {
        spawn_from_vmo(self.vmo, self.offset, self.len, startup, handles)
    }

    /// [`spawn_from_vmo_in`] of this image.
    pub fn spawn_in(&self, startup: &[u8], handles: &[u64], job: u64) -> Result<u64, SpawnError> {
        spawn_from_vmo_in(self.vmo, self.offset, self.len, startup, handles, job)
    }

    /// [`ImageRef::spawn_in`] (the caller's debug resource handed on: a trusted service that a supervisor starts) of a process that is bound
    /// to the process server through `gate` before it starts.
    pub fn spawn_gated(
        &self,
        startup: &[u8],
        handles: &[u64],
        job: u64,
        gate: crate::pid::Gate,
    ) -> Result<u64, SpawnError> {
        let (bytes, hs) = with_debug(startup, handles)?;
        self.spawn_gated_exact(&bytes, &hs, job, gate)
    }

    /// [`ImageRef::spawn_gated`] with exactly the startup message and handles given, as [`spawn_in_exact`].
    pub fn spawn_gated_exact(
        &self,
        startup: &[u8],
        handles: &[u64],
        job: u64,
        gate: crate::pid::Gate,
    ) -> Result<u64, SpawnError> {
        let Some(src) = VmoSource::new(self.vmo, self.offset, self.len) else {
            for &h in handles {
                sys::handle_close(h);
            }
            return Err(SpawnError::BadElf);
        };
        let mut env = SysEnv { gate: Some(gate) };
        aload::spawn_sync(&mut env, &src, startup, handles, job)
    }

    /// [`spawn_from_vmo_exact`] of this image.
    pub fn spawn_exact(
        &self,
        startup: &[u8],
        handles: &[u64],
        job: u64,
    ) -> Result<u64, SpawnError> {
        spawn_from_vmo_exact(self.vmo, self.offset, self.len, startup, handles, job)
    }

    /// The whole extent in memory: for a file of data (a table, a manifest) that a service must read whole, never for a program.
    pub fn bytes(&self) -> Option<falloc::FVec<u8>> {
        read_bytes(self.vmo, self.offset, self.len)
    }
}

/// The boot image's entry `name`, from the VMO `bi` that holds the image: the table is read (its first 128 KiB, or the whole image if it is smaller) and
/// parsed, and the entry's extent is returned; nothing of the entry itself is read.
pub fn boot_entry(bi: u64, name: &[u8]) -> Option<ImageRef> {
    try_boot_entry(bi, name).ok().flatten()
}

/// [`boot_entry`] that says a refusal for room apart from an absence: `Err(NO_MEMORY)` if the table could not be held, `Ok(None)` if `bi` is no boot
/// image or has no such entry.
fn try_boot_entry(bi: u64, name: &[u8]) -> Result<Option<ImageRef>, i32> {
    let found = read_table(bi, |entries| {
        entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| (u64::from(e.offset), u64::from(e.size)))
    })?;
    Ok(found.and_then(|(_, at)| {
        at.map(|(offset, len)| ImageRef {
            vmo: bi,
            offset,
            len,
        })
    }))
}

/// The table of the boot image in the VMO `bi`: a prefix is read and parsed, and the prefix doubles while the table does not fit in it (the image has no cap
/// on its entries, KLIM4), up to the image's size. Nothing of the entries' bytes is read.
pub fn boot_entries(bi: u64) -> Option<BootTable> {
    let (table, ()) = read_table(bi, |_| ()).ok().flatten()?;
    Some(table)
}

/// The first prefix of a boot image that [`read_table`] reads (today's table is about 9 KiB).
const FIRST_TABLE_BYTES: u64 = 16 * 1024;

/// The table of `bi` and what `look` says of its entries, which are parsed once. `Ok(None)`: no boot image; `Err(NO_MEMORY)`: no room to look.
fn read_table<T>(
    bi: u64,
    look: impl Fn(&[proto::bootimg::Entry<'_>]) -> T,
) -> Result<Option<(BootTable, T)>, i32> {
    let no_room = abi::status::Status::NoMemory.code();
    // (a File tells its size by another call than a VMO's, and holds no boot image)
    let size = sys::vmo_size(bi);
    if size.status != 0 {
        return Ok(None);
    }
    let total = size.a1 as u64;
    let mut take = total.min(FIRST_TABLE_BYTES);
    loop {
        if take == 0 {
            return Ok(None);
        }
        let len = usize::try_from(take).map_err(|_| no_room)?;
        let mut prefix = falloc::FVec::try_with_capacity(len).map_err(|_| no_room)?;
        prefix.try_resize(len, 0).map_err(|_| no_room)?;
        // (in the pieces the kernel takes: one `vmo_read` is refused above `MAX_MSG_BYTES`)
        match sys::vmo_read_all(bi, 0, &mut prefix) {
            0 => {}
            st if st == no_room => return Err(no_room),
            _ => return Ok(None),
        }
        let looked = match proto::bootimg::parse_prefix(&prefix, total as usize) {
            Ok(entries) => Some(look(&entries)),
            Err(proto::bootimg::BootImageError::Truncated) if take < total => None,
            Err(proto::bootimg::BootImageError::NoMemory) => return Err(no_room),
            Err(_) => return Ok(None),
        };
        match looked {
            Some(found) => {
                let table = BootTable {
                    prefix,
                    total: total as usize,
                };
                return Ok(Some((table, found)));
            }
            None => take = take.saturating_mul(2).min(total),
        }
    }
}

/// The bytes of a boot image's table (a prefix of the image): its entries borrow them ([`BootTable::entries`]).
pub struct BootTable {
    prefix: falloc::FVec<u8>,
    total: usize,
}

impl BootTable {
    /// The entries of the table (checked when the table was read; `None` only if the heap refuses the list).
    pub fn entries(&self) -> Option<falloc::FVec<proto::bootimg::Entry<'_>>> {
        proto::bootimg::parse_prefix(&self.prefix, self.total).ok()
    }
}

/// Read `len` bytes at `offset` from a VMO into memory, in pieces: a table or a file of data that a program must hold whole (a boot image's table, a test
/// image a test changes). **Never a program image to spawn**: that is [`spawn_from_vmo`], which copies from the VMO to the segments and holds none of it.
/// `None` if the extent is outside the VMO or the memory for it cannot be had.
pub fn read_bytes(vmo: u64, offset: u64, len: u64) -> Option<falloc::FVec<u8>> {
    if len == 0 {
        return None;
    }
    let src = VmoSource::new(vmo, offset, len)?;
    let mut img = falloc::FVec::try_with_capacity(usize::try_from(len).ok()?).ok()?;
    img.try_resize(usize::try_from(len).ok()?, 0).ok()?;
    let mut at = 0usize;
    while at < img.len() {
        let n = (img.len() - at).min(COPY_PIECE);
        if !src.read(at as u64, img.get_mut(at..at + n)?) {
            return None;
        }
        at += n;
    }
    Some(img)
}
