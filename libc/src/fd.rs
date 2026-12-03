//! File descriptors over the file protocol (S7c-3, OS-ARCHITECTURE section 10): `open`, `read`, `write`,
//! `lseek`, `close`, `unlink`, `mkdir`, `stat`, `isatty`. Paths resolve against the namespace the
//! program was started with: absolute paths against the `/` entry, relative ones against `.`; `..` is
//! refused by the server (a directory handle is a sandbox boundary). fds 0-2 are the standard streams
//! (sockets); a file fd is a connection to the file's server with an offset kept here.

use crate::errno;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_long, c_void};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use proto::file::{flags as pf, rights, status as ps};
use rt::fs::Fs;
use rt::sync::Mutex;

pub const O_RDONLY: c_int = 0;
pub const O_WRONLY: c_int = 1;
pub const O_RDWR: c_int = 2;
pub const O_CREAT: c_int = 0x40;
pub const O_EXCL: c_int = 0x80;
pub const O_TRUNC: c_int = 0x200;
pub const O_APPEND: c_int = 0x400;

pub const MAX_FDS: usize = 256;
const CHUNK: usize = 16 * 1024;

pub struct OpenFile {
    fs: Fs,
    /// The offset when it is this descriptor's own; once the table has been through a `fork` it is the slot of the shared description (`share_offset`,
    /// S11-FORK) in `DESCRIPTIONS`, and `shared` says so.
    shared: u32,
    /// The absolute components of the path this was opened by: `openat` resolves relative to it, `..` included (a descriptor
    /// with no path cannot be the base of a path that climbs).
    path: Option<pathres::Comps>,
    off: u64,
    append: bool,
    readable: bool,
    writable: bool,
}

/// Not a slot of the shared descriptions.
const OWN: u32 = u32::MAX;

impl OpenFile {
    /// The offset, from the shared description if there is one.
    fn pos(&self) -> u64 {
        match descriptions().filter(|_| self.shared != OWN) {
            Some(d) => d.slot(self.shared).off.load(Ordering::SeqCst),
            None => self.off,
        }
    }

    fn set_pos(&mut self, v: u64) {
        match descriptions().filter(|_| self.shared != OWN) {
            Some(d) => d.slot(self.shared).off.store(v, Ordering::SeqCst),
            None => self.off = v,
        }
    }

    /// This descriptor goes: its hold on the shared description is given up (the slot is free at the last), then its connection closes.
    fn release(self) {
        if self.shared != OWN {
            if let Some(d) = descriptions() {
                d.release(self.shared);
            }
        }
        self.fs.close();
    }
}

enum Entry {
    /// A stream: the handle of a socket, and whether this table owns it (a `pipe` end or a `dup`: closed with the descriptor;
    /// the startup message's own streams are not).
    Stream(u64, bool, bool),
    File(OpenFile),
    /// A socket (S9 step 6): shared, so a blocking call does not hold the descriptor table.
    Socket(crate::socket::SockRef),
}

struct Table {
    fds: [Option<Entry>; MAX_FDS],
}

static FDS: Mutex<Table> = Mutex::new(Table {
    fds: [const { None }; MAX_FDS],
});

/// The process's namespace table (`pathres`): absolute prefixes to handles (the startup message owns them), and the cwd as a
/// path string plus its handle (USER-VIEW-SPEC section 5).
static TABLE: Mutex<pathres::Table> = Mutex::new(pathres::Table {
    mounts: Vec::new(),
    cwd: None,
    cwd_handle: None,
});
/// A cwd handle `chdir` opened (closed when the next `chdir` replaces it); 0 if the cwd is still the startup message's.
static OWN_CWD: AtomicU64 = AtomicU64::new(0);

/// Install the namespace table (start-up).
pub fn set_table(t: pathres::Table) {
    *TABLE.lock() = t;
}

/// `ELOOP`, as a status of this layer (too many symlinks).
const LOOP: i32 = -999;

/// Install the three standard streams (handles 0 = absent).
pub fn init_std(stdin: u64, stdout: u64, stderr: u64, tty_in: bool, tty_out: bool) {
    let mut t = FDS.lock();
    for (i, h) in [stdin, stdout, stderr].into_iter().enumerate() {
        if h != 0 {
            // (the terminal: input on descriptor 0 when the shell said `STDIN=tty`, output on 1 and 2 for `STDOUT=tty`; the flag goes with
            // a duplicate)
            let tty = if i == 0 { tty_in } else { tty_out };
            t.fds[i] = Some(Entry::Stream(h, false, tty));
        }
    }
}

/// The handle of a standard stream (descriptors 0-2 and what `dup` made of them), if `fd` is one.
pub fn stream_handle(fd: c_int) -> Option<u64> {
    match FDS.lock().fds.get(usize::try_from(fd).ok()?)?.as_ref()? {
        Entry::Stream(h, _, _) => Some(*h),
        _ => None,
    }
}

/// Put a socket in the lowest free descriptor slot (3 and up).
pub fn install_socket(s: crate::socket::SockRef) -> Option<c_int> {
    let mut t = FDS.lock();
    let slot = (0..MAX_FDS).find(|&i| t.fds[i].is_none())?;
    t.fds[slot] = Some(Entry::Socket(s));
    Some(slot as c_int)
}

/// `dup` for a standard stream: the lowest free descriptor (3 and up) becomes a duplicate.
pub fn dup_lowest(from: c_int) -> c_int {
    let slot = {
        let t = FDS.lock();
        (0..MAX_FDS).find(|&i| t.fds[i].is_none())
    };
    match slot {
        Some(s) => dup_stream(from, s as c_int),
        None => {
            errno::set(24);
            -1
        }
    }
}

/// `dup2` for a standard stream: `to` becomes a duplicate of the stream's handle (what was there is closed). `ENOSYS` for any
/// other kind of descriptor, `EBADF` for one that is not open.
pub fn dup_stream(from: c_int, to: c_int) -> c_int {
    if to < 0 || to as usize >= MAX_FDS {
        errno::set(9);
        return -1;
    }
    let mut t = FDS.lock();
    if matches!(
        t.fds.get(from as usize).and_then(Option::as_ref),
        Some(Entry::File(_))
    ) {
        drop(t);
        return dup_file(from, to);
    }
    let (h, tty) = match t.fds.get(from as usize).and_then(Option::as_ref) {
        Some(Entry::Stream(h, _, tty)) => (*h, *tty),
        Some(_) => {
            errno::set(38);
            return -1;
        }
        None => {
            errno::set(9);
            return -1;
        }
    };
    let d = rt::sys::handle_duplicate(h, rt::abi::rights::Rights::SAME.0);
    if d.status != 0 {
        errno::set(24);
        return -1;
    }
    if let Some(Entry::Stream(old, true, _)) = t.fds[to as usize].take() {
        rt::sys::handle_close(old);
    }
    t.fds[to as usize] = Some(Entry::Stream(d.a1 as u64, true, tty));
    to
}

/// The socket behind `fd`: `Ok(None)` for a descriptor that is not a socket, `Err(())` for one that is not open.
pub fn socket_of(fd: c_int) -> Result<Option<crate::socket::SockRef>, ()> {
    let t = FDS.lock();
    match t.fds.get(fd as usize).and_then(Option::as_ref) {
        Some(Entry::Socket(s)) => Ok(Some(s.clone())),
        Some(_) => Ok(None),
        None => Err(()),
    }
}

