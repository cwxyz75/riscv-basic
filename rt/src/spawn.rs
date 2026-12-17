//! Building and starting a process from an ELF image in userland (S4-SPEC sections 5, 6, 10):
//! the kernel never parses an executable for this. It is the core of the launcher service and
//! of `init`, which has to start the first services without one.

extern crate alloc;

use crate::sys;
use abi::rights::{ProcessRights, Rights};
use abi::user::STACK_TOP;
use alloc::vec::Vec;
use kcore::elf::{self, Source};

/// An ELF image in a VMO, read in pieces (KLIM4: a program is never copied whole into the spawner's heap, so its size is the VMO's and the job's quota bounds
/// what it can hold). The VMO handle is the caller's; it is only read.
pub struct VmoSource<'a> {
    vmo: u64,
    base: u64,
    len: u64,
    /// A server's request thread that may be cancelled (T377): each read looks at it right before it may wait for the VMO's pager, and a cancelled one fails.
    cancel: Option<&'a crate::offload::Token>,
}

impl<'a> VmoSource<'a> {
    /// [`VmoSource::new`] whose reads give up when `token` is cancelled (the image is a client's VMO, whose pager may never answer).
    pub fn with_cancel(
        vmo: u64,
        offset: u64,
        len: u64,
        token: &'a crate::offload::Token,
    ) -> Option<VmoSource<'a>> {
        let mut s = VmoSource::new(vmo, offset, len)?;
        s.cancel = Some(token);
        Some(s)
    }

    /// The `len` bytes of `vmo` from `offset`; `None` if they are not inside the VMO (or the VMO cannot be asked its size).
    pub fn new(vmo: u64, offset: u64, len: u64) -> Option<VmoSource<'a>> {
        let size = sys::vmo_size(vmo);
        if size.status != 0 || offset.checked_add(len)? > size.a1 as u64 {
            return None;
        }
        Some(VmoSource {
            vmo,
            base: offset,
            len,
            cancel: None,
        })
    }
}

impl Source for VmoSource<'_> {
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
        match self.cancel {
            Some(t) => t.read_all(self.vmo, self.base + offset, buf) == 0,
            None => {
                sys::vmo_read_retrying(self.vmo, self.base + offset, buf.as_mut_ptr(), buf.len())
                    .status
                    == 0
            }
        }
    }
}

