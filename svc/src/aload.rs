//! Building a process from an ELF image, as a state machine that can be **resumed** (AVR3, OD416, S4-SPEC amendment of 2026-12-16 item 4): the pure half of
//! `rt::spawn`. `no_std`, `forbid(unsafe_code)`; everything the kernel is asked is asked through [`Env`], so that the host tests run it against a fake that
//! counts what is made and what is given back.
//!
//! Two drivers share one set of steps (what the one-shot loader does between two reads of the image):
//!
//! * [`spawn_sync`] and [`map_sync`] read the image synchronously from a [`Source`]: for a **trusted** image (the boot image, init's and the tests' starts).
//! * [`Machine`] never reads: after each step it says what it wants read (a [`Want`]: image offset, length, and a [`Sink`], a `Vec` or a VMO at an offset), and is
//!   called again when the read is done. The image's bytes arrive as read requests (`rt::aread`) complete, so a server that loads a **client's** image holds no thread
//!   for it: a read that waits for the client's pager is an event on the server's port. The reads, in order: the header and program headers (and, for a static-PIE,
//!   its dynamic section and relocation table, and the ABI note), each into a `Vec`; then, for each segment, its file bytes into the segment's VMO.
//!
//! **A dynamic program** (DL1: it names `libos.so` in `PT_INTERP`) is not loaded here. The spawner loads its own image of the interpreter in the program's
//! place, and gives it two more startup roles: the program (`ProgramImage`) and a channel of the loader service (`LoaderService`). Nothing of the program but its
//! headers and the name is read; the interpreter, a static-PIE, is loaded and its ABI note checked as any program's.
//!
//! The header, the program headers, the relocations and the note are checked by `kshared::elf` itself, over a **resident** copy of the pieces of the image read so
//! far ([`Resident`]): a read the parser makes of a piece not yet read is not an error but the next [`Want`], and the parse begins again when it arrives. So the
//! machine and the one-shot loader accept and refuse the same images with the same error, by the same code. A piece is read a window at a time, the window doubling
//! (16 KiB up to 1 MiB) as misses go on, so the parses a load makes are logarithmic in the image's tables, not one per window.

use abi::rights::{ProcessRights, Rights, VmoRights};
use abi::user::STACK_TOP;
use core::cell::Cell;
use falloc::FVec;
use kshared::elf::{self, Backing, Origin, Source};

/// The one interpreter a program may name: a bare name, which the spawner answers with its own image of it ([`Env::interpreter`]), never a path.
pub const INTERPRETER: &[u8] = b"libos.so";

/// The startup roles a spawner gives a dynamic program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoaderRole {
    ProgramImage,
    LoaderService,
}

/// Why a role could not be added to a startup message ([`Env::with_role`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleFault {
    /// The message does not decode, or has no room for one more role and handle.
    NoRoom,
    NoMemory,
}

/// Why a spawn failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnError {
    /// Not a loadable static ELF (or over the limits), or an image that could not be read.
    BadElf,
    TooBig,
    /// The program carries no ABI note, a malformed one, or one for another ABI than the running kernel's (AC1b, `abi::version`): refused before any
    /// process is made.
    AbiMismatch,
    /// A syscall failed (the kernel status).
    Sys(i32),
    /// The job holds as many processes as it may (`process_create_in` was refused `QUOTA`): a limit, the `EAGAIN` of `posix_spawn` and not an
    /// `ENOMEM` (QDEF1 follow-up; a page or kernel-bytes limit is `Sys(QUOTA)`, which C reads as `ENOMEM`, OD188).
    ProcessLimit,
}

const PF_R: u64 = 1;
const PF_W: u64 = 2;
const PF_X: u64 = 4;