pub(crate) fn errno_of(status: i32) -> c_int {
    match status {
        ps::NOT_FOUND => 2,       // ENOENT
        ps::EXISTS => 17,         // EEXIST
        ps::NOT_EMPTY => 39,      // ENOTEMPTY
        ps::IS_DIRECTORY => 21,   // EISDIR
        ps::NOT_DIRECTORY => 20,  // ENOTDIR
        ps::NAME_TOO_LONG => 36,  // ENAMETOOLONG
        ps::QUOTA => 122,         // EDQUOT: an account's or a job's quota (OD188)
        ps::NO_SPACE => 28,       // ENOSPC: the volume is full
        ps::ABI_MISMATCH => 8,    // ENOEXEC: a program built for another ABI (AC1b)
        ps::BAD_REQUEST => 22,    // EINVAL
        ps::BAD_NAME => 84, // EILSEQ: a name that is not UTF-8 or has a control character (FS-SPEC F6)
        ps::SYMLINK | LOOP => 40, // ELOOP
        ps::BAD_TARGET => 22, // EINVAL: a link target the server refuses
        -3 => 13,           // EACCES
        -10 => 16, // EBUSY: BAD_STATE, memfsd's refusal of a truncate under a mapping (V4, T16)
        -5 | -15 => 12, // ENOMEM: NO_MEMORY and QUOTA (OD188)
        -16 => 11, // EAGAIN: RETRY, nothing changed (AC6)
        _ => 5,    // EIO
    }
}

fn fail(status: i32) -> c_int {
    errno::set(errno_of(status));
    -1
}

// ---- open file descriptions shared by a `fork` (S11-FORK) ----

/// Slots of the shared descriptions.
const SLOTS: usize = 256;

/// One open file description's state that a `fork` parent and child share: its offset, and how many descriptors (in any process) hold it (0: the
/// slot is free).
#[repr(C)]
struct Slot {
    refs: AtomicU32,
    _pad: u32,
    off: AtomicU64,
}

/// The page of slots (an anonymous mapping that `fork` maps into the child shared, not copied), or 0 before the first `fork`.
static DESC_BASE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

struct Descs(*mut Slot);

impl Descs {
    fn slot(&self, i: u32) -> &Slot {
        // SAFETY: `i` is a slot `alloc` returned, below `SLOTS`, in a page this process has mapped for good (it is never unmapped).
        unsafe { &*self.0.add(i as usize) }
    }

    fn alloc(&self, off: u64) -> Option<u32> {
        (0..SLOTS as u32).find(|&i| {
            let s = self.slot(i);
            if s.refs
                .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                s.off.store(off, Ordering::SeqCst);
                true
            } else {
                false
            }
        })
    }

    fn release(&self, i: u32) {
        self.slot(i).refs.fetch_sub(1, Ordering::SeqCst);
    }
}

fn descriptions() -> Option<Descs> {
    match DESC_BASE.load(Ordering::Acquire) {
        0 => None,
        b => Some(Descs(b as *mut Slot)),
    }
}

/// The address of the page of shared descriptions (0 before the first `fork`): `fork` maps it into the child as the same memory.
pub fn descriptions_base() -> usize {
    DESC_BASE.load(Ordering::Acquire)
}

/// Before a `fork` takes its snapshot: every open file's offset moves into a shared description (the page is made at the first), and the child's hold
/// on each is counted. `Err(errno)` with nothing the child needs undone; `fork_abort` takes the counts back if the child is not made after this.
pub fn fork_prepare() -> Result<(), c_int> {
    if DESC_BASE.load(Ordering::Acquire) == 0 {
        let me = crate::compat::my_process().ok_or(12)?;
        let v = rt::sys::vmo_create(1);
        if v.status != 0 {
            return Err(12);
        }
        let m = rt::sys::process_map_anywhere(me, v.a1 as u64, 0, 4096, 3);
        rt::sys::handle_close(v.a1 as u64);
        if m.status != 0 {
            return Err(12);
        }
        DESC_BASE.store(m.a1, Ordering::Release);
    }
    let d = descriptions().ok_or(12)?;
    let mut t = FDS.lock();
    for e in t.fds.iter_mut().flatten() {
        if let Entry::File(f) = e {
            if f.shared == OWN {
                let Some(i) = d.alloc(f.off) else {
                    return Err(12);
                };
                f.shared = i;
            }
        }
    }
    for e in t.fds.iter().flatten() {
        if let Entry::File(f) = e {
            d.slot(f.shared).refs.fetch_add(1, Ordering::SeqCst);
        }
    }
    Ok(())
}

/// The child was not made: the counts `fork_prepare` took for it go back.
pub fn fork_abort() {
    let (Some(d), t) = (descriptions(), FDS.lock()) else {
        return;
    };
    for e in t.fds.iter().flatten() {
        if let Entry::File(f) = e {
            d.release(f.shared);
        }
    }
}

/// The process ends: its hold on every shared description is given up (the slots are free at the last holder; a process that is killed leaks its
/// holds, which costs a slot of 256 and nothing else).
pub fn release_all() {
    let Some(d) = descriptions() else {
        return;
    };
    for e in FDS.lock().fds.iter().flatten() {
        if let Entry::File(f) = e {
            if f.shared != OWN {
                d.release(f.shared);
            }
        }
    }
}

/// In a `fork` child: sockets are not inherited (their state is a connection to the stack with buffers of this process's own); the descriptors go and
/// the child's handles to them are closed (dropping an endpoint only closes the closing process's handles, so the parent's connections go on).
pub fn forget_sockets() {
    for e in FDS.lock().fds.iter_mut() {
        if matches!(e, Some(Entry::Socket(_))) {
            drop(e.take());
        }
    }
}

/// In the child: its requests on every connection it shares with its parent are numbered from a range of its own (`prefix`).
pub fn fork_child(prefix: u32) {
    TXIDS.store((prefix << 16) | 1, Ordering::Relaxed);
    for e in FDS.lock().fds.iter_mut().flatten() {
        if let Entry::File(f) = e {
            f.fs.rebase_txid(prefix);
        }
    }
}

/// A txid range per view of a shared directory connection (see `Fs::new_at`).
static TXIDS: AtomicU32 = AtomicU32::new(1);

pub(crate) fn dir_view(h: u64) -> Fs {
    Fs::new_at(h, TXIDS.fetch_add(rt::fs::view_step(), Ordering::Relaxed))
}

fn stop_of(s: rt::fs::Stopped) -> pathres::Stop {
    match s {
        rt::fs::Stopped::Link { consumed, target } => pathres::Stop::Symlink { consumed, target },
        rt::fs::Stopped::Status(e) => pathres::Stop::Status(e),
    }
}

fn status_of(f: pathres::Fail) -> i32 {
    match f {
        pathres::Fail::Status(s) => s,
        pathres::Fail::NoMount => ps::NOT_FOUND,
        pathres::Fail::Loop => LOOP,
    }
}