/// The bytes a copy of an image's segment from its source to the segment's VMO moves at a time (KLIM4).
const COPY_PIECE: usize = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnError {
    /// Not a loadable static ELF (or over the limits).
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

fn sys_err(status: i32) -> SpawnError {
    SpawnError::Sys(status)
}

/// The ABI version of the running kernel (`sys_abi_version`, `a1` the major and `a2` the minor), or `None` if the call failed or the numbers are not `u32`.
fn running_abi() -> Option<(u32, u32)> {
    let v = crate::library::abi_version();
    (v.status == 0)
        .then(|| u32::try_from(v.a1).ok().zip(u32::try_from(v.a2).ok()))
        .flatten()
}

/// Whether `image` may run on this kernel: it carries an ABI note whose pair fits (`kcore::elf::abi_fits`, P10). A program with no note was not built by
/// this tree's rules and is refused (AC1b). The check every path that makes a process from an ELF makes: [`spawn_in_exact`] before it creates anything,
/// and [`map_image`] for a caller that builds the process itself.
pub fn check_abi(image: &[u8]) -> Result<(), SpawnError> {
    check_abi_src(image)
}

/// [`check_abi`] of an image a [`Source`] holds (the note is walked in place, a piece at a time).
pub fn check_abi_src<S: Source + ?Sized>(image: &S) -> Result<(), SpawnError> {
    match running_abi() {
        Some(running) if elf::abi_fits_source(image, running) => Ok(()),
        _ => Err(SpawnError::AbiMismatch),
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
/// extend; otherwise the ones given. The handles are consumed either way, as `spawn` consumes them.
fn with_debug(startup: &[u8], handles: &[u64]) -> (alloc::vec::Vec<u8>, alloc::vec::Vec<u64>) {
    use proto::startup::{Role, Startup};
    let plain = || (startup.to_vec(), handles.to_vec());
    let dbg = crate::debug::handle();
    if dbg == 0 {
        return plain();
    }
    // (LLIM3: only the head is read and written: the strings, inline or in a VMO, are not needed to add a role)
    let Ok(mut head) = Startup::decode_head(startup, handles.len()) else {
        return plain();
    };
    if head.roles.iter().any(|(r, _)| *r == Role::Debug) {
        return plain();
    }
    let d = sys::handle_duplicate(dbg, Rights::SAME.0);
    if d.status != 0 {
        return plain();
    }
    head.roles.push((Role::Debug, handles.len() as u32));
    let bytes = if head.strings_handle.is_some() {
        head.encode_split()
    } else {
        // inline: the strings follow the head and are copied as they are, with the head rewritten
        head.encode_inline(&startup[head.head_len..])
    };
    match bytes {
        Some(bytes) => {
            let mut hs = handles.to_vec();
            hs.push(d.a1 as u64);
            (bytes, hs)
        }
        None => {
            sys::handle_close(d.a1 as u64);
            plain()
        }
    }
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
    let (bytes, hs) = with_debug(startup, handles);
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
    let (bytes, hs) = with_debug(startup, handles);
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
    spawn_from_vmo_exact_cancel(vmo, offset, len, startup, handles, job, None)
}

/// [`spawn_from_vmo_exact`] for a server's request thread (T377): the image is read from a client's VMO, and every read of it gives up when `token` is
/// cancelled (the spawn then fails with `BadElf`, its handles closed and nothing left behind). Every read of the image is the token's; the label read of the
/// strings VMO in `handles` is not, so that handle must be the caller's own memory (the launcher copies a client's before it spawns).
pub fn spawn_from_vmo_exact_cancel(
    vmo: u64,
    offset: u64,
    len: u64,
    startup: &[u8],
    handles: &[u64],
    job: u64,
    token: Option<&crate::offload::Token>,
) -> Result<u64, SpawnError> {
    let src = match token {
        Some(t) => VmoSource::with_cancel(vmo, offset, len, t),
        None => VmoSource::new(vmo, offset, len),
    };
    let Some(src) = src else {
        for &h in handles {
            sys::handle_close(h);
        }
        return Err(SpawnError::BadElf);
    };
    spawn_src_exact(&src, startup, handles, job)
}

/// `spawn_in_exact` for an image a [`Source`] holds.
fn spawn_src_exact<S: Source + ?Sized>(
    image: &S,
    startup: &[u8],
    handles: &[u64],
    job: u64,
) -> Result<u64, SpawnError> {
    let early = |handles: &[u64], e: SpawnError| {
        for &h in handles {
            sys::handle_close(h);
        }
        Err(e)
    };
    let Ok(parsed) = elf::parse_source(image) else {
        return early(handles, SpawnError::BadElf);
    };
    // (AC1b: before any process, VMO or mapping is made, so a refusal leaves nothing behind)
    if let Err(e) = check_abi_src(image) {
        return early(handles, e);
    }
    let p = sys::process_create_in(job);
    if p.status != 0 {
        let e = if p.status == abi::status::Status::Quota.code() {
            SpawnError::ProcessLimit
        } else {
            sys_err(p.status)
        };
        return early(handles, e);
    }
    let proc = p.a1 as u64;
    label_process(proc, startup, handles);
    let mut moved = false;
    let result = build_and_start(proc, &parsed, image, startup, handles, job, &mut moved);
    match result {
        Ok(()) => {
            // Narrow the handle we hand back: replace, then the narrowed handle is the only one.
            let r = sys::handle_replace(proc, caller_rights());
            if r.status != 0 {
                // The child is already running: end it rather than leave it with no owner.
                sys::process_kill(proc, -1);
                sys::handle_close(proc);
                return Err(sys_err(r.status));
            }
            Ok(r.a1 as u64)
        }
        Err(e) => {
            // Closing the last handle to a process that never ran ends it, and frees it with everything
            // mapped into it (later: the teardown is the kernel's teardown thread's).
            sys::handle_close(proc);
            if !moved {
                for &h in handles {
                    sys::handle_close(h);
                }
            }
            Err(e)
        }
    }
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
    use abi::user::{STACK_COMMIT_INITIAL, STACK_RESERVE_PAGES};
    check_abi_src(image)?;
    // HD2: a static-PIE's base is where the kernel put a reservation of its span (made and given back at once: the child has not run, nothing else
    // maps into it); its stack is placed the same way, a guard page below and above. An `ET_EXEC` image and stack are where they were linked.
    let mut base = 0u64;
    let mut stack_top = STACK_TOP;
    if parsed.pie {
        // (both reservations stay until both are made, so that the stack cannot be given the image's place; then both go)
        let b = reserve(proc, parsed.span, job).map_err(sys_err)?;
        let st = reserve(proc, (STACK_RESERVE_PAGES + 2) * 4096, job);
        let given = sys::process_unmap_range(proc, b, parsed.span).status;
        let st = st.map_err(sys_err)?;
        if given != 0
            || sys::process_unmap_range(proc, st, (STACK_RESERVE_PAGES + 2) * 4096).status != 0
        {
            return Err(SpawnError::TooBig);
        }
        base = b;
        stack_top = st + 4096 + STACK_RESERVE_PAGES * 4096;
    }
    let mut piece: Vec<u8> = Vec::new();
    if piece.try_reserve_exact(COPY_PIECE).is_err() {
        return Err(SpawnError::TooBig);
    }
    piece.resize(COPY_PIECE, 0);
    for seg in &parsed.segments {
        let (first, end) = seg.pages();
        let (first, end) = (first + base / 4096, end + base / 4096);
        let pages = end - first;
        let v = sys::vmo_create_in(pages, job);
        if v.status != 0 {
            return Err(sys_err(v.status));
        }
        let vmo = v.a1 as u64;
        let lead = seg.vaddr % 4096;
        if let Err(e) = copy_segment(image, seg, vmo, lead, &mut piece) {
            sys::handle_close(vmo);
            return Err(e);
        }
        if parsed.pie && parsed.relocs_in(seg) {
            if let Err(e) = relocate_in_place(parsed, seg, vmo, (pages, lead), base) {
                sys::handle_close(vmo);
                return Err(e);
            }
        }
        let mut flags = PF_R;
        if seg.perms.write {
            flags |= PF_W;
        }
        if seg.perms.exec {
            flags |= PF_X;
        }
        let m = sys::process_map(proc, vmo, first * 4096, 0, pages * 4096, flags);
        sys::handle_close(vmo); // the mapping keeps the memory alive
        if m.status != 0 {
            return Err(sys_err(m.status));
        }
    }
    // (KLIM4, OD407 (4): the main stack is a RESERVE VMO of 8 MiB, its top 64 pages committed now and the rest by the faults that grow it down)
    let s = sys::vmo_create_flags(STACK_RESERVE_PAGES, job, abi::vmo_flags::RESERVE);
    if s.status != 0 {
        return Err(sys_err(s.status));
    }
    let stack = s.a1 as u64;
    let c = sys::vmo_commit(
        stack,
        (STACK_RESERVE_PAGES - STACK_COMMIT_INITIAL) * 4096,
        STACK_COMMIT_INITIAL * 4096,
    );
    if c.status != 0 {
        sys::handle_close(stack);
        return Err(sys_err(c.status));
    }
    let m = sys::process_map(
        proc,
        stack,
        stack_top - STACK_RESERVE_PAGES * 4096,
        0,
        STACK_RESERVE_PAGES * 4096,
        PF_R | PF_W | abi::map_flags::GROWSDOWN,
    );
    sys::handle_close(stack);
    if m.status != 0 {
        return Err(sys_err(m.status));
    }
    Ok((base + parsed.entry, stack_top))
}

/// The `seg.filesz` file bytes of `seg` from the source into `vmo` at `lead`, through `piece`.
fn copy_segment<S: Source + ?Sized>(
    image: &S,
    seg: &elf::Segment,
    vmo: u64,
    lead: u64,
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
        let w = sys::vmo_write(vmo, lead + done, buf.as_ptr(), n);
        if w.status != 0 {
            return Err(sys_err(w.status));
        }
        done += n as u64;
    }
    Ok(())
}

/// A static-PIE segment's relocations applied in place (KLIM4): `vmo` (`pages` pages, the segment's bytes at `lead`) is mapped read-write into the caller, the
/// relocations of the segment are written into it, and it is unmapped again. The work is the segment's relocations (`Image::relocate` finds them by search).
fn relocate_in_place(
    parsed: &elf::Image,
    seg: &elf::Segment,
    vmo: u64,
    (pages, lead): (u64, u64),
    base: u64,
) -> Result<(), SpawnError> {
    let me = sys::process_self();
    if me.status != 0 {
        return Err(sys_err(me.status));
    }
    let me = me.a1 as u64;
    let m = sys::process_map_anywhere(me, vmo, 0, pages * 4096, PF_R | PF_W);
    if m.status != 0 {
        sys::handle_close(me);
        return Err(sys_err(m.status));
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
        return Err(sys_err(gone));
    }
    Ok(())
}

fn build_and_start<S: Source + ?Sized>(
    proc: u64,
    parsed: &elf::Image,
    image: &S,
    startup: &[u8],
    handles: &[u64],
    job: u64,
    moved: &mut bool,
) -> Result<(), SpawnError> {
    let (entry, stack_top) = map_image_src(proc, parsed, image, job)?;
    let c = sys::channel_create();
    if c.status != 0 {
        return Err(sys_err(c.status));
    }
    let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
    // The startup message goes in before the child runs; then our end is closed (the message
    // stays readable, and the child cannot park budget on a channel we still hold).
    let w = sys::channel_write(
        mine,
        startup.as_ptr(),
        startup.len(),
        handles.as_ptr(),
        handles.len(),
    );
    sys::handle_close(mine);
    *moved = w.status == 0;
    if w.status != 0 {
        sys::handle_close(theirs);
        return Err(sys_err(w.status));
    }
    let started = sys::process_start(proc, entry, stack_top, theirs, 0);
    if started.status != 0 {
        sys::handle_close(theirs);
        return Err(sys_err(started.status));
    }
    Ok(())
}

/// Where the kernel would put `bytes` of address space in `proc`: map a RESERVE VMO ANYWHERE and note the address; the caller unmaps it (the reservation
/// stands until then). A RESERVE VMO is charged nothing until it is committed and this one never is (OD192: an ordinary VMO would be charged its whole size
/// to `job` for as long as the reservation stands). Only for a process that has not started (nobody else maps into it between this and the mappings that
/// follow).
fn reserve(proc: u64, bytes: u64, job: u64) -> Result<u64, i32> {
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

    /// [`spawn_from_vmo_exact`] of this image.
    pub fn spawn_exact(
        &self,
        startup: &[u8],
        handles: &[u64],
        job: u64,
    ) -> Result<u64, SpawnError> {
        spawn_from_vmo_exact(self.vmo, self.offset, self.len, startup, handles, job)
    }

    /// [`spawn_from_vmo_exact_cancel`] of this image.
    pub fn spawn_exact_cancel(
        &self,
        startup: &[u8],
        handles: &[u64],
        job: u64,
        token: &crate::offload::Token,
    ) -> Result<u64, SpawnError> {
        spawn_from_vmo_exact_cancel(
            self.vmo,
            self.offset,
            self.len,
            startup,
            handles,
            job,
            Some(token),
        )
    }

    /// The whole extent in memory: for a file of data (a table, a manifest) that a service must read whole, never for a program.
    pub fn bytes(&self) -> Option<Vec<u8>> {
        read_bytes(self.vmo, self.offset, self.len)
    }
}

/// The boot image's entry `name`, from the VMO `bi` that holds the image: the table is read (its first 128 KiB, or the whole image if it is smaller) and
/// parsed, and the entry's extent is returned; nothing of the entry itself is read.
pub fn boot_entry(bi: u64, name: &[u8]) -> Option<ImageRef> {
    let entries = boot_entries(bi)?;
    let e = entries.iter().find(|e| e.name == name)?;
    Some(ImageRef {
        vmo: bi,
        offset: u64::from(e.offset),
        len: u64::from(e.size),
    })
}

/// The table of the boot image in the VMO `bi`: a prefix of 64 KiB is read and parsed, and the prefix doubles while the table does not fit in it (the image has
/// no cap on its entries, KLIM4), up to the image's size. Nothing of the entries' bytes is read.
pub fn boot_entries(bi: u64) -> Option<Vec<proto::bootimg::Entry>> {
    let total = sys::vmo_size(bi).a1 as u64;
    let mut take = total.min(64 * 1024);
    loop {
        let prefix = read_bytes(bi, 0, take)?;
        match proto::bootimg::parse_prefix(&prefix, total as usize) {
            Ok(entries) => return Some(entries),
            Err(proto::bootimg::BootImageError::Truncated) if take < total => {
                take = take.saturating_mul(2).min(total);
            }
            Err(_) => return None,
        }
    }
}

/// Read `len` bytes at `offset` from a VMO into memory, in pieces: a table or a file of data that a program must hold whole (a boot image's table, a test
/// image a test changes). **Never a program image to spawn**: that is [`spawn_from_vmo`], which copies from the VMO to the segments and holds none of it.
/// `None` if the extent is outside the VMO or the memory for it cannot be had.
pub fn read_bytes(vmo: u64, offset: u64, len: u64) -> Option<Vec<u8>> {
    if len == 0 {
        return None;
    }
    let src = VmoSource::new(vmo, offset, len)?;
    let mut img = Vec::new();
    img.try_reserve_exact(usize::try_from(len).ok()?).ok()?;
    img.resize(usize::try_from(len).ok()?, 0);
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