/// What the loader asks of the kernel. Every call is one system call of `rt::sys` in the real environment; an `Err` or a non-zero return is the kernel's status.
pub trait Env {
    /// The spawner's image of the interpreter.
    type Interpreter: Source;
    /// The image of [`INTERPRETER`] this spawner loads for a dynamic program; `None`: it holds none.
    fn interpreter(&mut self) -> Option<Self::Interpreter>;
    /// [`INTERPRETER`] from the image `program` itself lies in, for a spawner that holds none (DL8: a boot image holds its own). Asked by
    /// [`spawn_sync`] alone, whose images are trusted; [`Load`]'s, a client's, are never a source of an interpreter. `Ok(None)`: the image has none, and
    /// the program is refused; `Err`: the kernel's status (there was no room to look).
    fn interpreter_beside(&mut self, _program: Origin) -> Result<Option<Self::Interpreter>, i32> {
        Ok(None)
    }
    /// A new handle, for the interpreter, holding `program` from its first byte: the handle the program is read through, narrowed, or a read-only view of
    /// the extent. Charged to `job` if it makes an object.
    fn program_view(&mut self, program: Origin, job: u64) -> Result<u64, i32>;
    /// A new channel of the loader service this spawner gives a program whose asker named none, charged to `job` (the program's); `None`: it has none.
    fn loader_service(&mut self, _job: u64) -> Result<Option<u64>, i32> {
        Ok(None)
    }
    /// Whether the startup message `startup`, which arrives with `handles` handles, names `role`.
    fn names_role(&mut self, startup: &[u8], handles: usize, role: LoaderRole) -> bool;
    /// `startup` and `handles` again with `role` naming `h`, which is added at the end. `h` is kept on an error.
    fn with_role(
        &mut self,
        startup: &[u8],
        handles: &[u64],
        role: LoaderRole,
        h: u64,
    ) -> Result<(FVec<u8>, FVec<u64>), RoleFault>;
    /// The ABI version of the running kernel `(major, minor)`, or `None` if it could not be had.
    fn running_abi(&mut self) -> Option<(u32, u32)>;
    /// `process_create_in(job)`: a process handle.
    fn process_create(&mut self, job: u64) -> Result<u64, i32>;
    /// The display name of the new process, from the program's name in the startup message (a label only; errors are ignored).
    fn label(&mut self, proc: u64, startup: &[u8], handles: &[u64]);
    /// Where the kernel would put `bytes` of address space in `proc` (a reservation, made and kept until [`Env::unmap_range`]).
    fn reserve(&mut self, proc: u64, bytes: u64, job: u64) -> Result<u64, i32>;
    fn unmap_range(&mut self, proc: u64, addr: u64, bytes: u64) -> i32;
    /// An ordinary VMO of `pages` pages charged to `job`.
    fn vmo_create(&mut self, pages: u64, job: u64) -> Result<u64, i32>;
    /// A RESERVE VMO of `pages` pages (charged nothing until committed).
    fn vmo_create_reserve(&mut self, pages: u64, job: u64) -> Result<u64, i32>;
    fn vmo_commit(&mut self, vmo: u64, offset: u64, len: u64) -> i32;
    fn vmo_write(&mut self, vmo: u64, at: u64, buf: &[u8]) -> i32;
    /// Apply the relocations of `seg` in place in `vmo` (`pages` pages, the segment's bytes at `lead`) for an image placed at `base`.
    fn relocate(
        &mut self,
        vmo: u64,
        parsed: &elf::Image,
        seg: &elf::Segment,
        pages: u64,
        lead: u64,
        base: u64,
    ) -> i32;
    /// `process_map` of `vmo` at `addr`, `len` bytes, with `flags` (`PF_*`, and `abi::map_flags` bits).
    fn map(&mut self, proc: u64, vmo: u64, addr: u64, len: u64, flags: u64) -> i32;
    /// Map `len` bytes of the image's own memory from `offset` of it into `proc` at `addr`, read-only or (`exec`) read and execute, with nothing that
    /// could ever make the mapping writable.
    fn map_image(
        &mut self,
        proc: u64,
        image: Backing,
        offset: u64,
        addr: u64,
        len: u64,
        exec: bool,
    ) -> i32;
    fn channel_create(&mut self) -> Result<(u64, u64), i32>;
    fn channel_write(&mut self, ch: u64, bytes: &[u8], handles: &[u64]) -> i32;
    fn process_start(&mut self, proc: u64, entry: u64, stack_top: u64, arg: u64) -> i32;
    /// `handle_replace`: `h` narrowed to `rights` (a process to [`caller_rights`], a segment's VMO to READ and MAP); `h` is kept on an error.
    fn handle_replace(&mut self, h: u64, rights: u32) -> Result<u64, i32>;
    fn process_kill(&mut self, proc: u64);
    fn close(&mut self, h: u64);
    /// The last thing before `proc` is given its startup message and started (SGN6: it is bound to the process server). A non-zero status
    /// refuses the start: everything made is released.
    fn before_start(&mut self, _proc: u64) -> i32 {
        0
    }
    /// Whether [`Env::before_start`] gave someone the power to end `proc`. Its start is then BAD_STATE only because they have (a signal to
    /// its PID, OD493; the process's teardown may still be under way, so there is nothing to look at yet): such a program was started, as far
    /// as its starter is told. It has ended, of that signal.
    fn has_an_ender(&mut self, _proc: u64) -> bool {
        false
    }
}

/// The rights a launcher gives its caller on a started process: wait, inspect, end, stop and continue it, and pass the handle on; not START,
/// MAP_INTO, THREADS, EXCEPTION or CLONE_FROM (the caller cannot map into the child, add threads to it or handle its faults).
pub fn caller_rights() -> u32 {
    Rights::WAIT.0
        | Rights::INSPECT.0
        | ProcessRights::KILL.bits()
        | ProcessRights::SUSPEND.bits()
        | Rights::DUPLICATE.0
        | Rights::TRANSFER.0
}

fn sys_err(status: i32) -> SpawnError {
    SpawnError::Sys(status)
}

fn close_all<E: Env>(env: &mut E, handles: &[u64]) {
    for &h in handles {
        env.close(h);
    }
}

// ---- the steps both drivers share ----

/// Where a placed image and its stack are (see [`place`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// The base of a static-PIE (0 for `ET_EXEC`).
    pub base: u64,
    pub stack_top: u64,
}

/// HD2: a static-PIE's base is where the kernel put a reservation of its span (made and given back at once: the child has not run, nothing else maps into it); its
/// stack is placed the same way, a guard page below and above. An `ET_EXEC` image and stack are where they were linked.
pub fn place<E: Env>(
    env: &mut E,
    proc: u64,
    parsed: &elf::Image,
    job: u64,
) -> Result<Placement, SpawnError> {
    use abi::user::STACK_RESERVE_PAGES;
    let mut at = Placement {
        base: 0,
        stack_top: STACK_TOP,
    };
    if parsed.pie {
        // (both reservations stay until both are made, so that the stack cannot be given the image's place; then both go)
        let b = env.reserve(proc, parsed.span, job).map_err(sys_err)?;
        let st = env.reserve(proc, (STACK_RESERVE_PAGES + 2) * 4096, job);
        let given = env.unmap_range(proc, b, parsed.span);
        let st = st.map_err(sys_err)?;
        if given != 0 || env.unmap_range(proc, st, (STACK_RESERVE_PAGES + 2) * 4096) != 0 {
            return Err(SpawnError::TooBig);
        }
        at.base = b;
        at.stack_top = st + 4096 + STACK_RESERVE_PAGES * 4096;
    }
    Ok(at)
}