/// Open `path` with `flags` and `rights`: `..` is resolved lexically against the table and symlinks are followed here (the
/// server only reports them). Returns the connection and the absolute components of what was opened.
fn open_path(path: &[u8], flags: u16, rights: u32) -> Result<(Fs, pathres::Comps), i32> {
    let table = TABLE.lock().clone();
    pathres::open_following(&table, path, |h, rel| {
        dir_view(h).open_stop(rel, flags, rights).map_err(stop_of)
    })
    .map_err(status_of)
}

unsafe fn path_bytes<'a>(p: *const c_char) -> &'a [u8] {
    core::ffi::CStr::from_ptr(p).to_bytes()
}

pub const O_DIRECTORY: c_int = 0x10000;
pub const AT_FDCWD: c_int = -100;

#[no_mangle]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, _mode: c_int) -> c_int {
    open_bytes(path_bytes(path), flags)
}

fn open_bytes(path: &[u8], flags: c_int) -> c_int {
    let access = flags & 3;
    let mut r = 0;
    if access == O_RDONLY || access == O_RDWR {
        r |= rights::READ;
    }
    if access == O_WRONLY || access == O_RDWR {
        r |= rights::WRITE;
    }
    if flags & O_APPEND != 0 {
        r |= rights::READ; // finding the end of the file (GETSIZE) needs it
    }
    let mut f = 0u16;
    if flags & O_CREAT != 0 {
        f |= pf::CREATE; // (the directory's own rights decide whether it may create)
    }
    if flags & O_EXCL != 0 {
        f |= pf::EXCLUSIVE;
    }
    if flags & O_TRUNC != 0 {
        f |= pf::TRUNCATE;
    }
    if flags & O_DIRECTORY != 0 {
        f |= pf::DIRECTORY;
        r |= rights::ENUMERATE;
    }
    let mut t = FDS.lock();
    let Some(slot) = (0..MAX_FDS).find(|&i| t.fds[i].is_none()) else {
        errno::set(24); // EMFILE
        return -1;
    };
    match open_path(path, f, r) {
        Ok((mut fs, abs)) => {
            // an append stream starts at the end (so `ftell` is right before the first write)
            let off = if flags & O_APPEND != 0 {
                fs.size().unwrap_or(0)
            } else {
                0
            };
            t.fds[slot] = Some(Entry::File(OpenFile {
                fs,
                path: Some(abs),
                off,
                shared: OWN,
                append: flags & O_APPEND != 0,
                readable: access != O_WRONLY,
                writable: access != O_RDONLY,
            }));
            slot as c_int
        }
        Err(e) => fail(e),
    }
}

/// The path `path` names relative to the directory `dirfd` (`AT_FDCWD` or an absolute path: itself), NUL-terminated, for the `*at`
/// calls. A relative path that climbs (`..`) works only from a descriptor that remembers the path it was opened by.
pub unsafe fn resolve_at(dirfd: c_int, path: *const c_char) -> Result<alloc::vec::Vec<u8>, c_int> {
    let p = path_bytes(path);
    let mut out = alloc::vec::Vec::new();
    if p.first() == Some(&b'/') || dirfd == AT_FDCWD {
        out.extend_from_slice(p);
    } else {
        let base = {
            let t = FDS.lock();
            match t.fds.get(dirfd as usize).and_then(Option::as_ref) {
                Some(Entry::File(f)) => f.path.clone(),
                _ => return Err(9), // EBADF
            }
        };
        let Some(base) = base else {
            return Err(13); // EACCES: no path to resolve from
        };
        out.extend_from_slice(&pathres::join_abs(&pathres::clamp(&base, p)));
    }
    out.push(0);
    Ok(out)
}

/// `openat`: `path` relative to the directory `dirfd` (or the cwd for `AT_FDCWD`). A relative path that climbs (`..`) works only
/// from a descriptor that remembers the path it was opened by; a descriptor without one refuses it.
#[no_mangle]
pub unsafe extern "C" fn openat(
    dirfd: c_int,
    path: *const c_char,
    flags: c_int,
    _mode: c_int,
) -> c_int {
    let p = path_bytes(path);
    if p.first() == Some(&b'/') || dirfd == AT_FDCWD {
        return open_bytes(p, flags);
    }
    let base = {
        let t = FDS.lock();
        match t.fds.get(dirfd as usize).and_then(Option::as_ref) {
            Some(Entry::File(f)) => f.path.clone(),
            _ => {
                errno::set(9); // EBADF
                return -1;
            }
        }
    };
    let Some(base) = base else {
        errno::set(13); // EACCES: no path to resolve from
        return -1;
    };
    let full = pathres::join_abs(&pathres::clamp(&base, p));
    open_bytes(&full, flags)
}

/// `chdir`: open the directory (following links), make it the cwd and remember its path.
#[no_mangle]
pub unsafe extern "C" fn chdir(path: *const c_char) -> c_int {
    // (all the rights the directory gives: relative names are made and removed through this handle, and a handle cannot gain
    // rights; a directory that refuses writing is opened for reading only)
    let opened = open_path(
        path_bytes(path),
        pf::DIRECTORY,
        rights::READ | rights::WRITE | rights::ENUMERATE | rights::CREATE,
    )
    .or_else(|_| {
        open_path(
            path_bytes(path),
            pf::DIRECTORY,
            rights::READ | rights::ENUMERATE,
        )
    });
    match opened {
        Ok((fs, abs)) => {
            let old = OWN_CWD.swap(fs.ch, Ordering::Relaxed);
            let mut t = TABLE.lock();
            t.cwd = Some(abs);
            t.cwd_handle = Some(fs.ch);
            drop(t);
            if old != 0 {
                rt::sys::handle_close(old);
            }
            0
        }
        Err(e) => fail(e),
    }
}

/// `getcwd`: the cwd as an absolute path string; `ENOENT` if the program was not told its cwd.
#[no_mangle]
pub unsafe extern "C" fn getcwd(buf: *mut c_char, size: usize) -> *mut c_char {
    let cwd = TABLE.lock().cwd.clone();
    let Some(cwd) = cwd else {
        errno::set(2);
        return core::ptr::null_mut();
    };
    let p = pathres::join_abs(&cwd);
    if size < p.len() + 1 {
        errno::set(34); // ERANGE
        return core::ptr::null_mut();
    }
    core::ptr::copy_nonoverlapping(p.as_ptr(), buf as *mut u8, p.len());
    *buf.add(p.len()) = 0;
    buf
}

