//! Building and starting a process from an ELF image in userland (S4-SPEC sections 5, 6, 10):
//! the kernel never parses an executable for this. It is the core of the launcher service and
//! of `init`, which has to start the first services without one.

extern crate alloc;

use crate::sys;
use abi::rights::{ProcessRights, Rights};
use abi::user::STACK_TOP;
use alloc::vec::Vec;
use kcore::elf;

/// Largest image, segments and total mapped memory a spawn accepts (S4-SPEC section 6).
pub const MAX_IMAGE: usize = 4 * 1024 * 1024;
pub const MAX_SEGMENTS: usize = 16;
pub const MAX_MAPPED: u64 = 16 * 1024 * 1024;
/// The stack every spawned process gets: 256 KiB below `STACK_TOP`, committed lazily.
pub const STACK_PAGES: u64 = 64;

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
    match running_abi() {
        Some(running) if elf::abi_fits(image, running) => Ok(()),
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
    let Ok(mut st) = Startup::decode(startup, handles.len()) else {
        return plain();
    };
    if st.roles.iter().any(|(r, _)| *r == Role::Debug) {
        return plain();
    }
    let d = sys::handle_duplicate(dbg, Rights::SAME.0);
    if d.status != 0 {
        return plain();
    }
    st.roles.push((Role::Debug, handles.len() as u32));
    match st.encode() {
        Ok(bytes) => {
            let mut hs = handles.to_vec();
            hs.push(d.a1 as u64);
            (bytes, hs)
        }
        Err(_) => {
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
    let early = |handles: &[u64], e: SpawnError| {
        for &h in handles {
            sys::handle_close(h);
        }
        Err(e)
    };
    if image.len() > MAX_IMAGE {
        return early(handles, SpawnError::TooBig);
    }
    let Ok(parsed) = elf::parse(image) else {
        return early(handles, SpawnError::BadElf);
    };
    // (AC1b: before any process, VMO or mapping is made, so a refusal leaves nothing behind)
    if let Err(e) = check_abi(image) {
        return early(handles, e);
    }
    if parsed.segments.len() > MAX_SEGMENTS {
        return early(handles, SpawnError::BadElf);
    }
    let mut total = STACK_PAGES * 4096;
    for seg in &parsed.segments {
        let (first, end) = seg.pages();
        total += (end - first) * 4096;
    }
    if total > MAX_MAPPED {
        return early(handles, SpawnError::TooBig);
    }
    let p = sys::process_create_in(job);
    if p.status != 0 {
        return early(handles, sys_err(p.status));
    }
    let proc = p.a1 as u64;
    label_process(proc, startup, handles.len());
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
fn label_process(proc: u64, startup: &[u8], handles: usize) {
    let Ok(st) = proto::startup::Startup::decode(startup, handles) else {
        return;
    };
    let Some(arg0) = st.args.first() else {
        return;
    };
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
    check_abi(image)?;
    // HD2: a static-PIE's base is where the kernel put a reservation of its span (made and given back at once: the child has not run, nothing else
    // maps into it); its stack is placed the same way, a guard page below and above. An `ET_EXEC` image and stack are where they were linked.
    let mut base = 0u64;
    let mut stack_top = STACK_TOP;
    if parsed.pie {
        // (both reservations stay until both are made, so that the stack cannot be given the image's place; then both go)
        let Ok(b) = reserve(proc, parsed.span, job) else {
            return Err(SpawnError::TooBig);
        };
        let st = reserve(proc, (STACK_PAGES + 2) * 4096, job);
        let given = sys::process_unmap_range(proc, b, parsed.span).status;
        let Ok(st) = st else {
            return Err(SpawnError::TooBig);
        };
        if given != 0 || sys::process_unmap_range(proc, st, (STACK_PAGES + 2) * 4096).status != 0 {
            return Err(SpawnError::TooBig);
        }
        base = b;
        stack_top = st + 4096 + STACK_PAGES * 4096;
    }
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
        let Some(bytes) = image.get(seg.offset as usize..(seg.offset + seg.filesz) as usize) else {
            sys::handle_close(vmo);
            return Err(SpawnError::BadElf);
        };
        let relocated;
        let bytes = if parsed.pie && !parsed.relocs.is_empty() {
            let mut copy = Vec::new();
            if copy.try_reserve_exact(bytes.len()).is_err() {
                sys::handle_close(vmo);
                return Err(SpawnError::TooBig);
            }
            copy.extend_from_slice(bytes);
            parsed.relocate(seg, &mut copy, base);
            relocated = copy;
            &relocated[..]
        } else {
            bytes
        };
        let mut done = 0usize;
        while done < bytes.len() {
            let n = (bytes.len() - done).min(32 * 1024);
            let w = sys::vmo_write(vmo, lead + done as u64, bytes[done..].as_ptr(), n);
            if w.status != 0 {
                sys::handle_close(vmo);
                return Err(sys_err(w.status));
            }
            done += n;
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
    let s = sys::vmo_create_in(STACK_PAGES, job);
    if s.status != 0 {
        return Err(sys_err(s.status));
    }
    let stack = s.a1 as u64;
    let m = sys::process_map(
        proc,
        stack,
        stack_top - STACK_PAGES * 4096,
        0,
        STACK_PAGES * 4096,
        PF_R | PF_W,
    );
    sys::handle_close(stack);
    if m.status != 0 {
        return Err(sys_err(m.status));
    }
    Ok((base + parsed.entry, stack_top))
}

fn build_and_start(
    proc: u64,
    parsed: &elf::Image,
    image: &[u8],
    startup: &[u8],
    handles: &[u64],
    job: u64,
    moved: &mut bool,
) -> Result<(), SpawnError> {
    let (entry, stack_top) = map_image(proc, parsed, image, job)?;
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
fn reserve(proc: u64, bytes: u64, job: u64) -> Result<u64, ()> {
    let v = sys::vmo_create_flags(bytes / 4096, job, abi::vmo_flags::RESERVE);
    if v.status != 0 {
        return Err(());
    }
    let vmo = v.a1 as u64;
    let m = sys::process_map_anywhere(proc, vmo, 0, bytes, PF_R);
    sys::handle_close(vmo);
    if m.status != 0 {
        return Err(());
    }
    Ok(m.a1 as u64)
}

/// Read `len` bytes at `offset` from a VMO into memory (for an image). `None` if the extent is
/// outside the VMO or too large.
pub fn read_image(vmo: u64, offset: u64, len: u64) -> Option<Vec<u8>> {
    if len == 0 || len > MAX_IMAGE as u64 {
        return None;
    }
    let size = sys::vmo_size(vmo);
    if size.status != 0 || offset.checked_add(len)? > size.a1 as u64 {
        return None;
    }
    let mut img = Vec::new();
    img.try_reserve_exact(len as usize).ok()?;
    img.resize(len as usize, 0);
    let mut at = 0usize;
    while at < img.len() {
        let n = (img.len() - at).min(32 * 1024);
        let r = sys::vmo_read(vmo, offset + at as u64, img[at..].as_mut_ptr(), n);
        if r.status != 0 {
            return None;
        }
        at += n;
    }
    Some(img)
}