/// The VMO for segment `seg` (its pages from `at`'s base): `(vmo, pages, lead)`.
pub fn make_segment<E: Env>(
    env: &mut E,
    seg: &elf::Segment,
    at: &Placement,
    job: u64,
) -> Result<(u64, u64, u64), SpawnError> {
    let (first, end) = seg.pages();
    let pages = (end + at.base / 4096) - (first + at.base / 4096);
    let vmo = env.vmo_create(pages, job).map_err(sys_err)?;
    Ok((vmo, pages, seg.vaddr % 4096))
}

/// The segment's VMO is full: apply a static-PIE's relocations in place, map it into `proc` with the segment's protection, and give up our handle (the mapping
/// keeps the memory alive). A segment that ends neither writable nor executable (RELRO among them) is mapped from the handle narrowed to READ and MAP, so that
/// nothing can make it writable (DL4). **The VMO handle is closed whatever the outcome.**
pub fn seal_segment<E: Env>(
    env: &mut E,
    proc: u64,
    parsed: &elf::Image,
    seg: &elf::Segment,
    at: &Placement,
    (vmo, pages, lead): (u64, u64, u64),
) -> Result<(), SpawnError> {
    if parsed.pie && parsed.relocs_in(seg) {
        let r = env.relocate(vmo, parsed, seg, pages, lead, at.base);
        if r != 0 {
            env.close(vmo);
            return Err(sys_err(r));
        }
    }
    let perms = parsed.mapped_perms(seg);
    let mut flags = PF_R;
    if perms.write {
        flags |= PF_W;
    }
    if perms.exec {
        flags |= PF_X;
    }
    let vmo = if perms.write || perms.exec {
        vmo
    } else {
        match env.handle_replace(vmo, Rights::READ.0 | VmoRights::MAP.bits()) {
            Ok(h) => h,
            Err(e) => {
                env.close(vmo);
                return Err(sys_err(e));
            }
        }
    };
    let first = seg.pages().0 + at.base / 4096;
    let m = env.map(proc, vmo, first * 4096, pages * 4096, flags);
    env.close(vmo);
    if m != 0 {
        return Err(sys_err(m));
    }
    Ok(())
}

/// KLIM4, OD407 (4): the main stack is a RESERVE VMO of 8 MiB, its top 64 pages committed now and the rest by the faults that grow it down.
pub fn make_stack<E: Env>(
    env: &mut E,
    proc: u64,
    at: &Placement,
    job: u64,
) -> Result<(), SpawnError> {
    use abi::user::{STACK_COMMIT_INITIAL, STACK_RESERVE_PAGES};
    let stack = env
        .vmo_create_reserve(STACK_RESERVE_PAGES, job)
        .map_err(sys_err)?;
    let c = env.vmo_commit(
        stack,
        (STACK_RESERVE_PAGES - STACK_COMMIT_INITIAL) * 4096,
        STACK_COMMIT_INITIAL * 4096,
    );
    if c != 0 {
        env.close(stack);
        return Err(sys_err(c));
    }
    let m = env.map(
        proc,
        stack,
        at.stack_top - STACK_RESERVE_PAGES * 4096,
        STACK_RESERVE_PAGES * 4096,
        PF_R | PF_W | abi::map_flags::GROWSDOWN,
    );
    env.close(stack);
    if m != 0 {
        return Err(sys_err(m));
    }
    Ok(())
}

/// The startup message goes in before the child runs, then our end is closed (the message stays readable, and the child cannot park budget on a channel we still
/// hold); then the child starts. `moved` says whether the handles went into the message.
pub fn start_process<E: Env>(
    env: &mut E,
    proc: u64,
    (entry, stack_top): (u64, u64),
    startup: &[u8],
    handles: &[u64],
    moved: &mut bool,
) -> Result<(), SpawnError> {
    let gate = env.before_start(proc);
    if gate != 0 {
        return Err(sys_err(gate));
    }
    let (mine, theirs) = env.channel_create().map_err(sys_err)?;
    let w = env.channel_write(mine, startup, handles);
    env.close(mine);
    *moved = w == 0;
    if w != 0 {
        env.close(theirs);
        return Err(sys_err(w));
    }
    let started = env.process_start(proc, entry, stack_top, theirs);
    if started != 0 {
        env.close(theirs);
        if started == abi::status::Status::BadState.code() && env.has_an_ender(proc) {
            return Ok(());
        }
        return Err(sys_err(started));
    }
    Ok(())
}

/// The handle to give back: `proc` narrowed to [`caller_rights`]. If that fails the child is already running: it is ended rather than left with no owner.
pub fn narrow<E: Env>(env: &mut E, proc: u64) -> Result<u64, SpawnError> {
    match env.handle_replace(proc, caller_rights()) {
        Ok(h) => Ok(h),
        Err(e) => {
            env.process_kill(proc);
            env.close(proc);
            Err(sys_err(e))
        }
    }
}

fn create_process<E: Env>(
    env: &mut E,
    job: u64,
    startup: &[u8],
    handles: &[u64],
) -> Result<u64, SpawnError> {
    match env.process_create(job) {
        Ok(p) => {
            env.label(p, startup, handles);
            Ok(p)
        }
        Err(s) if s == abi::status::Status::Quota.code() => Err(SpawnError::ProcessLimit),
        Err(s) => Err(sys_err(s)),
    }
}

/// The refusal of an image the parser could not read: a shortage of memory is a shortage (`Sys(NoMemory)`), not a bad image.
fn elf_refusal(e: elf::ElfError) -> SpawnError {
    match e {
        elf::ElfError::NoMemory => SpawnError::Sys(abi::status::Status::NoMemory.code()),
        _ => SpawnError::BadElf,
    }
}