#[no_mangle]
pub extern "C" fn close(fd: c_int) -> c_int {
    let mut t = FDS.lock();
    match t.fds.get_mut(fd as usize).and_then(Option::take) {
        Some(Entry::File(f)) => {
            f.release();
            0
        }
        Some(Entry::Stream(h, owned, _)) => {
            if owned {
                rt::sys::handle_close(h); // (a pipe end, or a duplicate; the startup message's own streams stay open)
            }
            0
        }
        Some(Entry::Socket(s)) => {
            drop(t);
            crate::socket::sock_close(s);
            0
        }
        None => {
            errno::set(9); // EBADF
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize {
    let mut t = FDS.lock();
    let Some(entry) = t.fds.get_mut(fd as usize).and_then(Option::as_mut) else {
        errno::set(9);
        return -1;
    };
    if n == 0 {
        return 0;
    }
    match entry {
        Entry::Stream(h, _, _) => {
            let h = *h;
            drop(t); // a blocking read must not hold the table
            read_stream(fd, h, buf as *mut u8, n)
        }
        Entry::Socket(s) => {
            let s = s.clone();
            drop(t); // a blocking read must not hold the table
            let out = core::slice::from_raw_parts_mut(buf as *mut u8, n);
            crate::socket::sock_recv(&s, out, false, None)
        }
        Entry::File(f) => {
            if !f.readable {
                errno::set(9);
                return -1;
            }
            match f.fs.read(f.pos(), n.min(CHUNK)) {
                Ok(data) => {
                    let k = data.len().min(n);
                    core::ptr::copy_nonoverlapping(data.as_ptr(), buf as *mut u8, k);
                    f.set_pos(f.pos() + k as u64);
                    k as isize
                }
                Err(e) => fail(e) as isize,
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn write(fd: c_int, buf: *const c_void, n: usize) -> isize {
    let data: &[u8] = if n == 0 {
        &[]
    } else {
        core::slice::from_raw_parts(buf as *const u8, n)
    };
    let mut t = FDS.lock();
    let Some(entry) = t.fds.get_mut(fd as usize).and_then(Option::as_mut) else {
        errno::set(9);
        return -1;
    };
    match entry {
        Entry::Stream(h, _, _) => {
            let h = *h;
            drop(t);
            match crate::sig::stream_write(h, data) {
                Ok(w) => w as isize,
                Err(e) => {
                    errno::set(e); // EPIPE, or EINTR when a signal's handler ran
                    -1
                }
            }
        }
        Entry::Socket(s) => {
            let s = s.clone();
            drop(t);
            crate::socket::send_signalling(&s, data, false, None, false)
        }
        Entry::File(f) => {
            if !f.writable {
                errno::set(9);
                return -1;
            }
            if f.append {
                match f.fs.size() {
                    Ok(s) => f.set_pos(s),
                    Err(e) => return fail(e) as isize,
                }
            }
            let mut done = 0;
            while done < data.len() {
                let end = (done + CHUNK).min(data.len());
                match f.fs.write(f.pos(), &data[done..end]) {
                    Ok(0) => break,
                    Ok(k) => {
                        f.set_pos(f.pos() + k as u64);
                        done += k;
                    }
                    Err(e) => {
                        if done > 0 {
                            break;
                        }
                        return fail(e) as isize;
                    }
                }
            }
            done as isize
        }
    }
}

/// `pread`: read at `off` of a file without moving the descriptor's offset (`ESPIPE` for a stream or a socket).
#[no_mangle]
pub unsafe extern "C" fn pread(fd: c_int, buf: *mut c_void, n: usize, off: c_long) -> isize {
    if off < 0 {
        errno::set(22);
        return -1;
    }
    let mut t = FDS.lock();
    match usize::try_from(fd)
        .ok()
        .and_then(|i| t.fds.get_mut(i))
        .and_then(Option::as_mut)
    {
        Some(Entry::File(f)) => {
            if !f.readable {
                errno::set(9);
                return -1;
            }
            if n == 0 {
                return 0;
            }
            match f.fs.read(off as u64, n.min(CHUNK)) {
                Ok(data) => {
                    // (never more than was asked: a server's reply is not trusted to fit the caller's buffer)
                    let k = data.len().min(n);
                    core::ptr::copy_nonoverlapping(data.as_ptr(), buf as *mut u8, k);
                    k as isize
                }
                Err(e) => fail(e) as isize,
            }
        }
        Some(_) => {
            errno::set(29); // ESPIPE
            -1
        }
        None => {
            errno::set(9);
            -1
        }
    }
}

/// `pwrite`: write at `off` of a file without moving the descriptor's offset (and without appending: the offset is the offset).
#[no_mangle]
pub unsafe extern "C" fn pwrite(fd: c_int, buf: *const c_void, n: usize, off: c_long) -> isize {
    if off < 0 {
        errno::set(22);
        return -1;
    }
    let data: &[u8] = if n == 0 {
        &[]
    } else {
        core::slice::from_raw_parts(buf as *const u8, n)
    };
    let mut t = FDS.lock();
    match usize::try_from(fd)
        .ok()
        .and_then(|i| t.fds.get_mut(i))
        .and_then(Option::as_mut)
    {
        Some(Entry::File(f)) => {
            if !f.writable {
                errno::set(9);
                return -1;
            }
            let mut done = 0;
            while done < data.len() {
                let end = (done + CHUNK).min(data.len());
                match f.fs.write(off as u64 + done as u64, &data[done..end]) {
                    Ok(0) => break,
                    Ok(k) => done += k,
                    Err(e) => {
                        if done > 0 {
                            break;
                        }
                        return fail(e) as isize;
                    }
                }
            }
            done as isize
        }
        Some(_) => {
            errno::set(29); // ESPIPE
            -1
        }
        None => {
            errno::set(9);
            -1
        }
    }
}

pub const SEEK_SET: c_int = 0;
pub const SEEK_CUR: c_int = 1;
pub const SEEK_END: c_int = 2;

#[no_mangle]
pub extern "C" fn lseek(fd: c_int, off: c_long, whence: c_int) -> c_long {
    let mut t = FDS.lock();
    let Some(Entry::File(f)) = t.fds.get_mut(fd as usize).and_then(Option::as_mut) else {
        errno::set(if fd < 3 { 29 } else { 9 }); // ESPIPE / EBADF
        return -1;
    };
    let base = match whence {
        SEEK_SET => 0,
        SEEK_CUR => f.pos() as i64,
        SEEK_END => match f.fs.size() {
            Ok(s) => s as i64,
            Err(e) => return fail(e) as c_long,
        },
        _ => {
            errno::set(22);
            return -1;
        }
    };
    match base.checked_add(off).filter(|p| *p >= 0) {
        Some(p) => {
            f.set_pos(p as u64);
            p as c_long
        }
        None => {
            errno::set(22);
            -1
        }
    }
}

/// `ftruncate`: set the size of an open file (the server grows with zeros or cuts).
#[no_mangle]
pub extern "C" fn ftruncate(fd: c_int, len: c_long) -> c_int {
    let mut t = FDS.lock();
    let Some(Entry::File(f)) = t.fds.get_mut(fd as usize).and_then(Option::as_mut) else {
        errno::set(22);
        return -1;
    };
    if !f.writable || len < 0 {
        errno::set(22);
        return -1;
    }
    match f.fs.set_size(len as u64) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

/// `fsync` and `fdatasync`: the server's `SYNC` (the file system commits what the connection wrote: FS-SPEC F4); a standard stream or
/// a socket has nothing to commit.
#[no_mangle]
pub extern "C" fn fsync(fd: c_int) -> c_int {
    let mut t = FDS.lock();
    match t
        .fds
        .get_mut(usize::try_from(fd).unwrap_or(usize::MAX))
        .and_then(Option::as_mut)
    {
        Some(Entry::File(f)) => match f.fs.sync() {
            Ok(()) => 0,
            Err(e) => fail(e),
        },
        Some(_) => 0,
        None => {
            errno::set(9);
            -1
        }
    }
}

#[no_mangle]
pub extern "C" fn fdatasync(fd: c_int) -> c_int {
    fsync(fd)
}

/// The entries of a directory, read whole when it is opened: `(name, is_dir, is_link)`. `Err` is an errno.
pub fn dir_entries(path: &[u8]) -> Result<Vec<(Vec<u8>, bool, bool)>, c_int> {
    let _guard = FDS.lock();
    match open_path(path, pf::DIRECTORY, rights::READ | rights::ENUMERATE) {
        Ok((mut fs, _)) => {
            let r = fs.read_dir();
            fs.close();
            match r {
                Ok(v) => Ok(v
                    .into_iter()
                    .map(|e| (e.name, e.is_dir, e.is_link))
                    .collect()),
                Err(e) => Err(errno_of(e)),
            }
        }
        Err(e) => Err(errno_of(e)),
    }
}

/// What a started program gets for its standard stream `fd` (spawn, `spawn.rs`): a handle, and the marker to put in its environment
/// (`STDIN`, `STDOUT` or `STDERR`): `tty` for the terminal the program was started on, `file:<mode>:<offset>` for a file (the
/// program gets a connection of its own to it: mode bit 1 readable, 2 writable, 3 append), nothing for a socket. A file that is
/// shared this way is written at its end from then on, by both sides: a writer's position is not shared, and an append is.
pub fn stdio_for_child(fd: c_int) -> Option<(u64, Option<alloc::string::String>)> {
    let mut t = FDS.lock();
    let entry = t.fds.get_mut(usize::try_from(fd).ok()?)?.as_mut()?;
    match entry {
        Entry::Stream(h, _, tty) => {
            let d = rt::sys::handle_duplicate(*h, rt::abi::rights::Rights::SAME.0);
            if d.status != 0 {
                return None;
            }
            Some((d.a1 as u64, tty.then(|| alloc::string::String::from("tty"))))
        }
        Entry::File(f) => {
            let want = (if f.readable { rights::READ } else { 0 })
                | (if f.writable { rights::WRITE } else { 0 });
            let c = f.fs.clone_conn(want).ok()?;
            let mode =
                u8::from(f.readable) << 1 | u8::from(f.writable) << 2 | u8::from(f.writable) << 3;
            if f.writable {
                f.append = true;
            }
            let h = c.ch;
            Some((h, Some(alloc::format!("file:{mode}:{}", f.pos()))))
        }
        _ => None,
    }
}

/// A started program's standard stream that is a file: replace the socket entry `init_std` made.
pub fn init_file_std(fd: c_int, handle: u64, mode: u8, off: u64) {
    let Some(slot) = usize::try_from(fd).ok().filter(|&i| i < 3) else {
        return;
    };
    FDS.lock().fds[slot] = Some(Entry::File(OpenFile {
        fs: Fs::new(handle),
        path: None,
        off,
        shared: OWN,
        append: mode & 8 != 0,
        readable: mode & 2 != 0,
        writable: mode & 4 != 0,
    }));
}

/// `dup2` of an open file: the new descriptor has a connection of its own to the same node and the same flags; both are appended
/// to from then on (the position is not shared).
fn dup_file(from: c_int, to: c_int) -> c_int {
    let mut t = FDS.lock();
    let copy = match t.fds.get_mut(from as usize).and_then(Option::as_mut) {
        Some(Entry::File(f)) => {
            let want = (if f.readable { rights::READ } else { 0 })
                | (if f.writable { rights::WRITE } else { 0 });
            let Ok(c) = f.fs.clone_conn(want) else {
                errno::set(24);
                return -1;
            };
            if f.writable {
                f.append = true;
            }
            OpenFile {
                fs: c,
                path: f.path.clone(),
                off: f.pos(),
                shared: OWN,
                append: f.append,
                readable: f.readable,
                writable: f.writable,
            }
        }
        _ => {
            errno::set(9);
            return -1;
        }
    };
    match t.fds[to as usize].take() {
        Some(Entry::Stream(old, true, _)) => {
            rt::sys::handle_close(old);
        }
        Some(Entry::File(old)) => old.release(),
        _ => {}
    }
    t.fds[to as usize] = Some(Entry::File(copy));
    to
}

/// `pipe`: a connected pair of stream sockets; `fds[0]` is the end to read and `fds[1]` the end to write (the kernel's sockets are
/// two-way, so a pipe is one used one way).
#[no_mangle]
pub unsafe extern "C" fn pipe(fds: *mut c_int) -> c_int {
    let c = rt::sys::socket_create();
    if c.status != 0 {
        errno::set(24);
        return -1;
    }
    let (a, b) = (c.a1 as u64, c.a2 as u64);
    let mut t = FDS.lock();
    let mut free = (0..MAX_FDS).filter(|&i| t.fds[i].is_none());
    let (Some(r), Some(w)) = (free.next(), free.next()) else {
        drop(t);
        rt::sys::handle_close(a);
        rt::sys::handle_close(b);
        errno::set(24);
        return -1;
    };
    t.fds[r] = Some(Entry::Stream(a, true, false));
    t.fds[w] = Some(Entry::Stream(b, true, false));
    *fds = r as c_int;
    *fds.add(1) = w as c_int;
    0
}

/// While a `vfork` child runs (`spawn.rs`), it has a descriptor table of its own: duplicates of the streams, so what it closes or
/// redirects (`dup2` of a pipe onto 1, the usual step before `exec`) does not touch its parent's: duplicates of the streams and
/// connections of its own to the open files. Sockets are not in it.
static VFORK_PARENT: Mutex<Option<alloc::boxed::Box<Table>>> = Mutex::new(None);

pub fn vfork_enter() {
    let mut child = alloc::boxed::Box::new(Table {
        fds: [const { None }; MAX_FDS],
    });
    let mut t = FDS.lock();
    for i in 0..MAX_FDS {
        match &mut t.fds[i] {
            Some(Entry::Stream(h, _, tty)) => {
                let d = rt::sys::handle_duplicate(*h, rt::abi::rights::Rights::SAME.0);
                if d.status == 0 {
                    child.fds[i] = Some(Entry::Stream(d.a1 as u64, true, *tty));
                }
            }
            // an open file: a connection of its own (the child redirects, and starts programs with it as a standard stream)
            Some(Entry::File(f)) => {
                let want = (if f.readable { rights::READ } else { 0 })
                    | (if f.writable { rights::WRITE } else { 0 });
                if let Ok(c) = f.fs.clone_conn(want) {
                    // (the child appends, so that what it writes does not overwrite what the parent wrote; the parent keeps its own
                    // mode and is moved past the child's writes when the child ends: `vfork_leave`)
                    if f.writable {
                        if let Ok(size) = f.fs.size() {
                            VFORK_SIZES.lock().push((i, size));
                        }
                    }
                    child.fds[i] = Some(Entry::File(OpenFile {
                        fs: c,
                        path: f.path.clone(),
                        off: f.pos(),
                        shared: OWN,
                        append: f.append || f.writable,
                        readable: f.readable,
                        writable: f.writable,
                    }));
                }
            }
            _ => {}
        }
    }
    let parent = core::mem::replace(&mut *t, *child);
    drop(t);
    *VFORK_PARENT.lock() = Some(alloc::boxed::Box::new(parent));
}

/// The size each shared writable file had when a `vfork` began, by descriptor: if it grew, the child wrote to it, and the parent's
/// offset moves to the end (a shared file offset would have).
static VFORK_SIZES: Mutex<alloc::vec::Vec<(usize, u64)>> = Mutex::new(alloc::vec::Vec::new());

pub fn vfork_leave() {
    let Some(parent) = VFORK_PARENT.lock().take() else {
        return;
    };
    let mut child = core::mem::replace(&mut *FDS.lock(), *parent);
    {
        let sizes = core::mem::take(&mut *VFORK_SIZES.lock());
        let mut t = FDS.lock();
        for (i, before) in sizes {
            if let Some(Entry::File(f)) = t.fds.get_mut(i).and_then(Option::as_mut) {
                if let Ok(now) = f.fs.size() {
                    if now > before && !f.append {
                        f.set_pos(now);
                    }
                }
            }
        }
    }
    let _ = &mut child;
    for e in child.fds.into_iter().flatten() {
        match e {
            Entry::Stream(h, true, _) => {
                rt::sys::handle_close(h);
            }
            Entry::File(f) => f.release(),
            _ => {}
        }
    }
}

/// `fcntl`: `F_DUPFD` on a stream; the descriptor flags a socket supports (`O_NONBLOCK`); other descriptors answer the harmless
/// defaults.
#[no_mangle]
pub extern "C" fn fcntl(fd: c_int, cmd: c_int, arg: usize) -> c_int {
    // F_GETLK, F_SETLK, F_SETLKW: every lock is granted and nothing is held (advisory, and one writer at a time is the caller's
    // business: work item T142); F_GETLK says the region is unlocked. `arg` is the pointer to the `struct flock`.
    if (5..=7).contains(&cmd) {
        if cmd == 5 && arg != 0 {
            // SAFETY: the caller passes a `struct flock` for F_GETLK; `l_type` is its first field (a `short`)
            unsafe { *(arg as *mut i16) = 2 }; // F_UNLCK
        }
        return 0;
    }
    if cmd == 0 || cmd == 1030 {
        // F_DUPFD, F_DUPFD_CLOEXEC: the lowest free descriptor from `arg`
        let slot = {
            let t = FDS.lock();
            ((arg as c_int).max(0) as usize..MAX_FDS).find(|&i| t.fds[i].is_none())
        };
        return match slot {
            Some(s) => dup_stream(fd, s as c_int),
            None => fail(-5),
        };
    }
    match socket_of(fd) {
        Ok(Some(s)) => crate::socket::sock_fcntl(&s, cmd, arg as c_int),
        Ok(None) => match cmd {
            1..=4 => 0,
            _ => fail(-4),
        },
        Err(()) => {
            errno::set(9);
            -1
        }
    }
}

/// Is `fd` a terminal (the one this program was started on, or a duplicate of it)?
pub fn is_tty(fd: c_int) -> bool {
    matches!(
        FDS.lock()
            .fds
            .get(usize::try_from(fd).unwrap_or(usize::MAX))
            .and_then(Option::as_ref),
        Some(Entry::Stream(_, _, true))
    )
}

#[no_mangle]
pub extern "C" fn isatty(fd: c_int) -> c_int {
    let tty = is_tty(fd);
    if !tty {
        errno::set(25); // ENOTTY
    }
    c_int::from(tty)
}

/// Run `f` on the directory holding the last component of `path`, with that component. The parent
/// is opened (links followed, `..` lexical) with `parent_rights` only (reading and writing, not all four).
fn with_parent<R>(
    path: &[u8],
    parent_rights: u32,
    f: impl FnOnce(&mut Fs, &[u8]) -> Result<R, i32>,
) -> Result<R, i32> {
    let mut end = path.len();
    while end > 1 && path[end - 1] == b'/' {
        end -= 1;
    }
    let path = &path[..end];
    let (parent, name): (&[u8], &[u8]) = match path.iter().rposition(|&c| c == b'/') {
        None => (b".", path),
        Some(0) => (b"/", &path[1..]),
        Some(i) => (&path[..i], &path[i + 1..]),
    };
    if name.is_empty() || name == b"." || name == b".." {
        return Err(ps::BAD_REQUEST);
    }
    let (mut dir, _) = open_path(parent, pf::DIRECTORY, parent_rights)?;
    let r = f(&mut dir, name);
    dir.close();
    r
}

#[no_mangle]
pub unsafe extern "C" fn unlink(path: *const c_char) -> c_int {
    let _guard = FDS.lock();
    match with_parent(path_bytes(path), rights::READ | rights::WRITE, |d, name| {
        d.unlink(name)
    }) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn rmdir(path: *const c_char) -> c_int {
    unlink(path)
}

#[no_mangle]
pub unsafe extern "C" fn mkdir(path: *const c_char, _mode: c_int) -> c_int {
    let _guard = FDS.lock();
    let r = with_parent(path_bytes(path), rights::READ | rights::WRITE, |d, name| {
        d.mkdir(name)
    });
    match r {
        Ok(()) => {
            // the mode (less the mask) is an advisory attribute; the default needs no record
            let want = _mode as u32 & !UMASK.load(Ordering::Relaxed) & 0o7777;
            if want != 0o755 {
                let _ = set_posix(
                    path_bytes(path),
                    proto::file::ATTR_POSIX_MODE,
                    u64::from(want),
                );
            }
            0
        }
        Err(e) => fail(e),
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

/// `struct stat` (USER-VIEW-SPEC section 6): the mode, owner and group are the node's advisory `posix.*` attributes or defaults
/// (directories `0755`, files `0644`, links `0777`; the owner and group of the session); `st_nlink` is 1 (hard links are refused);
/// `st_dev` and `st_ino` are opaque tokens (the mount the node was found through, and a hash of its path), never ids a server
/// or a disk format uses.
#[repr(C)]
pub struct Stat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_mode: u32,
    pub st_nlink: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub st_rdev: u64,
    pub st_size: i64,
    pub st_blksize: i64,
    pub st_blocks: i64,
    pub st_atim: Timespec,
    pub st_mtim: Timespec,
    pub st_ctim: Timespec,
}

pub const S_IFDIR: u32 = 0o040_000;
pub const S_IFREG: u32 = 0o100_000;
pub const S_IFLNK: u32 = 0o120_000;
pub const S_IFCHR: u32 = 0o020_000;
pub const S_IFIFO: u32 = 0o010_000;
pub const S_IFSOCK: u32 = 0o140_000;

/// The owner and group programs see when a node has no `posix.uid` or `posix.gid` (the session's: `UID` and `GID` in the
/// environment, else 1000).
pub static DEFAULT_UID: AtomicU32 = AtomicU32::new(1000);
pub static DEFAULT_GID: AtomicU32 = AtomicU32::new(1000);
/// The file-creation mask (`umask`).
static UMASK: AtomicU32 = AtomicU32::new(0o022);

fn fnv(parts: &[Vec<u8>]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for &b in p.iter().chain(b"/") {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// Fill a `struct stat` from what `STAT` said, found through mount `dev` at absolute path `abs`.
unsafe fn fill_stat(out: *mut Stat, info: &proto::file::StatInfo, dev: u64, abs: &[Vec<u8>]) {
    use proto::file::ABSENT;
    let (kind_bits, default_perm) = match info.kind {
        2 => (S_IFDIR, 0o755),
        3 => (S_IFLNK, 0o777),
        _ => (S_IFREG, 0o644),
    };
    let perm = if info.mode == ABSENT {
        default_perm
    } else {
        info.mode & 0o7777
    };
    let secs = (info.mtime / 1_000_000_000) as i64;
    let nanos = (info.mtime % 1_000_000_000) as i64;
    let t = Timespec {
        tv_sec: secs,
        tv_nsec: nanos,
    };
    *out = Stat {
        st_dev: dev,
        st_ino: fnv(abs),
        st_mode: kind_bits | perm,
        st_nlink: 1,
        st_uid: if info.uid == ABSENT {
            DEFAULT_UID.load(Ordering::Relaxed)
        } else {
            info.uid
        },
        st_gid: if info.gid == ABSENT {
            DEFAULT_GID.load(Ordering::Relaxed)
        } else {
            info.gid
        },
        st_rdev: 0,
        st_size: info.size as i64,
        st_blksize: 4096,
        st_blocks: info.size.div_ceil(512) as i64,
        st_atim: t,
        st_mtim: t,
        st_ctim: t,
    };
}

/// `stat` and `lstat`: one round trip to the server (`STAT` carries the attributes). `nofollow` describes a final symlink itself.
unsafe fn stat_path(path: *const c_char, out: *mut Stat, nofollow: bool) -> c_int {
    let _guard = FDS.lock();
    let table = TABLE.lock().clone();
    let fl = if nofollow { pf::NOFOLLOW } else { 0 };
    let r = pathres::open_following(&table, path_bytes(path), |h, rel| {
        dir_view(h)
            .stat_stop(rel, fl)
            .map(|s| (s, h))
            .map_err(stop_of)
    })
    .map_err(status_of);
    match r {
        Ok(((s, h), abs)) => {
            fill_stat(out, &s.info, h, &abs);
            0
        }
        Err(e) => fail(e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn stat(path: *const c_char, out: *mut Stat) -> c_int {
    stat_path(path, out, false)
}

#[no_mangle]
pub unsafe extern "C" fn lstat(path: *const c_char, out: *mut Stat) -> c_int {
    stat_path(path, out, true)
}

/// What `mmap` needs of a file descriptor (S11-MMAP): the file's VMO from its server (`GetVmo` on the descriptor's own connection, Q-PXM Q3) and
/// how the descriptor was opened. The handle is the caller's.
pub struct MapSource {
    /// The file's VMO (READ and MAP; WRITE when the connection may write).
    pub vmo: u64,
    /// Where the file starts in the VMO (0 from a file server in memory; page aligned).
    pub off: u64,
    /// The file's length in bytes.
    pub len: u64,
    /// The descriptor may write, and is not append-only (a shared writable mapping needs it).
    pub writable: bool,
    /// For a shared writable mapping: a connection of its own to the file (a clone of the descriptor's, so that it outlives the descriptor), which
    /// the mapping keeps and `msync(MS_SYNC)` asks the server through to write the pages stored through the mapping back (T317); 0 otherwise. The
    /// handle is the caller's.
    pub sync: u64,
}

/// The VMO behind descriptor `fd`, or the `errno` of `mmap`: `EBADF`; `EACCES` for a descriptor not open for reading; `ENODEV` for one that is
/// not a regular file or whose server has no VMO to give (every file server has one since T316).
pub fn map_source(fd: c_int, shared: bool) -> Result<MapSource, c_int> {
    let mut t = FDS.lock();
    let Some(e) = usize::try_from(fd)
        .ok()
        .and_then(|i| t.fds.get_mut(i))
        .and_then(Option::as_mut)
    else {
        return Err(9);
    };
    let Entry::File(f) = e else {
        return Err(19); // ENODEV: a stream or a socket
    };
    if !f.readable {
        return Err(13);
    }
    let writable = f.writable && !f.append;
    match f.fs.get_vmo() {
        Ok((vmo, off, len)) => {
            let mut sync = 0;
            if shared && writable {
                match f.fs.clone_conn(rights::READ) {
                    Ok(c) => sync = c.ch,
                    Err(s) => {
                        rt::sys::handle_close(vmo);
                        return Err(errno_of(s));
                    }
                }
            }
            Ok(MapSource {
                vmo,
                off,
                len,
                writable,
                sync,
            })
        }
        Err(ps::BAD_REQUEST) => Err(19),
        Err(s) => Err(errno_of(s)),
    }
}

#[no_mangle]
pub unsafe extern "C" fn fstat(fd: c_int, out: *mut Stat) -> c_int {
    let mut t = FDS.lock();
    match t.fds.get_mut(fd as usize).and_then(Option::as_mut) {
        Some(Entry::File(f)) => match f.fs.fstat() {
            Ok(s) => {
                let abs = f.path.clone().unwrap_or_default();
                fill_stat(out, &s.info, 0, &abs);
                0
            }
            Err(e) => fail(e),
        },
        Some(Entry::Stream(_, _, tty)) => {
            // (the flag from the entry: `is_tty` would lock the table again, which is held here)
            let tty = *tty;
            let info = proto::file::StatInfo {
                kind: 1,
                size: 0,
                mtime: 0,
                mode: 0o620,
                uid: proto::file::ABSENT,
                gid: proto::file::ABSENT,
            };
            fill_stat(out, &info, 0, &[]);
            (*out).st_mode = if tty {
                S_IFCHR | 0o620
            } else {
                S_IFIFO | 0o600
            };
            0
        }
        Some(Entry::Socket(_)) => {
            let info = proto::file::StatInfo {
                kind: 1,
                size: 0,
                mtime: 0,
                mode: 0o777,
                uid: proto::file::ABSENT,
                gid: proto::file::ABSENT,
            };
            fill_stat(out, &info, 0, &[]);
            (*out).st_mode = S_IFSOCK | 0o777;
            0
        }
        None => {
            errno::set(9); // EBADF
            -1
        }
    }
}

/// Open a node (file, directory or link target) with `rights`, following links: a file first, then as a directory if that is
/// what it is (`chmod` and `chown` do not know which).
fn open_node(path: &[u8], rights_wanted: u32) -> Result<Fs, i32> {
    match open_path(path, 0, rights_wanted) {
        Err(ps::IS_DIRECTORY) => open_path(path, pf::DIRECTORY, rights_wanted).map(|(f, _)| f),
        Ok((f, _)) => Ok(f),
        Err(e) => Err(e),
    }
}

/// Set advisory attribute `name` of the node at `path` to `value` (a `U64`).
fn set_posix(path: &[u8], name: &[u8], value: u64) -> Result<(), i32> {
    let mut f = open_node(path, rights::READ | rights::WRITE)?;
    let r = f.attr_set(2, name, &value.to_le_bytes());
    f.close();
    r
}

#[no_mangle]
pub unsafe extern "C" fn chmod(path: *const c_char, mode: u32) -> c_int {
    let _guard = FDS.lock();
    match set_posix(
        path_bytes(path),
        proto::file::ATTR_POSIX_MODE,
        u64::from(mode & 0o7777),
    ) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn chown(path: *const c_char, uid: c_int, gid: c_int) -> c_int {
    let _guard = FDS.lock();
    let p = path_bytes(path);
    for (v, name) in [
        (uid, proto::file::ATTR_POSIX_UID),
        (gid, proto::file::ATTR_POSIX_GID),
    ] {
        if v != -1 {
            if let Err(e) = set_posix(p, name, v as u32 as u64) {
                return fail(e);
            }
        }
    }
    0
}

/// `fchmod`: the descriptor's own connection is used, so it needs write access (a read-only descriptor gets `EACCES`).
#[no_mangle]
pub extern "C" fn fchmod(fd: c_int, mode: u32) -> c_int {
    let mut t = FDS.lock();
    match t.fds.get_mut(fd as usize).and_then(Option::as_mut) {
        Some(Entry::File(f)) => match f.fs.attr_set(
            2,
            proto::file::ATTR_POSIX_MODE,
            &u64::from(mode & 0o7777).to_le_bytes(),
        ) {
            Ok(()) => 0,
            Err(e) => fail(e),
        },
        _ => {
            errno::set(9);
            -1
        }
    }
}

#[no_mangle]
pub extern "C" fn fchown(fd: c_int, uid: c_int, gid: c_int) -> c_int {
    let mut t = FDS.lock();
    match t.fds.get_mut(fd as usize).and_then(Option::as_mut) {
        Some(Entry::File(f)) => {
            for (v, name) in [
                (uid, proto::file::ATTR_POSIX_UID),
                (gid, proto::file::ATTR_POSIX_GID),
            ] {
                if v != -1 {
                    if let Err(e) = f.fs.attr_set(2, name, &(v as u32 as u64).to_le_bytes()) {
                        return fail(e);
                    }
                }
            }
            0
        }
        _ => {
            errno::set(9);
            -1
        }
    }
}

/// Set the file-creation mask; returns the old one.
#[no_mangle]
pub extern "C" fn umask(mask: u32) -> u32 {
    UMASK.swap(mask & 0o777, Ordering::Relaxed)
}

pub const X_OK: c_int = 1;

/// `access`: the node must exist; read and write are decided by the rights of the handles (so they are not refused here); the
/// execute bit is advisory data, read as such (`PATH` lookup, `test -x`).
#[no_mangle]
pub unsafe extern "C" fn access(path: *const c_char, mode: c_int) -> c_int {
    let mut st: Stat = core::mem::zeroed();
    if stat(path, &mut st) != 0 {
        return -1;
    }
    if mode & X_OK != 0 && st.st_mode & 0o111 == 0 {
        errno::set(13); // EACCES
        return -1;
    }
    0
}

/// `readlink`: the target text of a symlink, not NUL-terminated, truncated to `size`.
#[no_mangle]
pub unsafe extern "C" fn readlink(path: *const c_char, buf: *mut c_char, size: usize) -> isize {
    let _guard = FDS.lock();
    match with_parent(path_bytes(path), rights::READ, |d, name| d.readlink(name)) {
        Ok(t) => {
            let n = t.len().min(size);
            core::ptr::copy_nonoverlapping(t.as_ptr(), buf as *mut u8, n);
            n as isize
        }
        Err(e) => fail(e) as isize,
    }
}

/// `symlink`: the server refuses a target that is absolute or climbs above the connection root (`EINVAL`).
#[no_mangle]
pub unsafe extern "C" fn symlink(target: *const c_char, linkpath: *const c_char) -> c_int {
    let _guard = FDS.lock();
    let t = path_bytes(target);
    match with_parent(
        path_bytes(linkpath),
        rights::READ | rights::WRITE | rights::CREATE,
        |d, name| d.symlink(name, t),
    ) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

/// Hard links are refused (`EPERM`): one entry names one node, so `st_nlink` is always 1 and `tar` falls back to a copy.
#[no_mangle]
pub extern "C" fn link(_old: *const c_char, _new: *const c_char) -> c_int {
    errno::set(1); // EPERM
    -1
}

#[no_mangle]
pub unsafe extern "C" fn rename(from: *const c_char, to: *const c_char) -> c_int {
    let _guard = FDS.lock();
    let table = TABLE.lock().clone();
    let place = |p: &[u8]| {
        table
            .place(p)
            .map(|pl| (pl.handle, pathres::join_rel(&pl.rel)))
    };
    let (Some((d1, old)), Some((d2, new))) = (place(path_bytes(from)), place(path_bytes(to)))
    else {
        errno::set(2); // ENOENT
        return -1;
    };
    if d1 != d2 {
        errno::set(18); // EXDEV: the two paths are in different namespace entries
        return -1;
    }
    match dir_view(d1).rename(&old, &new) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

/// A scratch name no other open file of this process has, in the working directory (`.`): the
/// program's writable scratch place is whatever directory it was given as `.`, there is no ambient
/// `/tmp` to reach (work item T51).
pub fn scratch_name() -> Vec<u8> {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    alloc::format!("tmp{:x}-{n}", rt::sys::clock_get()).into_bytes()
}

/// Bytes read from the terminal that have not been handed out yet (standard input only).
static PENDING: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// Read from a standard stream. On a terminal the end of input is the byte `0x04`, delivered in the
/// stream like any other: the bytes before it come out first, then a read returns 0 (end of input),
/// and what follows is kept for the read after that.
unsafe fn read_stream(fd: c_int, h: u64, buf: *mut u8, n: usize) -> isize {
    let tty = fd == 0 && is_tty(0);
    let mut data: Vec<u8> = if tty {
        core::mem::take(&mut *PENDING.lock())
    } else {
        Vec::new()
    };
    if data.is_empty() {
        // a terminal in non-canonical mode with VMIN = 0: the read gives up after VTIME tenths of a second (at once for 0)
        if tty
            && crate::term::TERM_RAWISH.load(Ordering::Relaxed) != 0
            && crate::term::TERM_VMIN.load(Ordering::Relaxed) == 0
        {
            let wait = u64::from(crate::term::TERM_VTIME.load(Ordering::Relaxed)) * 100;
            match crate::sig::wait_any(
                &[(
                    h,
                    rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
                )],
                rt::sys::clock_get() + wait,
                true,
            ) {
                crate::sig::Wait::Timeout => return 0,
                crate::sig::Wait::Interrupted => {
                    errno::set(4);
                    return -1;
                }
                crate::sig::Wait::Ready(_) => {}
            }
        }
        let mut tmp = alloc::vec![0u8; n.min(CHUNK)];
        match crate::sig::stream_read(h, &mut tmp) {
            Err(e) if e == 4 => {
                errno::set(e); // EINTR
                return -1;
            }
            Ok(0) | Err(_) => return 0,
            Ok(got) => {
                tmp.truncate(got);
                data = tmp;
            }
        }
    }
    let mut give = data.len().min(n);
    let mut eof = false;
    if tty {
        if let Some(i) = data.iter().position(|&b| b == 0x04) {
            if i == 0 {
                data.remove(0);
                give = 0;
                eof = true;
            } else {
                give = give.min(i);
            }
        }
    }
    core::ptr::copy_nonoverlapping(data.as_ptr(), buf, give);
    if tty && give < data.len() {
        *PENDING.lock() = data.split_off(give);
    }
    if eof {
        0
    } else {
        give as isize
    }
}