/// Whether the ABI note `note` fits the running kernel `running`: `AbiMismatch` if it does not (or there is none), and a shortage of memory in the
/// reading of it is `Sys(NoMemory)`, never a mismatch.
fn abi_ok(
    note: Result<(u32, u32), elf::NoteError>,
    running: Option<(u32, u32)>,
) -> Result<(), SpawnError> {
    match (note, running) {
        (Err(elf::NoteError::NoMemory), _) => {
            Err(SpawnError::Sys(abi::status::Status::NoMemory.code()))
        }
        (Ok(built), Some(run)) if abi::version::compatible(built, run) => Ok(()),
        _ => Err(SpawnError::AbiMismatch),
    }
}

// ---- a dynamic program (DL1) ----

/// A message and its handles.
type Message = (FVec<u8>, FVec<u64>);

/// Add `role` naming `h` to `to`; `h` is closed if it cannot be.
fn add_role<E: Env>(
    env: &mut E,
    to: &Message,
    role: LoaderRole,
    h: u64,
) -> Result<Message, SpawnError> {
    match env.with_role(&to.0, &to.1, role, h) {
        Ok(m) => Ok(m),
        Err(e) => {
            env.close(h);
            Err(match e {
                RoleFault::NoRoom => SpawnError::TooBig,
                RoleFault::NoMemory => sys_err(abi::status::Status::NoMemory.code()),
            })
        }
    }
}

/// The message the interpreter of the dynamic program `program` is started with: the asker's `startup` and `handles`, then [`LoaderRole::ProgramImage`]
/// (the spawner's alone to give: a message that names it already is `BadElf`) and [`LoaderRole::LoaderService`] (the asker's if it named one, else the
/// spawner's service if it has one). On an error everything made here is closed and the asker's handles are left as they were, the caller's to close.
fn dynamic_startup<E: Env>(
    env: &mut E,
    program: Origin,
    startup: &[u8],
    handles: &[u64],
    job: u64,
) -> Result<Message, SpawnError> {
    if env.names_role(startup, handles.len(), LoaderRole::ProgramImage) {
        return Err(SpawnError::BadElf);
    }
    let no_memory = || sys_err(abi::status::Status::NoMemory.code());
    let given: Message = (
        FVec::try_from_slice(startup).map_err(|_| no_memory())?,
        FVec::try_from_slice(handles).map_err(|_| no_memory())?,
    );
    let view = env.program_view(program, job).map_err(sys_err)?;
    let with_view = add_role(env, &given, LoaderRole::ProgramImage, view)?;
    if env.names_role(startup, handles.len(), LoaderRole::LoaderService) {
        return Ok(with_view);
    }
    let service = match env.loader_service(job) {
        Ok(Some(h)) => h,
        Ok(None) => return Ok(with_view),
        Err(s) => {
            env.close(view);
            return Err(sys_err(s));
        }
    };
    add_role(env, &with_view, LoaderRole::LoaderService, service).inspect_err(|_| env.close(view))
}

// ---- the one-shot driver, for a trusted image ----

/// The bytes a copy of an image's segment from its source to the segment's VMO moves at a time (KLIM4).
pub const COPY_PIECE: usize = 32 * 1024;

/// The `seg.filesz` file bytes of `seg` from the source into `vmo` at `lead`, through `piece`.
fn copy_segment<E: Env, S: Source + ?Sized>(
    env: &mut E,
    image: &S,
    seg: &elf::Segment,
    (vmo, lead): (u64, u64),
    piece: &mut [u8],
) -> Result<(), SpawnError> {
    let mut done = 0u64;
    while done < seg.filesz {
        let n = (seg.filesz - done).min(piece.len() as u64) as usize;
        let Some(buf) = piece.get_mut(..n) else {
            return Err(SpawnError::BadElf);
        };
        if !image.read(seg.offset + done, buf) {
            return Err(SpawnError::BadElf);
        }
        let w = env.vmo_write(vmo, lead + done, buf);
        if w != 0 {
            return Err(sys_err(w));
        }
        done += n as u64;
    }
    Ok(())
}

/// DL4: where in `image`'s memory the pages of `seg` are, if they can be mapped from it as they are and so be one copy for every process that runs
/// the program; `None`: the segment is copied. Only text and plain read-only data: nothing writable (RELRO and data are), nothing relocated, nothing
/// the loader would have to zero. `len` is the image's length: the mapping is whole pages, and every byte of them must be this image's (what follows the
/// segment in its last page is then the file's own next bytes, never another file's).
pub fn shared_at(parsed: &elf::Image, seg: &elf::Segment, image: Backing, len: u64) -> Option<u64> {
    if seg.perms.write || parsed.relocs_in(seg) || seg.memsz != seg.filesz || seg.filesz == 0 {
        return None;
    }
    if (seg.perms.exec && !image.exec) || !image.at.is_multiple_of(4096) {
        return None;
    }
    let end = seg.offset.checked_add(seg.filesz)?;
    if end.checked_next_multiple_of(4096)? > len {
        return None;
    }
    // (the parser checked that `vaddr` and `offset` agree within a page)
    image.at.checked_add(seg.offset - seg.offset % 4096)
}

/// The memory of `backing` a load of `parsed` (the `len`-byte image) may map from: `None` for an image to copy whole. A held file
/// ([`Backing::held`]) keeps its bytes only while its text is mapped from it, so nothing of one is mapped whose text is not, all of it.
pub fn usable(parsed: &elf::Image, backing: Option<Backing>, len: u64) -> Option<Backing> {
    let b = backing?;
    if b.held {
        let mut text = parsed.segments.iter().filter(|s| s.perms.exec).peekable();
        text.peek()?;
        if !text.all(|s| shared_at(parsed, s, b, len).is_some()) {
            return None;
        }
    }
    Some(b)
}

/// What a load does with one segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentPlan {
    /// Mapped from the image's memory at this offset of it, one copy for every process that runs the program; `None`: copied into ordinary memory of
    /// the process's job (and relocated there).
    pub from: Option<u64>,
    /// Whether it ends writable: what does not, and is not executable (RELRO among it), is mapped from a handle that cannot write.
    pub write: bool,
    pub exec: bool,
}

/// DL4 item 3: the plan of `seg`, for a load that may map from `backing` ([`usable`]'s answer).
pub fn segment_plan(
    parsed: &elf::Image,
    seg: &elf::Segment,
    backing: Option<Backing>,
    len: u64,
) -> SegmentPlan {
    // (the parser refuses an image with a relocation outside a writable segment, RELRO being in one: `-z text`, DL2)
    debug_assert!(seg.perms.write || !parsed.relocs_in(seg));
    let perms = parsed.mapped_perms(seg);
    SegmentPlan {
        from: backing.and_then(|b| shared_at(parsed, seg, b, len)),
        write: perms.write,
        exec: perms.exec,
    }
}

/// Map `seg` into `proc` from the image's memory, if the plan says so; `false`: it is to be copied.
fn share_segment<E: Env>(
    env: &mut E,
    proc: u64,
    parsed: &elf::Image,
    seg: &elf::Segment,
    (backing, len): (Option<Backing>, u64),
    at: &Placement,
) -> Result<bool, SpawnError> {
    let plan = segment_plan(parsed, seg, backing, len);
    let (Some(b), Some(offset)) = (backing, plan.from) else {
        return Ok(false);
    };
    let (first, end) = seg.pages();
    let addr = (first + at.base / 4096) * 4096;
    let m = env.map_image(proc, b, offset, addr, (end - first) * 4096, plan.exec);
    if m != 0 {
        return Err(sys_err(m));
    }
    Ok(true)
}

/// Map `parsed` (the ELF in `image`) and a stack into `proc`, which has not started, charged to `job`; returns the entry point and the initial stack pointer to start
/// it with. A segment [`segment_plan`] says to share is mapped from the image's own memory (DL4); each other one's file bytes are copied from the source to the
/// segment's VMO through one buffer of 32 KiB (KLIM4), so nothing the size of the image is held.
pub fn map_sync<E: Env, S: Source + ?Sized>(
    env: &mut E,
    proc: u64,
    parsed: &elf::Image,
    image: &S,
    job: u64,
) -> Result<(u64, u64), SpawnError> {
    let at = place(env, proc, parsed, job)?;
    let mut piece: FVec<u8> = FVec::new();
    if piece.try_reserve_exact(COPY_PIECE).is_err() || piece.try_resize(COPY_PIECE, 0).is_err() {
        return Err(sys_err(abi::status::Status::NoMemory.code()));
    }
    let backing = usable(parsed, image.backing(), image.len());
    for seg in &parsed.segments {
        if share_segment(env, proc, parsed, seg, (backing, image.len()), &at)? {
            continue;
        }
        let (vmo, pages, lead) = make_segment(env, seg, &at, job)?;
        if let Err(e) = copy_segment(env, image, seg, (vmo, lead), &mut piece) {
            env.close(vmo);
            return Err(e);
        }
        seal_segment(env, proc, parsed, seg, &at, (vmo, pages, lead))?;
    }
    make_stack(env, proc, &at, job)?;
    Ok((at.base + parsed.entry, at.stack_top))
}

/// Create a process from the ELF image `image` holds and start it with `startup` and `handles` (which move into the child's message): **the handles are consumed in
/// every case**. On failure everything created here is released. Returns the process handle narrowed to [`caller_rights`]. A dynamic program is started as
/// its interpreter ([`dynamic_startup`]); it must be held by a handle ([`Source::origin`]).
pub fn spawn_sync<E: Env, S: Source + ?Sized>(
    env: &mut E,
    image: &S,
    startup: &[u8],
    handles: &[u64],
    job: u64,
) -> Result<u64, SpawnError> {
    let early = |env: &mut E, e: SpawnError| {
        close_all(env, handles);
        Err(e)
    };
    match elf::interpreter_source(image, INTERPRETER) {
        Ok(elf::Interpreter::Static) => spawn_static(env, image, startup, handles, job),
        Ok(elf::Interpreter::Named) => {
            let Some(program) = image.origin() else {
                return early(env, SpawnError::BadElf);
            };
            let found = match env.interpreter() {
                Some(held) => Ok(Some(held)),
                None => env.interpreter_beside(program),
            };
            let interpreter = match found {
                Ok(Some(i)) => i,
                Ok(None) => return early(env, SpawnError::BadElf),
                Err(st) => return early(env, SpawnError::Sys(st)),
            };
            match dynamic_startup(env, program, startup, handles, job) {
                Ok((st, hs)) => spawn_static(env, &interpreter, &st, &hs, job),
                Err(e) => early(env, e),
            }
        }
        Ok(elf::Interpreter::Other) => early(env, SpawnError::BadElf),
        Err(e) => early(env, elf_refusal(e)),
    }
}

/// [`spawn_sync`] of an image with no interpreter.
fn spawn_static<E: Env, S: Source + ?Sized>(
    env: &mut E,
    image: &S,
    startup: &[u8],
    handles: &[u64],
    job: u64,
) -> Result<u64, SpawnError> {
    let early = |env: &mut E, e: SpawnError| {
        close_all(env, handles);
        Err(e)
    };
    let parsed = match elf::parse_source(image) {
        Ok(p) => p,
        Err(e) => return early(env, elf_refusal(e)),
    };
    // (AC1b: before any process, VMO or mapping is made, so a refusal leaves nothing behind)
    let running = env.running_abi();
    if let Err(e) = abi_ok(elf::abi_note_source(image), running) {
        return early(env, e);
    }
    let proc = match create_process(env, job, startup, handles) {
        Ok(p) => p,
        Err(e) => return early(env, e),
    };
    let mut moved = false;
    let built = map_sync(env, proc, &parsed, image, job).and_then(|entry_stack| {
        start_process(env, proc, entry_stack, startup, handles, &mut moved)
    });
    match built {
        Ok(()) => narrow(env, proc),
        Err(e) => {
            // Killed, not only closed: a process server may hold a handle by now (SGN6: `before_start`), so ours need not be the last.
            env.process_kill(proc);
            env.close(proc);
            if !moved {
                close_all(env, handles);
            }
            Err(e)
        }
    }
}

// ---- the resident pieces of an image ----

/// The pieces of an image read so far, as a [`Source`] for the parser: a read of bytes that are not all resident is refused **and noted** ([`Resident::take_missing`]),
/// so the caller knows the refusal was a piece it has yet to read, not a fault of the image.
pub struct Resident {
    len: u64,
    /// `(start, bytes)`, sorted by start, disjoint.
    chunks: FVec<(u64, FVec<u8>)>,
    missing: Cell<Option<u64>>,
}

impl Resident {
    pub fn new(len: u64) -> Resident {
        Resident {
            len,
            chunks: FVec::new(),
            missing: Cell::new(None),
        }
    }

    /// Take (and clear) the first byte a read found missing since the last call.
    pub fn take_missing(&self) -> Option<u64> {
        self.missing.take()
    }

    /// Where the resident chunk after `at` starts (the image's end if none): a read from `at` must stop there, so that the chunks stay disjoint.
    fn gap_end(&self, at: u64) -> u64 {
        let i = self.chunks.partition_point(|(s, _)| *s <= at);
        self.chunks.get(i).map_or(self.len, |(s, _)| *s)
    }

    /// Hold `bytes` read from `offset` (inside a gap: see [`Resident::gap_end`]). `false` if the room for it cannot be had.
    fn insert(&mut self, offset: u64, bytes: FVec<u8>) -> bool {
        let i = self.chunks.partition_point(|(s, _)| *s < offset);
        self.chunks.try_insert(i, (offset, bytes)).is_ok()
    }
}

impl Source for Resident {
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
        let mut at = offset;
        while at < end {
            // the chunk holding `at`: the last one that starts at or before it
            let i = self.chunks.partition_point(|(s, _)| *s <= at);
            let held = i
                .checked_sub(1)
                .and_then(|i| self.chunks.get(i))
                .and_then(|(start, c)| {
                    let skip = usize::try_from(at - start).ok()?;
                    c.get(skip..).filter(|b| !b.is_empty())
                });
            let Some(bytes) = held else {
                if self.missing.get().is_none() {
                    self.missing.set(Some(at));
                }
                return false;
            };
            let n = bytes.len().min((end - at) as usize);
            let to = (at - offset) as usize;
            let (Some(dst), Some(src)) = (buf.get_mut(to..to + n), bytes.get(..n)) else {
                return false;
            };
            dst.copy_from_slice(src);
            at += n as u64;
        }
        true
    }
}

// ---- the resumable driver ----

/// Where a read's bytes go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sink {
    /// A `Vec`, handed back with [`Fed::Vec`].
    Vec,
    /// The VMO `vmo` (the segment's, made by the machine) at offset `at`; the driver writes it and says [`Fed::Vmo`].
    Vmo { vmo: u64, at: u64 },
}

/// Which image a read is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Of {
    /// The program asked for.
    Program,
    /// [`Env::interpreter`]'s, in the program's place (DL1).
    Interpreter,
}

/// A read the machine asks for: `len` bytes of the image `of` from `offset` (image coordinates: the driver adds where the image starts in its VMO).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Want {
    pub of: Of,
    pub offset: u64,
    pub len: u64,
    pub sink: Sink,
}

/// What the machine says after a step.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Do this read, then call [`Machine::advance`] with what came of it.
    Read(Want),
    /// The process is started: its handle, narrowed to [`caller_rights`].
    Done(u64),
    /// The load failed; everything it made is released and its handles are closed. No further call does anything.
    Failed(SpawnError),
}

/// What came of the last [`Want`].
#[derive(Debug)]
pub enum Fed {
    /// The first call.
    Start,
    /// The bytes of a [`Sink::Vec`] read.
    Vec(FVec<u8>),
    /// A [`Sink::Vmo`] read is in the VMO.
    Vmo,
    /// The read failed with this status (a pager that failed or died, a VMO that shrank, a refusal of room): the image could not be read, as a [`Source`]'s `false`.
    Failed(i32),
    /// The read was complete but the write of its bytes to the segment's VMO failed with this status.
    Sink(i32),
}

/// The most bytes of an image the machine holds while it parses (the header, the tables, the notes read so far): a larger header region is `TooBig`. The one-shot
/// loader holds a window of 4 KiB and walks any size, but each parse here begins again over what is held, and a hostile image (a note segment or a relocation table the
/// size of the VMO) must not make the server hold and re-walk memory the size of the image. 8 MiB holds 350,000 relocations.
pub const MAX_RESIDENT: u64 = 8 << 20;

const WINDOW_FIRST: u64 = 16 * 1024;
const WINDOW_SHIFT_MAX: u32 = 6;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Reading the pieces the parser asks for.
    Parse,
    /// A segment's bytes are being read into `cur`.
    Segment,
    Finished,
}

/// A spawn that waits for the image's bytes between steps.
pub struct Machine {
    phase: Phase,
    job: u64,
    startup: FVec<u8>,
    /// The handles that move into the child's message (ours until `moved`).
    handles: FVec<u64>,
    moved: bool,
    resident: Resident,
    held: u64,
    misses: u32,
    /// Asked for last: the `Vec` read's offset and length.
    asked: Option<(u64, u64)>,
    parsed: Option<elf::Image>,
    /// The handle the program is held by (DL1: what its interpreter is given).
    program: Option<Origin>,
    /// The image being loaded: the program, or its interpreter once the program has named one.
    of: Of,
    /// What the image may be mapped from ([`Machine::backed`]; [`usable`]'s answer once the image is parsed), and the image's length.
    backing: Option<Backing>,
    len: u64,
    proc: u64,
    at: Placement,
    /// The next segment to make, and the one being filled: `(vmo, pages, lead)`.
    next: usize,
    cur: Option<(u64, u64, u64)>,
}

impl Machine {
    /// A spawn of the `len`-byte image with `startup` and `handles` (owned: they are consumed in every case).
    pub fn new(len: u64, job: u64, startup: FVec<u8>, handles: FVec<u64>) -> Machine {
        Machine {
            phase: Phase::Parse,
            job,
            startup,
            handles,
            moved: false,
            resident: Resident::new(len),
            held: 0,
            misses: 0,
            asked: None,
            parsed: None,
            program: None,
            of: Of::Program,
            backing: None,
            len,
            proc: 0,
            at: Placement {
                base: 0,
                stack_top: STACK_TOP,
            },
            next: 0,
            cur: None,
        }
    }

    /// The handle the program is held by. A dynamic program without one is `BadElf`.
    pub fn program(mut self, program: Option<Origin>) -> Machine {
        self.program = program;
        self
    }

    /// The load of an image that `backing` may be mapped from (DL4): what [`segment_plan`] says to share is mapped from it and never read.
    pub fn backed(mut self, backing: Option<Backing>) -> Machine {
        self.backing = backing;
        self
    }

    /// Whether the load has ended (done, failed or aborted).
    pub fn finished(&self) -> bool {
        self.phase == Phase::Finished
    }

    /// End a load that is not done (the client went): what the machine made is released and the handles it owns are closed.
    pub fn abort<E: Env>(&mut self, env: &mut E) {
        if self.phase == Phase::Finished {
            return;
        }
        self.phase = Phase::Finished;
        if let Some((vmo, _, _)) = self.cur.take() {
            env.close(vmo);
        }
        if self.proc != 0 {
            // (killed, not only closed: a process server may hold a handle by now, SGN6)
            env.process_kill(self.proc);
            env.close(core::mem::take(&mut self.proc));
        }
        if !self.moved {
            let hs = core::mem::take(&mut self.handles);
            close_all(env, &hs);
        }
        self.parsed = None;
        self.resident = Resident::new(0);
    }

    fn fail<E: Env>(&mut self, env: &mut E, e: SpawnError) -> Step {
        self.abort(env);
        Step::Failed(e)
    }

    /// Go on: `fed` says what came of the read asked for last ([`Fed::Start`] the first time).
    pub fn advance<E: Env>(&mut self, env: &mut E, fed: Fed) -> Step {
        let phase = self.phase;
        match (phase, fed) {
            (Phase::Finished, _) => Step::Failed(SpawnError::BadElf),
            (_, Fed::Failed(_)) => self.fail(env, SpawnError::BadElf),
            (_, Fed::Sink(status)) => self.fail(env, sys_err(status)),
            (Phase::Parse, Fed::Start) if self.asked.is_none() => self.parse(env),
            (Phase::Parse, Fed::Vec(bytes)) => {
                let Some((at, want)) = self.asked.take() else {
                    return self.fail(env, SpawnError::BadElf);
                };
                // (a read that gave other than what was asked for would make no progress, or a hole)
                if bytes.len() as u64 != want || bytes.is_empty() {
                    return self.fail(env, SpawnError::BadElf);
                }
                let n = bytes.len() as u64;
                if !self.resident.insert(at, bytes) {
                    return self.fail(env, sys_err(abi::status::Status::NoMemory.code()));
                }
                self.held += n;
                self.parse(env)
            }
            (Phase::Segment, Fed::Vmo) => self.after_segment(env),
            _ => self.fail(env, SpawnError::BadElf),
        }
    }

    /// The window to read at the next miss: 16 KiB, doubling to 1 MiB.
    fn window(&mut self) -> u64 {
        let w = WINDOW_FIRST << self.misses.min(WINDOW_SHIFT_MAX);
        self.misses = self.misses.saturating_add(1);
        w
    }

    fn want_vec<E: Env>(&mut self, env: &mut E, at: u64) -> Step {
        let len = self
            .window()
            .min(self.resident.gap_end(at).saturating_sub(at));
        if self.held.saturating_add(len) > MAX_RESIDENT {
            return self.fail(env, SpawnError::TooBig);
        }
        self.asked = Some((at, len));
        Step::Read(Want {
            of: self.of,
            offset: at,
            len,
            sink: Sink::Vec,
        })
    }

    /// The program names an interpreter: from here the load is the spawner's image of it, started with the message [`dynamic_startup`] makes.
    fn interpret<E: Env>(&mut self, env: &mut E) -> Step {
        let (Some(interpreter), Some(program)) = (env.interpreter(), self.program) else {
            return self.fail(env, SpawnError::BadElf);
        };
        match dynamic_startup(env, program, &self.startup, &self.handles, self.job) {
            Ok((startup, handles)) => (self.startup, self.handles) = (startup, handles),
            Err(e) => return self.fail(env, e),
        }
        self.of = Of::Interpreter;
        self.len = interpreter.len();
        self.backing = interpreter.backing();
        self.resident = Resident::new(self.len);
        self.held = 0;
        self.misses = 0;
        self.parse(env)
    }

    /// Parse and check what is resident; a piece missing is the next read.
    fn parse<E: Env>(&mut self, env: &mut E) -> Step {
        self.resident.take_missing();
        if self.of == Of::Program {
            let named = elf::interpreter_source(&self.resident, INTERPRETER);
            if let Some(at) = self.resident.take_missing() {
                return self.want_vec(env, at);
            }
            match named {
                Ok(elf::Interpreter::Static) => {}
                Ok(elf::Interpreter::Named) => return self.interpret(env),
                Ok(elf::Interpreter::Other) => return self.fail(env, SpawnError::BadElf),
                Err(e) => return self.fail(env, elf_refusal(e)),
            }
        }
        let parsed = elf::parse_source(&self.resident);
        if let Some(at) = self.resident.take_missing() {
            return self.want_vec(env, at);
        }
        let parsed = match parsed {
            Ok(p) => p,
            Err(e) => return self.fail(env, elf_refusal(e)),
        };
        let note = elf::abi_note_source(&self.resident);
        if let Some(at) = self.resident.take_missing() {
            return self.want_vec(env, at);
        }
        let running = env.running_abi();
        if let Err(e) = abi_ok(note, running) {
            return self.fail(env, e);
        }
        // (the header, the tables and the note are checked: nothing of them is kept)
        self.resident = Resident::new(0);
        self.held = 0;
        let proc = match create_process(env, self.job, &self.startup, &self.handles) {
            Ok(p) => p,
            Err(e) => return self.fail(env, e),
        };
        self.proc = proc;
        match place(env, proc, &parsed, self.job) {
            Ok(at) => self.at = at,
            Err(e) => return self.fail(env, e),
        }
        self.backing = usable(&parsed, self.backing, self.len);
        self.parsed = Some(parsed);
        self.segments(env)
    }

    /// Make the VMOs of the segments, up to the next that has bytes to read: its read is the step; every segment is made, the process is started.
    fn segments<E: Env>(&mut self, env: &mut E) -> Step {
        loop {
            let seg = self
                .parsed
                .as_ref()
                .and_then(|p| p.segments.get(self.next))
                .copied();
            let Some(seg) = seg else {
                return self.finish(env);
            };
            let shared = match self.parsed.as_ref() {
                Some(p) => {
                    let from = (self.backing, self.len);
                    share_segment(env, self.proc, p, &seg, from, &self.at)
                }
                None => Err(SpawnError::BadElf),
            };
            match shared {
                Ok(true) => {
                    self.next += 1;
                    continue;
                }
                Ok(false) => {}
                Err(e) => return self.fail(env, e),
            }
            let (vmo, pages, lead) = match make_segment(env, &seg, &self.at, self.job) {
                Ok(m) => m,
                Err(e) => return self.fail(env, e),
            };
            self.cur = Some((vmo, pages, lead));
            if seg.filesz > 0 {
                self.phase = Phase::Segment;
                return Step::Read(Want {
                    of: self.of,
                    offset: seg.offset,
                    len: seg.filesz,
                    sink: Sink::Vmo { vmo, at: lead },
                });
            }
            if let Err(e) = self.seal(env) {
                return self.fail(env, e);
            }
        }
    }

    /// The current segment's VMO is full (or has nothing to be filled with): relocate, map, and count it done.
    fn seal<E: Env>(&mut self, env: &mut E) -> Result<(), SpawnError> {
        let (Some(cur), Some(parsed)) = (self.cur.take(), self.parsed.as_ref()) else {
            return Err(SpawnError::BadElf);
        };
        let Some(seg) = parsed.segments.get(self.next).copied() else {
            env.close(cur.0);
            return Err(SpawnError::BadElf);
        };
        self.next += 1;
        seal_segment(env, self.proc, parsed, &seg, &self.at, cur)
    }

    fn after_segment<E: Env>(&mut self, env: &mut E) -> Step {
        self.phase = Phase::Parse;
        if let Err(e) = self.seal(env) {
            return self.fail(env, e);
        }
        self.segments(env)
    }

    /// Every segment is mapped: the stack, the startup message, the start.
    fn finish<E: Env>(&mut self, env: &mut E) -> Step {
        let Some(entry) = self.parsed.as_ref().map(|p| self.at.base + p.entry) else {
            return self.fail(env, SpawnError::BadElf);
        };
        let proc = self.proc;
        let r = make_stack(env, proc, &self.at, self.job).and_then(|()| {
            let mut moved = false;
            let r = start_process(
                env,
                proc,
                (entry, self.at.stack_top),
                &self.startup,
                &self.handles,
                &mut moved,
            );
            self.moved = moved;
            r
        });
        if let Err(e) = r {
            return self.fail(env, e);
        }
        // (the process is started: from here it is the child's, and a failure to narrow ends it)
        self.proc = 0;
        self.phase = Phase::Finished;
        self.parsed = None;
        match narrow(env, proc) {
            Ok(h) => Step::Done(h),
            Err(e) => Step::Failed(e),
        }
    }
}
