//! File descriptors over the file protocol (S7c-3, OS-ARCHITECTURE section 10): `open`, `read`, `write`,
//! `lseek`, `close`, `unlink`, `mkdir`, `stat`, `isatty`. Paths resolve against the namespace the
//! program was started with: absolute paths against the `/` entry, relative ones against `.`; `..` is
//! refused by the server (a directory handle is a sandbox boundary). fds 0-2 are the standard streams
//! (sockets); a file fd is a connection to the file's server with an offset kept here.
//!
//! **The table and the descriptions (LSC2, OD373).** A descriptor is a reference to an open file description ([`Entry`]: a
//! stream, a [`File`] or a socket), counted; `dup`, `vfork` and `fork` share it. **[`FDS`] is taken only to look an entry up,
//! clone it, insert or remove it**: never across a system call that can block or a request to a server, and an entry is never
//! dropped under it (the last drop closes handles and may talk to a server). A file's position is under the description's own
//! lock, held across the server's answer (a `read` or `write` is atomic with respect to the offset); after a `fork` it is in a
//! page the processes share, under a robust process-shared mutex there. `pread`, `pwrite`, `fstat` and the other calls that do
//! not use the position take no lock: each is a request of its own, with its own transaction id ([`conn`]). The lock order is
//! the table, or the description and then its shared slot; neither is taken while the other is held, but by `release_all`,
//! which only tries.
//!
//! **A file's data (SIO4, OD383).** At the first `read` or `write` a description asks its server for the file's VMO and state page
//! ([`Direct`]; one without them, `memfsd`'s files and every other server's, goes on by the protocol). From then a read, and a write inside the file's
//! size, are a system call on the VMO and no message; a write past the size, an append (`APPEND`, one message) and a truncate are the server's.
//!
//! **A file with a stream (STR9).** A server that stores a file's data by stream answers `OPEN` with the kernel **stream** as the reply's handle, and the
//! description keeps it ([`File::stream`]). The stream's own offset is the description's offset, so for such a file there is no [`Pos`], no shared slot and no lock of ours: `read`,
//! `write`, `writev`, `lseek` and the `O_APPEND` mode (the stream's `APPEND` flag, set at `OPEN`, by `fcntl(F_SETFL)` or by the start of a program with the descriptor)
//! are system calls on the stream, and the kernel makes each atomic with respect to the offset; `pread` and `pwrite` give the stream an offset and leave its own where it is.
//! A `fork` shares the offset because the child's handles are the parent's objects (`fork_prepare`, `fork_abort` and `release_all` leave such a file alone), and a program
//! started with the descriptor gets a duplicate of the same stream ([`stdio_for_child`]). A call that is interrupted goes back to the caller (`EINTR`): none is made again here.
//! Everything else (`fstat`, `ftruncate`, `fsync`, `mmap`'s VMO) stays a message on the connection. A file whose server sent no stream is the paragraph above, unchanged.

pub(crate) mod locks;

use crate::errno;
use crate::poll::{Look, Watchers};
use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int, c_long, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use fdtable::Table;
use proto::file::{flags as pf, rights, status as ps, MAX_IO};
use rt::abi::rights::Rights;
use rt::abi::status::Status;
use rt::direct::Direct;
use rt::fs::Fs;
use rt::sync::Mutex;
use sockshim::{Kind, Local};
use waitcore::bindset::Watch;

pub const O_RDONLY: c_int = 0;
pub const O_WRONLY: c_int = 1;
pub const O_RDWR: c_int = 2;
pub const O_CREAT: c_int = 0x40;
pub const O_EXCL: c_int = 0x80;
pub const O_TRUNC: c_int = 0x200;
pub const O_APPEND: c_int = 0x400;

/// The soft limit of RLIMIT_NOFILE a program starts with, and the hard one (OD373). The table itself has no size: it grows.
const DEFAULT_SOFT: u32 = 1024;
const HARD_LIMIT: u32 = 1_048_576; // Linux's `nr_open` default (OD408; OD373 had 65,536)
/// The hard limit in the upper half and the soft one in the lower, changed together.
static LIMITS: AtomicU64 = AtomicU64::new((HARD_LIMIT as u64) << 32 | DEFAULT_SOFT as u64);
const CHUNK: usize = 16 * 1024;

/// RLIMIT_NOFILE: the soft and hard limits.
pub fn limits() -> (u64, u64) {
    let l = LIMITS.load(Ordering::Relaxed);
    (l & 0xffff_ffff, l >> 32)
}

/// `setrlimit(RLIMIT_NOFILE)`: the soft limit moves below the hard one; the hard one only goes down. The errno of a refusal.
pub fn set_limits(soft: u64, hard: u64) -> Result<(), c_int> {
    if soft > hard {
        return Err(22);
    }
    let mut old = LIMITS.load(Ordering::Relaxed);
    loop {
        if hard > old >> 32 {
            return Err(1);
        }
        match LIMITS.compare_exchange_weak(
            old,
            hard << 32 | soft,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(()),
            Err(now) => old = now,
        }
    }
}

/// The environment string that tells a started program the limits, which are a process's to inherit; `None` for the defaults,
/// which it starts with anyway. (Taken out of the environment again by the started program's start-up.)
pub fn limits_env() -> Option<Vec<u8>> {
    let (soft, hard) = limits();
    if (soft, hard) == (DEFAULT_SOFT as u64, HARD_LIMIT as u64) {
        return None;
    }
    Some(alloc::format!("{LIMITS_ENV}={soft}:{hard}").into_bytes())
}

/// Take the limits a parent passed on (`soft:hard`); anything else leaves the defaults.
pub fn inherit_limits(v: &[u8]) {
    let parsed = core::str::from_utf8(v).ok().and_then(|v| {
        let (soft, hard) = v.split_once(':')?;
        Some((soft.parse::<u64>().ok()?, hard.parse::<u64>().ok()?))
    });
    if let Some((soft, hard)) = parsed {
        // (a hard limit above the library's own is not one: `set_limits` refuses it)
        let _ = set_limits(soft, hard);
    }
}

/// (a name of the library's own, so that no program's variable is taken for it)
pub const LIMITS_ENV: &str = "__OS_RLIMIT_NOFILE";

/// The soft limit: one past the highest number a new descriptor may take.
fn limit() -> usize {
    limits().0 as usize
}

fn table_errno(e: fdtable::Error) -> c_int {
    match e {
        fdtable::Error::Full => 24,      // EMFILE
        fdtable::Error::OutOfRange => 9, // EBADF
        fdtable::Error::Busy => 16,      // EBUSY
        fdtable::Error::NoMemory => 12,  // ENOMEM
    }
}

/// A standard stream or a pipe's end: the handle of a socket, closed with the last descriptor if `owned` (a `pipe` end; the
/// startup message's own streams are not).
pub struct Stream {
    h: u64,
    owned: bool,
    tty: bool,
    /// What `poll` and epoll see it as, and whether it is an end of a `socketpair`.
    kind: Kind,
    pair: bool,
    /// Its number among the open descriptions ([`crate::poll::next_uid`]).
    uid: u64,
    /// `O_NONBLOCK`.
    nonblock: AtomicBool,
    /// `shutdown` of a `socketpair`'s end.
    shut_rd: AtomicBool,
    shut_wr: AtomicBool,
    /// The sets to tell of what no signal says (the terminal's read-ahead, `shutdown`).
    watchers: Mutex<Watchers>,
}

impl Stream {
    pub fn uid(&self) -> u64 {
        self.uid
    }

    pub fn watch(&self, set: &Weak<crate::poll::Set>) {
        self.watchers.lock().add(set);
    }

    /// `news`: an `EPOLLET` registration is told ([`crate::poll::tell`]).
    fn changed(&self, news: bool) {
        let sets = self.watchers.lock().list();
        crate::poll::tell(sets, self.uid, news);
    }

    /// What `poll` and epoll are told of it, asked for `want`.
    pub fn look(&self, want: i16) -> Look {
        let local = Local {
            shut_rd: self.shut_rd.load(Ordering::Relaxed),
            shut_wr: self.shut_wr.load(Ordering::Relaxed),
            failed: false,
            pending: self.tty && !PENDING.lock().is_empty(),
        };
        let signals = rt::sys::object_signals(self.h).a1 as u32;
        Look {
            now: sockshim::events(self.kind, signals, local),
            always: sockshim::events(self.kind, 0, local),
            watch: alloc::vec![Watch {
                object: self.h,
                mask: sockshim::signals_to_watch(self.kind, want, local),
            }],
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.owned {
            rt::sys::handle_close(self.h);
        }
    }
}

/// An open file: a connection to its server, and what `open` said.
pub struct File {
    ch: u64,
    /// The absolute components of the path this was opened by: `openat` resolves relative to it, `..` included (a descriptor
    /// with no path cannot be the base of a path that climbs).
    path: Option<pathres::Comps>,
    readable: bool,
    writable: bool,
    append: AtomicBool,
    pos: Mutex<Pos>,
    /// The file's data: [`UNASKED`], [`NONE`], or the address of a boxed [`Direct`], set once.
    direct: AtomicUsize,
    /// The stream its server gave (STR9), 0 for none: the description's offset and its append mode are the stream's, and `pos`, `direct` and `append` are not used.
    stream: u64,
}

/// [`File::direct`]: not asked for yet, and the server has none to give.
const UNASKED: usize = 0;
const NONE: usize = 1;

/// Where a description's offset is.
struct Pos {
    /// The offset, while it is this process's own.
    off: u64,
    /// Once the description has been through a `fork`: the slot of the shared description that holds the offset (S11-FORK);
    /// [`OWN`] before.
    shared: u32,
}

/// Not a slot of the shared descriptions.
const OWN: u32 = u32::MAX;

impl File {
    fn new(
        ch: u64,
        path: Option<pathres::Comps>,
        off: u64,
        append: bool,
        readable: bool,
        writable: bool,
        stream: u64,
    ) -> File {
        File {
            ch,
            path,
            readable,
            writable,
            append: AtomicBool::new(append),
            pos: Mutex::new(Pos { off, shared: OWN }),
            direct: AtomicUsize::new(UNASKED),
            stream,
        }
    }

    /// The stream's state, or the status.
    fn stream_info(&self) -> Result<rt::abi::info::StreamInfo, i32> {
        let mut buf = [0u8; rt::abi::info::StreamInfo::BYTES];
        let r = rt::sys::object_get_info(self.stream, rt::abi::info::STREAM, &mut buf);
        if r.status != 0 {
            return Err(stream_err(r.status));
        }
        Ok(rt::abi::info::StreamInfo::from_bytes(&buf))
    }

    /// Fill `out` from `off` (`AT_SEEK`: the stream's own offset, which moves): how much was read, short only at the file's end (**a call that moves nothing**) or at a failure after bytes
    /// (`Err` only if nothing was read). **It goes on after a short count** (STR26, item 6's reason): the kernel ends a read short where a page a server owes has to be waited for and bytes have moved, so a short count is not the end. One call when it is enough; a call that is interrupted is the caller's.
    fn stream_read(&self, off: u64, out: &mut [u8]) -> Result<usize, i32> {
        let mut done = 0;
        while done < out.len() {
            let rest = &mut out[done..];
            let at = if off == rt::abi::stream::AT_SEEK {
                off
            } else {
                off + done as u64
            };
            let r = rt::sys::stream_xfer(self.stream, false, rest.as_mut_ptr(), rest.len(), at);
            if r.status != 0 {
                return if done == 0 {
                    Err(stream_err(r.status))
                } else {
                    Ok(done)
                };
            }
            // (never more than was asked: the count is the kernel's; a call that moves nothing is the end)
            let k = r.a1.min(rest.len());
            if k == 0 {
                break;
            }
            done += k;
        }
        Ok(done)
    }

    /// Write `data` at `off` (`AT_SEEK`: the stream's own, or the end when it appends): how much was written, whatever the kernel took before it stopped
    /// (`Err` only if nothing was). **It goes on after a short write** (STR26, item 6) until all is written or a call moves nothing or fails: the kernel ends a write short where the server gave its leave in part and refused the
    /// rest, or took it back, and a program that does not look at the count (most do not) would lose the rest. An append that is larger than the server allows at once is then several appends, each whole; one the server
    /// allows at once is one.
    fn stream_write(&self, off: u64, data: &[u8]) -> Result<usize, i32> {
        let mut done = 0;
        // (STR10: a write the server's budget refused, or the job's limit with the server able to help, asks the server to make room and is made again: `rt::fs::Room`)
        let mut room = rt::fs::Room::new();
        while done < data.len() {
            let rest = &data[done..];
            let at = if off == rt::abi::stream::AT_SEEK {
                off
            } else {
                off + done as u64
            };
            let r =
                rt::sys::stream_xfer(self.stream, true, rest.as_ptr() as *mut u8, rest.len(), at);
            if r.status != 0 {
                match room.after(self.ch, self.stream, r.status, r.a2, at, rest.len()) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(e) => {
                        return if done == 0 {
                            Err(stream_err(e.status()))
                        } else {
                            Ok(done)
                        }
                    }
                }
                return if done == 0 {
                    Err(stream_err(r.status))
                } else {
                    Ok(done)
                };
            }
            let k = r.a1.min(rest.len());
            // (a call that moved nothing ends it: the same call would answer the same)
            if k == 0 {
                break;
            }
            done += k;
            // (a short count is a partial success: the status that ended it comes with the next call; a failure of that call after bytes moved is the count)
        }
        Ok(done)
    }

    /// The file's data, asked for at the first use. Two threads may ask at once: one answer is kept and the other dropped (no lock).
    fn direct(&self) -> Option<&Direct> {
        let mut at = self.direct.load(Ordering::Acquire);
        if at == UNASKED {
            let got = Direct::attach(&mut conn(self.ch))
                .map_or(NONE, |d| Box::into_raw(Box::new(d)) as usize);
            at = match self.direct.compare_exchange(
                UNASKED,
                got,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => got,
                Err(theirs) => {
                    if got != NONE {
                        // SAFETY: the box just made, which nobody else was told of.
                        drop(unsafe { Box::from_raw(got as *mut Direct) });
                    }
                    theirs
                }
            };
        }
        // SAFETY: a value that is neither is a box leaked into the word, freed only by `drop` (which has the only reference to the file).
        (at != NONE).then(|| unsafe { &*(at as *const Direct) })
    }

    /// Fill `out` from `off`: how much was read, short only at the file's end (`Err` only if nothing was read).
    fn read_data(&self, off: u64, out: &mut [u8]) -> Result<usize, i32> {
        if self.stream != 0 {
            return self.stream_read(off, out);
        }
        let mut done = 0;
        if let Some(d) = self.direct() {
            while done < out.len() {
                match d.read(off + done as u64, &mut out[done..]) {
                    Ok(Some(0)) => return Ok(done),
                    Ok(Some(k)) => done += k,
                    Ok(None) => break,
                    Err(e) if done == 0 => return Err(e),
                    Err(_) => return Ok(done),
                }
            }
            if done == out.len() {
                return Ok(done);
            }
        }
        match read_at(self.ch, off + done as u64, &mut out[done..]) {
            Ok(k) => Ok(done + k),
            Err(e) if done == 0 => Err(e),
            Err(_) => Ok(done),
        }
    }

    /// Write `data` at `off`: how much was written (`Err` only if nothing was).
    fn write_data(&self, off: u64, data: &[u8]) -> Result<usize, i32> {
        if self.stream != 0 {
            return self.stream_write(off, data);
        }
        let done = match self.direct() {
            Some(d) if !data.is_empty() => d.write(off, data)?,
            _ => 0,
        };
        if done == data.len() {
            return Ok(done);
        }
        match write_at(self.ch, off + done as u64, &data[done..]) {
            Ok(k) => Ok(done + k),
            Err(e) if done == 0 => Err(e),
            Err(_) => Ok(done),
        }
    }

    /// The rights this description was opened with.
    fn rights(&self) -> u32 {
        (if self.readable { rights::READ } else { 0 })
            | (if self.writable { rights::WRITE } else { 0 })
    }

    /// Is every write made at the file's end (`O_APPEND`, or since a program was started with this description)?
    fn appends(&self) -> bool {
        if self.stream != 0 {
            return self
                .stream_info()
                .is_ok_and(|i| i.flags & rt::abi::stream::APPEND != 0);
        }
        // (held while the slot is looked at, so that it stays this description's: `release_all` skips a description in use)
        let p = self.pos.lock();
        self.append.load(Ordering::Relaxed)
            || (p.shared != OWN && shared_slot(p.shared).append.load(Ordering::SeqCst) != 0)
    }

    /// From now on every write is made at the file's end, by every process that shares the description: a `fork` child that
    /// starts a program with it says so for its parent too ([`stdio_for_child`]).
    fn set_append(&self) {
        if self.stream != 0 {
            let _ = self.set_append_mode(true);
            return;
        }
        let p = self.pos.lock();
        self.append.store(true, Ordering::Relaxed);
        if p.shared != OWN {
            let slot = shared_slot(p.shared);
            // (under the slot's lock: a sharer's write that is under way keeps the mode it began with)
            slot.lock();
            slot.append.store(1, Ordering::SeqCst);
            slot.unlock();
        }
    }

    /// `fcntl(F_SETFL)`'s `O_APPEND`: on or off. For a stream it is the stream's `APPEND` flag, which every holder of the stream sees; else this description's mode (off does
    /// not clear what a `fork` sibling's start of a program set in the shared slot: that mode is for good).
    fn set_append_mode(&self, on: bool) -> Result<(), i32> {
        if self.stream != 0 {
            let r = rt::sys::stream_set_flags(
                self.stream,
                if on { rt::abi::stream::APPEND } else { 0 },
            );
            return if r.status != 0 {
                Err(stream_err(r.status))
            } else {
                Ok(())
            };
        }
        if on {
            self.set_append();
        } else {
            let _p = self.pos.lock();
            self.append.store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Run `f` on the offset, atomically with respect to every other use of it: by this process's threads, and by the
    /// processes that share the description.
    fn with_pos<R>(&self, f: impl FnOnce(&mut u64) -> R) -> R {
        self.with_pos_append(|off, _| f(off))
    }

    /// [`File::with_pos`], with whether the description appends ([`File::appends`]) as of the same moment.
    fn with_pos_append<R>(&self, f: impl FnOnce(&mut u64, bool) -> R) -> R {
        let mut p = self.pos.lock();
        let append = self.append.load(Ordering::Relaxed);
        if p.shared == OWN {
            return f(&mut p.off, append);
        }
        let slot = shared_slot(p.shared);
        slot.lock();
        let mut off = slot.off.load(Ordering::SeqCst);
        let r = f(&mut off, append || slot.append.load(Ordering::SeqCst) != 0);
        slot.off.store(off, Ordering::SeqCst);
        slot.unlock();
        r
    }
}

impl Drop for File {
    /// The description goes: its hold on the shared description is given up (the slot is free at the last), then its connection closes.
    fn drop(&mut self) {
        let shared = self.pos.lock().shared;
        if shared != OWN {
            drop_hold(shared, true);
        }
        let d = *self.direct.get_mut();
        if d != UNASKED && d != NONE {
            // SAFETY: the box `direct` leaked into the word; nothing refers to the file any more.
            drop(unsafe { Box::from_raw(d as *mut Direct) });
        }
        if self.stream != 0 {
            rt::sys::handle_close(self.stream);
        }
        rt::sys::handle_close(self.ch);
    }
}

/// An open file description, as a descriptor holds it: a clone shares it.
#[derive(Clone)]
pub(crate) enum Entry {
    Stream(Arc<Stream>),
    File(Arc<File>),
    /// A socket (S9 step 6).
    Socket(crate::socket::SockRef),
    /// An epoll set (EPL1).
    Epoll(Arc<crate::poll::Set>),
    /// An eventfd, a timerfd or a signalfd (EPL2).
    Special(Arc<crate::fdkinds::Special>),
}

/// The process's table, and while a `vfork` child runs, the child's: the child is the thread that called `vfork`, which alone
/// sees it; every other thread goes on with the process's own.
struct Tables {
    own: Table<Entry>,
    vfork: Option<(usize, Table<Entry>)>,
}

impl core::ops::Deref for Tables {
    type Target = Table<Entry>;
    fn deref(&self) -> &Table<Entry> {
        match &self.vfork {
            Some((thread, child)) if *thread == crate::thread::owner_id() => child,
            _ => &self.own,
        }
    }
}

impl core::ops::DerefMut for Tables {
    fn deref_mut(&mut self) -> &mut Table<Entry> {
        match &mut self.vfork {
            Some((thread, child)) if *thread == crate::thread::owner_id() => child,
            _ => &mut self.own,
        }
    }
}

static FDS: Mutex<Tables> = Mutex::new(Tables {
    own: Table::new(),
    vfork: None,
});

/// The description behind `fd`, held for as long as the caller keeps it.
pub(crate) fn lookup(fd: c_int) -> Option<Entry> {
    FDS.lock().get(usize::try_from(fd).ok()?).cloned()
}

/// The open file behind `fd`.
fn file(fd: c_int) -> Option<Arc<File>> {
    match lookup(fd) {
        Some(Entry::File(f)) => Some(f),
        _ => None,
    }
}

fn stream(h: u64, owned: bool, tty: bool, kind: Kind, pair: bool) -> Entry {
    Entry::Stream(Arc::new(Stream {
        h,
        owned,
        tty,
        kind,
        pair,
        uid: crate::poll::next_uid(),
        nonblock: AtomicBool::new(false),
        shut_rd: AtomicBool::new(false),
        shut_wr: AtomicBool::new(false),
        watchers: Mutex::new(Watchers::new()),
    }))
}

/// Put `e` in the lowest free descriptor: its number, or the errno.
pub(crate) fn install(e: Entry) -> Result<c_int, c_int> {
    // (the guard is gone before a refused entry is dropped: a drop may talk to a server)
    let r = FDS.lock().insert(0, limit(), e);
    match r {
        Ok(fd) => Ok(fd as c_int),
        Err((why, e)) => {
            drop(e);
            Err(table_errno(why))
        }
    }
}

/// Put `e` at `fd`, whatever the limit (start-up).
fn install_at(fd: usize, e: Entry) {
    let old = FDS.lock().replace(fd, usize::MAX, e);
    drop(old);
}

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

/// What a standard stream is, from the rights of the handle it came as.
fn kind_of(have: u32) -> Kind {
    match (have & Rights::READ.0 != 0, have & Rights::WRITE.0 != 0) {
        (true, false) => Kind::PipeRead,
        (false, true) => Kind::PipeWrite,
        _ => Kind::Duplex,
    }
}

/// The rights a started program gets for the stream `h` of `kind`: all of this handle's, but for a pipe's end only those of
/// its way.
fn rights_for_child(h: u64, kind: Kind) -> u32 {
    let other_way = match kind {
        Kind::PipeRead => Rights::WRITE.0,
        Kind::PipeWrite => Rights::READ.0,
        _ => return Rights::SAME.0,
    };
    rt::sys::handle_basic(h).map_or(Rights::SAME.0, |b| b.rights as u32 & !other_way)
}

/// Install the three standard streams (handles 0 = absent).
pub fn init_std(stdin: u64, stdout: u64, stderr: u64, tty_in: bool, tty_out: bool) {
    for (i, h) in [stdin, stdout, stderr].into_iter().enumerate() {
        if h != 0 {
            // (the terminal: input on descriptor 0 when the shell said `STDIN=tty`, output on 1 and 2 for `STDOUT=tty`; the flag goes with
            // a duplicate)
            let tty = if i == 0 { tty_in } else { tty_out };
            // (a pipe's end is given with the right to read or to write, not both: the shell's pipelines, `stdio_for_child`)
            let kind = match rt::sys::handle_basic(h) {
                Ok(b) if !tty => kind_of(b.rights as u32),
                _ => Kind::Duplex,
            };
            install_at(i, stream(h, false, tty, kind, false));
        }
    }
}

/// The handle of a standard stream (descriptors 0-2 and what `dup` made of them), if `fd` is one.
pub fn stream_handle(fd: c_int) -> Option<u64> {
    match lookup(fd)? {
        Entry::Stream(s) => Some(s.h),
        _ => None,
    }
}

/// Put a socket in the lowest free descriptor.
pub fn install_socket(s: crate::socket::SockRef) -> Option<c_int> {
    // (the guard is gone before a refused entry is dropped: the drop talks to the stack)
    let r = FDS.lock().insert(0, limit(), Entry::Socket(s));
    r.ok().map(|fd| fd as c_int)
}

/// `dup` and `F_DUPFD`: the lowest free descriptor from `min` shares `fd`'s description.
pub fn dup_from(fd: c_int, min: usize) -> c_int {
    let mut t = FDS.lock();
    let Some(e) = usize::try_from(fd).ok().and_then(|i| t.get(i)).cloned() else {
        drop(t);
        errno::set(9);
        return -1;
    };
    let r = t.insert(min, limit(), e);
    drop(t);
    match r {
        Ok(n) => n as c_int,
        Err((why, e)) => {
            drop(e);
            errno::set(table_errno(why));
            -1
        }
    }
}

/// `dup2`: `to` shares `from`'s description (what was there is closed).
pub fn dup_to(from: c_int, to: c_int) -> c_int {
    let mut t = FDS.lock();
    let Some(e) = usize::try_from(from).ok().and_then(|i| t.get(i)).cloned() else {
        drop(t);
        errno::set(9);
        return -1;
    };
    if from == to {
        drop(t);
        return to;
    }
    let r = match usize::try_from(to) {
        Ok(to) => t.replace(to, limit(), e),
        Err(_) => Err((fdtable::Error::OutOfRange, e)),
    };
    drop(t);
    match r {
        Ok(old) => {
            if let Some(o) = &old {
                locks::closing(o);
            }
            drop(old);
            to
        }
        Err((why, e)) => {
            drop(e);
            errno::set(table_errno(why));
            -1
        }
    }
}

/// In a `fork` child: every epoll set is given a port of its own.
pub fn rebuild_sets() {
    let sets: Vec<Arc<crate::poll::Set>> = FDS
        .lock()
        .iter()
        .filter_map(|(_, e)| match e {
            Entry::Epoll(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    crate::poll::rebuild(sets);
}

/// The `socketpair` end behind `fd`, if it is one.
fn pair_of(fd: c_int) -> Option<Arc<Stream>> {
    match lookup(fd)? {
        Entry::Stream(s) if s.pair => Some(s),
        _ => None,
    }
}

/// `shutdown` of a `socketpair`'s end (`None`: `fd` is not one). `how` is one of `SHUT_RD`, `SHUT_WR`, `SHUT_RDWR`.
pub fn pair_shutdown(fd: c_int, how: c_int) -> Option<c_int> {
    let s = pair_of(fd)?;
    if !(0..=2).contains(&how) {
        errno::set(22);
        return Some(-1);
    }
    if how == 0 || how == 2 {
        s.shut_rd.store(true, Ordering::Relaxed);
    }
    if how >= 1 {
        rt::sys::socket_shutdown(s.h);
        s.shut_wr.store(true, Ordering::Relaxed);
    }
    s.changed(true);
    Some(0)
}

/// Is `fd` a `socketpair`'s end? (`send` and `recv` on one are `write` and `read`.)
pub fn is_pair(fd: c_int) -> bool {
    pair_of(fd).is_some()
}

/// `socketpair(AF_UNIX, SOCK_STREAM)`: the kernel's two-way socket, both ends. (`SOCK_CLOEXEC` says what is so anyway.)
#[no_mangle]
pub unsafe extern "C" fn socketpair(
    domain: c_int,
    kind: c_int,
    protocol: c_int,
    fds: *mut c_int,
) -> c_int {
    const AF_UNIX: c_int = 1;
    if domain != AF_UNIX {
        errno::set(97); // EAFNOSUPPORT
        return -1;
    }
    if kind & !(sockshim::SOCK_CLOEXEC | sockshim::SOCK_NONBLOCK) != sockshim::SOCK_STREAM
        || protocol != 0
    {
        errno::set(22);
        return -1;
    }
    let nonblock = kind & sockshim::SOCK_NONBLOCK != 0;
    let end = |h| {
        let e = stream(h, true, false, Kind::Duplex, true);
        if let Entry::Stream(s) = &e {
            s.nonblock.store(nonblock, Ordering::Relaxed);
        }
        e
    };
    two(fds, |a, b| (end(a), end(b)))
}

/// The socket behind `fd`: `Ok(None)` for a descriptor that is not a socket, `Err(())` for one that is not open.
pub fn socket_of(fd: c_int) -> Result<Option<crate::socket::SockRef>, ()> {
    match lookup(fd) {
        Some(Entry::Socket(s)) => Ok(Some(s)),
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
        ps::ARG_TOO_BIG => 7, // E2BIG: the arguments of a program to start are over ARG_MAX or MAX_ARG_STRLEN (LLIM3)
        ps::BAD_REQUEST => 22, // EINVAL
        ps::BAD_NAME => 84, // EILSEQ: a name that is not UTF-8 or has a control character (FS-SPEC F6)
        ps::SYMLINK | LOOP => 40, // ELOOP
        ps::BAD_TARGET => 22, // EINVAL: a link target the server refuses
        ps::DEADLOCK => 35, // EDEADLK: a lock wait that would close a circle of processes (STR13)
        ps::LOCK_BUSY => 11, // EAGAIN: a lock another process holds
        ps::LOCK_LIMIT => 37, // ENOLCK: the process holds or waits for as many locks as one may
        -3 => 13,           // EACCES
        -19 => 28,          // ENOSPC: NoSpace, a stream write that a full volume refused (STR10)
        -20 => 105, // ENOBUFS: Budget, a write the server's own budget of unwritten data refused (STR10)
        -9 => 27,   // EFBIG: TOO_BIG, a stream write past the largest size a file may have
        -14 => 4,   // EINTR: a stream call that a signal interrupted (no byte had moved)
        -10 => 16,  // EBUSY: BAD_STATE, memfsd's refusal of a truncate under a mapping (V4, T16)
        -5 | -15 => 12, // ENOMEM: NO_MEMORY and QUOTA (OD188)
        _ => 5,     // EIO
    }
}

/// A kernel status of a stream call, as a status `errno_of` knows: `InvalidArgs` (a seek before the start, past the limit) is the protocol's `BAD_REQUEST`, so `EINVAL`.
fn stream_err(status: i32) -> i32 {
    if status == Status::InvalidArgs.code() {
        ps::BAD_REQUEST
    } else if status == Status::Quota.code() {
        // (a write that the file's server refused for want of room in the account's quota, or the server's own job: the grant failed with the kernel's code)
        ps::QUOTA
    } else {
        status
    }
}

fn fail(status: impl Into<i32>) -> c_int {
    errno::set(errno_of(status.into()));
    -1
}

// ---- open file descriptions shared by a `fork` (S11-FORK) ----

/// Slots in one chunk of shared descriptions, chunk pointers in a page of the directory, and pages in the directory: 64 x 512 x 256 = 8,388,608
/// slots, eight times the hard limit on descriptors (OD408).
const PER_CHUNK: usize = 256;
const DIR_PTRS: usize = 4096 / core::mem::size_of::<usize>();
const DIR_PAGES: usize = 64;
const CHUNKS: usize = DIR_PAGES * DIR_PTRS;

/// One open file description's state that a `fork` parent and child share: its offset and the lock that makes a use of it
/// atomic, and how many processes hold it (0: the slot is free).
#[repr(C)]
struct Slot {
    refs: AtomicU32,
    /// Not 0 once a sharer started a program with the description: every write is at the end from then on ([`File::set_append`]).
    append: AtomicU32,
    off: AtomicU64,
    /// A robust process-shared mutex: a process that dies holding it does not strand the others.
    lock: UnsafeCell<crate::thread::Mutex_>,
}

// SAFETY: `lock` is reached only through the `pthread_mutex_*` calls, which are made for concurrent use; the rest is atomic.
unsafe impl Sync for Slot {}

/// The start of a chunk, in its own shared mapping: how many of its slots are taken (a hint for the search: the bits are the truth) and which.
/// A fresh zeroed chunk is all free. A slot's bit is set before its `refs` is 1 and cleared after its `refs` went to 0.
#[repr(C, align(8))]
struct Header {
    used: AtomicU32,
    taken: [AtomicU64; PER_CHUNK / 64],
}

const HEADER_BYTES: usize = 64;
const _: () = assert!(core::mem::size_of::<Header>() <= HEADER_BYTES);
const CHUNK_BYTES: usize =
    (HEADER_BYTES + PER_CHUNK * core::mem::size_of::<Slot>()).next_multiple_of(4096);

/// The directory of chunks: each entry a page (an anonymous private mapping of `DIR_PTRS` chunk pointers) made on demand, 0 for one not made.
/// A chunk is an anonymous mapping that `fork` maps into the child shared, not copied; 0 for one not made. A child has a copy of the directory
/// (its pages are private memory) that names the same chunks its parent had, and what either makes later is its own (and its children's).
static DIR: [AtomicUsize; DIR_PAGES] = [const { AtomicUsize::new(0) }; DIR_PAGES];

/// The slots given back by this process (taken after a `File`'s `pos` lock at most, never under `FDS` or a slot's lock, and only ever tried:
/// `claim_slot`, `drop_hold`), newest last: each is tried first by the next claim (another process of the family may have taken it,
/// which the slot's bit says). A refused `try_reserve` forgets the slot, which the wrap of the search finds again.
static FREED: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// The chunk of the last claim (the search starts there).
static HINT: AtomicUsize = AtomicUsize::new(0);

impl Slot {
    fn lock(&self) {
        // SAFETY: the mutex was made by `claim_slot` before the slot's index was stored anywhere.
        unsafe {
            match crate::thread::pthread_mutex_lock(self.lock.get()) {
                0 => {}
                // (EOWNERDEAD: a process was killed inside a call; the offset is one word, so there is nothing to repair)
                130 => {
                    crate::thread::pthread_mutex_consistent(self.lock.get());
                }
                // (going on without the lock would let two processes' calls run over each other with nobody told)
                e => panic!("a shared file offset's lock was refused: errno {e}"),
            }
        }
    }

    fn unlock(&self) {
        // SAFETY: as in `lock`; the caller holds it.
        unsafe {
            crate::thread::pthread_mutex_unlock(self.lock.get());
        }
    }
}

/// Chunk `c`'s header and slots, if it is made.
fn chunk(c: usize) -> Option<(&'static Header, &'static [Slot])> {
    let page = DIR[c / DIR_PTRS].load(Ordering::Acquire);
    if page == 0 {
        return None;
    }
    // SAFETY: a directory page is a mapping of `DIR_PTRS` zeroed words (valid `AtomicUsize`s) that is never unmapped.
    let base =
        unsafe { &*(page as *const [AtomicUsize; DIR_PTRS]) }[c % DIR_PTRS].load(Ordering::Acquire);
    if base == 0 {
        return None;
    }
    // SAFETY: a chunk is a mapping of `CHUNK_BYTES` zeroed bytes (a valid `Header` and `Slot` array after it) that is never unmapped.
    unsafe {
        Some((
            &*(base as *const Header),
            core::slice::from_raw_parts((base + HEADER_BYTES) as *const Slot, PER_CHUNK),
        ))
    }
}

fn shared_slot(i: u32) -> &'static Slot {
    let i = i as usize;
    let (_, slots) = chunk(i / PER_CHUNK).expect("a slot is in a chunk that was made");
    &slots[i % PER_CHUNK]
}

/// An anonymous mapping of `bytes` zeroed bytes (made shared with a child by `fork` or not: that is `fork`'s say).
fn map_zeroed(bytes: usize) -> Option<usize> {
    let me = crate::compat::my_process()?;
    let v = rt::sys::vmo_create((bytes / 4096) as u64);
    if v.status != 0 {
        return None;
    }
    let m = rt::sys::process_map_anywhere(me, v.a1 as u64, 0, bytes as u64, 3);
    rt::sys::handle_close(v.a1 as u64);
    (m.status == 0).then_some(m.a1 as usize)
}

/// Publish the mapping `new` as the word `at` if it is still 0: the word's value, with `new` unmapped if another thread was first.
fn publish(at: &AtomicUsize, new: usize, bytes: usize) -> usize {
    match at.compare_exchange(0, new, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => new,
        Err(winner) => {
            // (another thread made it meanwhile: theirs is the chunk)
            if let Some(me) = crate::compat::my_process() {
                rt::sys::process_unmap_range(me, new as u64, bytes as u64);
            }
            winner
        }
    }
}

/// Chunk `c`, made if it is not there (and the directory page that holds it): `false` when memory is refused.
fn make_chunk(c: usize) -> bool {
    if chunk(c).is_some() {
        return true;
    }
    let dir = &DIR[c / DIR_PTRS];
    let mut page = dir.load(Ordering::Acquire);
    if page == 0 {
        let Some(new) = map_zeroed(4096) else {
            return false;
        };
        page = publish(dir, new, 4096);
    }
    // SAFETY: as in `chunk`.
    let entry = &unsafe { &*(page as *const [AtomicUsize; DIR_PTRS]) }[c % DIR_PTRS];
    let Some(new) = map_zeroed(CHUNK_BYTES) else {
        return false;
    };
    publish(entry, new, CHUNK_BYTES);
    true
}

/// The pool of shared descriptions as `fdtable::claim` searches it.
struct Pool;

impl fdtable::Chunks for Pool {
    fn per_chunk(&self) -> usize {
        PER_CHUNK
    }
    fn chunks(&self) -> usize {
        CHUNKS
    }
    fn made(&self, c: usize) -> bool {
        chunk(c).is_some()
    }
    fn used(&self, c: usize) -> usize {
        chunk(c).map_or(PER_CHUNK, |(h, _)| h.used.load(Ordering::Relaxed) as usize)
    }
    fn try_in(&self, c: usize) -> Option<usize> {
        let (h, _) = chunk(c)?;
        for (w, word) in h.taken.iter().enumerate() {
            let mut cur = word.load(Ordering::Relaxed);
            while cur != !0 {
                let bit = (!cur).trailing_zeros();
                let was = word.fetch_or(1 << bit, Ordering::SeqCst);
                if was & (1 << bit) == 0 {
                    h.used.fetch_add(1, Ordering::SeqCst);
                    return Some(w * 64 + bit as usize);
                }
                // (another process took that bit first: the next clear one)
                cur = was | (1 << bit);
            }
        }
        None
    }
    fn try_slot(&self, i: usize) -> bool {
        let Some((h, _)) = chunk(i / PER_CHUNK) else {
            return false;
        };
        let k = i % PER_CHUNK;
        let was = h.taken[k / 64].fetch_or(1 << (k % 64), Ordering::SeqCst);
        if was & (1 << (k % 64)) != 0 {
            return false;
        }
        h.used.fetch_add(1, Ordering::SeqCst);
        true
    }
    fn make(&self, c: usize) -> bool {
        make_chunk(c)
    }
}

/// A free slot, taken (one hold: the caller's), its offset `off` and its lock new.
fn claim_slot(off: u64) -> Option<u32> {
    let i = fdtable::claim(&Pool, &HINT, || {
        FREED
            .try_lock()
            .and_then(|mut f| f.pop())
            .map(|i| i as usize)
    })? as u32;
    let s = shared_slot(i);
    s.refs.store(1, Ordering::SeqCst);
    s.off.store(off, Ordering::SeqCst);
    s.append.store(0, Ordering::SeqCst);
    // SAFETY: the slot was free and is ours; nobody else knows its index before the `fork` this is for. The attribute is a
    // local made by its own calls.
    unsafe {
        let mut a = core::mem::MaybeUninit::<crate::thread::MutexAttr>::uninit();
        crate::thread::pthread_mutexattr_init(a.as_mut_ptr());
        crate::thread::pthread_mutexattr_setpshared(a.as_mut_ptr(), 1);
        crate::thread::pthread_mutexattr_setrobust(a.as_mut_ptr(), 1);
        crate::thread::pthread_mutex_init(s.lock.get(), a.as_ptr());
    }
    Some(i)
}

/// Test hooks for `ctest limits` (the shell session's account refuses more than a few open files, so the pool is driven directly): claim a
/// shared-description slot (its index, or -1), and give one back (as the last holder's drop does).
#[no_mangle]
pub extern "C" fn __os_desc_claim() -> core::ffi::c_long {
    claim_slot(0).map_or(-1, |i| i as core::ffi::c_long)
}

#[no_mangle]
pub extern "C" fn __os_desc_release(slot: core::ffi::c_long) {
    if slot >= 0 {
        drop_hold(slot as u32, true);
    }
}

/// A holder gives up its hold on slot `i`: at the last, the slot is free (its bit goes, after its count is 0) and is remembered for the next
/// claim of this process.
fn drop_hold(i: u32, remember: bool) {
    let s = shared_slot(i);
    if s.refs.fetch_sub(1, Ordering::SeqCst) != 1 {
        return;
    }
    let (h, _) = chunk(i as usize / PER_CHUNK).expect("a slot is in a chunk that was made");
    let k = i as usize % PER_CHUNK;
    h.taken[k / 64].fetch_and(!(1 << (k % 64)), Ordering::SeqCst);
    // (saturating: a count a killed process left short never wraps and hides the chunk)
    let _ = h
        .used
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |u| u.checked_sub(1));
    // (only tried: `_exit` and a signal handler reach here, which must not wait on a lock the interrupted thread may hold; a slot not
    // remembered is found again by the search's wrap)
    if remember {
        if let Some(mut freed) = FREED.try_lock() {
            if freed.try_reserve(1).is_ok() {
                freed.push(i);
            }
        }
    }
}

/// The bases of the chunks of shared descriptions this process has, sorted (`fork` maps those into the child as the same memory). `None`:
/// memory is refused.
pub fn description_chunks() -> Option<Vec<u64>> {
    let mut all: Vec<u64> = Vec::new();
    for page in DIR.iter() {
        let page = page.load(Ordering::Acquire);
        if page == 0 {
            continue;
        }
        // SAFETY: as in `chunk`.
        for e in unsafe { &*(page as *const [AtomicUsize; DIR_PTRS]) } {
            let base = e.load(Ordering::Acquire);
            if base != 0 {
                all.try_reserve(1).ok()?;
                all.push(base as u64);
            }
        }
    }
    all.sort_unstable();
    Some(all)
}

/// Every open file description, each once however many descriptors share it.
fn files() -> Vec<Arc<File>> {
    let mut all: Vec<Arc<File>> = FDS
        .lock()
        .iter()
        .filter_map(|(_, e)| match e {
            // (a file with a stream has no offset of ours to share: its handles are the parent's objects in the child)
            Entry::File(f) if f.stream == 0 => Some(f.clone()),
            _ => None,
        })
        .collect();
    all.sort_unstable_by_key(|f| Arc::as_ptr(f) as usize);
    all.dedup_by(|a, b| Arc::ptr_eq(a, b));
    all
}

/// Before a `fork` takes its snapshot: every open file's offset moves into a shared description (chunks are made as needed), and the child's hold
/// on each is counted. `Err(errno)` with nothing the child needs undone; `fork_abort` takes the counts back if the child is not made after this.
pub fn fork_prepare() -> Result<(), c_int> {
    share_the_count()?;
    let files = files();
    for f in &files {
        let mut p = f.pos.lock();
        if p.shared == OWN {
            p.shared = claim_slot(p.off).ok_or(12)?;
        }
    }
    for f in &files {
        shared_slot(f.pos.lock().shared)
            .refs
            .fetch_add(1, Ordering::SeqCst);
    }
    // (the lock owners are held still from here to the child's start, so that the child's copy of them is whole: `fork_release` or `fork_abort` lets go)
    locks::fork_hold();
    Ok(())
}

/// The child was made: the lock owners the parent held across the snapshot are free.
pub fn fork_release() {
    locks::fork_release();
}

/// The child was not made: the counts `fork_prepare` took for it go back.
pub fn fork_abort() {
    locks::fork_release();
    for f in files() {
        let shared = f.pos.lock().shared;
        if shared != OWN {
            drop_hold(shared, true);
        }
    }
}

/// The process ends: its hold on every shared description is given up (the slots are free at the last holder; a process that is killed, or
/// that ends while another of its threads is inside a call on the description, leaks its holds, which costs a slot and nothing else).
pub fn release_all() {
    for f in files() {
        if let Some(mut p) = f.pos.try_lock() {
            if p.shared != OWN {
                let held = p.shared;
                let slot = shared_slot(held);
                p.off = slot.off.load(Ordering::SeqCst);
                if slot.append.load(Ordering::SeqCst) != 0 {
                    f.append.store(true, Ordering::Relaxed);
                }
                p.shared = OWN;
                drop_hold(held, false); // (ending: nothing to remember the slot for)
            }
        }
    }
}

/// In a `fork` child: sockets are not inherited (their state is a connection to the stack with buffers of this process's own); the descriptors go and
/// the child's handles to them are closed (dropping an endpoint only closes the closing process's handles, so the parent's connections go on).
pub fn forget_sockets() {
    let mut gone = Vec::new();
    {
        let mut t = FDS.lock();
        let sockets: Vec<usize> = t
            .iter()
            .filter_map(|(i, e)| matches!(e, Entry::Socket(_)).then_some(i))
            .collect();
        for i in sockets {
            gone.extend(t.take(i));
        }
    }
    for e in &gone {
        if let Entry::Socket(s) = e {
            // (not an abort: that would tell the stack, over the parent's connection)
            s.forget();
        }
    }
    drop(gone);
}

/// In the child: its descriptor table is its own.
pub fn fork_child() {
    // (the parent's lock owners are the parent's: the copies of their channels are closed, so that the parent's death still releases its locks)
    locks::fork_child();
    // (forked from inside a `vfork` child: its table is this process's only one. The other is forgotten and not dropped: its
    // descriptions were not passed to this process)
    let mut t = FDS.lock();
    if let Some((_, child)) = t.vfork.take() {
        core::mem::forget(core::mem::replace(&mut t.own, child));
    }
}

/// A view of a directory's connection for one call: `Fs` keeps no state a call needs but the connection, so views of one connection need no scheme of
/// request ids (the kernel gives each call its own reply, CALL2).
pub(crate) fn dir_view(h: u64) -> Fs {
    Fs::new(h)
}

/// A view of a file's connection for one call, so that threads use one description at once, each getting its own replies (`channel_call`), with no lock.
fn conn(ch: u64) -> Fs {
    Fs::new(ch)
}

/// What is queued with the servers for file data calls (a write's request, a read's reply, a directory's page) is charged to the
/// program's job, whose allowance for queued bytes (192 KiB, which also pays for its pipes and sockets) refuses what is over it. So
/// a data message is sized by what else is in flight: it takes what is free of [`DATA_BUDGET`], and never less than
/// [`DATA_FLOOR`]. No call waits for another's sake, and with the job's 128 threads all inside one the sum is about
/// 160 KiB. A call that was given less than it asked for is made again for the rest ([`read_at`], [`write_at`]). An append is
/// the exception: it cannot be made again for the rest, so it is never cut ([`append_at_end`]), and many long ones at once
/// can be over the job's allowance and be refused.
const DATA_BUDGET: usize = 64 * 1024;
const DATA_FLOOR: usize = 512;
/// What a message in flight costs beside its data (the kernel's and the protocol's headers, both ways).
const DATA_OVERHEAD: usize = 256;

/// The bytes in flight (a count, not a lock): this process's own word until it first forks, and from then on a word it shares with
/// every process forked from it, which are all in one job ([`share_the_count`]). A process killed inside a call leaves its share
/// counted: the others' messages get smaller, down to the floor.
static DATA_LOCAL: AtomicU64 = AtomicU64::new(0);
static DATA_SHARED: AtomicUsize = AtomicUsize::new(0);

fn data_queued() -> &'static AtomicU64 {
    match DATA_SHARED.load(Ordering::Acquire) {
        0 => &DATA_LOCAL,
        // SAFETY: the address of a word in a chunk of shared slots, which is never unmapped.
        p => unsafe { &*(p as *const AtomicU64) },
    }
}

/// Before a `fork` (the process has one thread, so nothing of its own is in flight): move the count into a slot the child shares.
fn share_the_count() -> Result<(), c_int> {
    if DATA_SHARED.load(Ordering::Acquire) == 0 {
        // (from nothing: a call still counting in this process's word, a `fork` from a signal's handler inside it, gives its
        // share back to that word and must not be in the shared one)
        let i = claim_slot(0).ok_or(12)?;
        DATA_SHARED.store(
            &shared_slot(i).off as *const AtomicU64 as usize,
            Ordering::Release,
        );
    }
    Ok(())
}

/// Make one data message of at most `want` bytes, never cut below `floor` of them: `call` is told how many, which is returned with its answer.
fn transfer<R>(want: usize, floor: usize, call: impl FnOnce(usize) -> R) -> (R, usize) {
    let queued = data_queued();
    let mut used = queued.load(Ordering::Relaxed);
    let (take, cost) = loop {
        let free = DATA_BUDGET.saturating_sub(used as usize + DATA_OVERHEAD);
        let take = want.min(free.max(floor)).min(CHUNK.max(floor));
        let cost = (take + DATA_OVERHEAD) as u64;
        match queued.compare_exchange_weak(used, used + cost, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => break (take, cost),
            Err(now) => used = now,
        }
    };
    let r = call(take);
    queued.fetch_sub(cost, Ordering::Relaxed);
    (r, take)
}

/// Fill `out` from `off`: how much was read, short only at the file's end (`Err` only if nothing was read).
fn read_at(ch: u64, off: u64, out: &mut [u8]) -> Result<usize, i32> {
    let mut done = 0;
    while done < out.len() {
        let rest = &mut out[done..];
        let (r, asked) = transfer(rest.len(), DATA_FLOOR, |n| {
            conn(ch).read_into(off + done as u64, &mut rest[..n])
        });
        match r {
            Ok(k) => {
                done += k.min(asked);
                if k < asked {
                    break;
                }
            }
            Err(e) if done == 0 => return Err(e.into()),
            Err(_) => break,
        }
    }
    Ok(done)
}

fn stop_of(s: rt::fs::Stopped) -> pathres::Stop {
    match s {
        rt::fs::Stopped::Link { consumed, target } => pathres::Stop::Symlink {
            consumed,
            target: target.to_vec(),
        },
        rt::fs::Stopped::Status(e) => pathres::Stop::Status(e.status()),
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

/// The bytes of the C string `p`, or `ENAMETOOLONG` when it is `PATH_MAX` (4096) bytes or more, NUL counted (IOL1: Linux's rule; no other
/// count or length is ours).
pub(crate) unsafe fn path_arg<'a>(p: *const c_char) -> Result<&'a [u8], c_int> {
    let b = core::ffi::CStr::from_ptr(p).to_bytes();
    if b.len() >= pathres::PATH_MAX {
        return Err(ENAMETOOLONG);
    }
    Ok(b)
}

/// `ENAMETOOLONG`.
const ENAMETOOLONG: c_int = 36;

// the C library's `PATH_MAX` is the wire's (pathres has no dependencies, so the two figures are held together here)
const _: () = assert!(pathres::PATH_MAX == proto::file::PATH_MAX);

/// The path argument `$p` (a C string), or `errno` set to `ENAMETOOLONG` and `return $ret`.
macro_rules! path_or {
    ($p:expr, $ret:expr) => {
        match path_arg($p) {
            Ok(b) => b,
            Err(e) => {
                errno::set(e);
                return $ret;
            }
        }
    };
}

pub const O_DIRECTORY: c_int = 0x10000;
pub const AT_FDCWD: c_int = -100;

#[no_mangle]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, _mode: c_int) -> c_int {
    open_bytes(path_or!(path, -1), flags)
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
    // (`O_APPEND` asks for no read right: a server that stores by stream appends in the stream's write, and `GETSIZE` and `APPEND` of one that sends no stream
    // take a writer; the right was added for finding the end by `GETSIZE`, which a writer may do since FS-SPEC)
    let mut f = 0u16;
    if flags & O_APPEND != 0 && r & rights::WRITE != 0 {
        f |= pf::APPEND;
    }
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
    // The number first, so that a full table refuses with nothing made or truncated; the server is asked with no lock held.
    let reserved = FDS.lock().reserve(limit());
    let slot = match reserved {
        Ok(s) => s,
        Err(e) => {
            errno::set(table_errno(e));
            return -1;
        }
    };
    match open_path(path, f, r) {
        Ok((mut fs, abs)) => {
            // an append stream starts at the end (so `ftell` is right before the first write)
            let off = if flags & O_APPEND != 0 {
                if fs.stream != 0 {
                    // (the stream's own offset: one call, and the length it answers is the stream's)
                    let r = rt::sys::stream_seek(fs.stream, rt::abi::stream::SEEK_END, 0);
                    if r.status != 0 {
                        fs.close();
                        FDS.lock().cancel(slot);
                        return fail(stream_err(r.status));
                    }
                    0
                } else {
                    fs.size().unwrap_or(0)
                }
            } else {
                0
            };
            let file = File::new(
                fs.ch,
                Some(abs),
                off,
                flags & O_APPEND != 0,
                access != O_WRONLY,
                access != O_RDONLY,
                fs.stream,
            );
            FDS.lock().fill(slot, Entry::File(Arc::new(file)));
            slot as c_int
        }
        Err(e) => {
            FDS.lock().cancel(slot);
            fail(e)
        }
    }
}

/// The path `path` names relative to the directory `dirfd` (`AT_FDCWD` or an absolute path: itself), for the `*at` calls. Only the path
/// given is bounded by `PATH_MAX` (`ENAMETOOLONG`); the path joined with the descriptor's is not, as on Linux (the wire's message
/// bounds it, and the server answers `NAME_TOO_LONG`). A relative path that climbs (`..`) works only from a descriptor that
/// remembers the path it was opened by.
pub unsafe fn resolve_at(dirfd: c_int, path: *const c_char) -> Result<alloc::vec::Vec<u8>, c_int> {
    let p = path_arg(path)?;
    let mut out = alloc::vec::Vec::new();
    if p.first() == Some(&b'/') || dirfd == AT_FDCWD {
        out.extend_from_slice(p);
    } else {
        let Some(f) = file(dirfd) else {
            return Err(9); // EBADF
        };
        let base = f.path.clone();
        let Some(base) = base else {
            return Err(13); // EACCES: no path to resolve from
        };
        out.extend_from_slice(&pathres::join_abs(&pathres::clamp(&base, p)));
    }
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
    let p = path_or!(path, -1);
    if p.first() == Some(&b'/') || dirfd == AT_FDCWD {
        return open_bytes(p, flags);
    }
    let Some(f) = file(dirfd) else {
        errno::set(9); // EBADF
        return -1;
    };
    let base = f.path.clone();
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
    let p = path_or!(path, -1);
    let opened = open_path(
        p,
        pf::DIRECTORY,
        rights::READ | rights::WRITE | rights::ENUMERATE | rights::CREATE,
    )
    .or_else(|_| open_path(p, pf::DIRECTORY, rights::READ | rights::ENUMERATE));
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
    let e = usize::try_from(fd).ok().and_then(|i| FDS.lock().take(i));
    match e {
        // (dropped with no lock held: the last descriptor of a description closes it; a call another thread is inside holds it
        // until that call ends)
        Some(e) => {
            // (POSIX: closing any descriptor of a file ends the process's record locks on it)
            locks::closing(&e);
            drop(e);
            0
        }
        None => {
            errno::set(9); // EBADF
            -1
        }
    }
}

/// A test's probe, called from inside `read` of a file, after the server's answer and while the call still holds what it holds
/// (LSC2: `ctest fdthreads` waits there for another thread's operations; null: no probe).
static READ_PROBE: core::sync::atomic::AtomicPtr<()> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

#[no_mangle]
pub extern "C" fn __os_fd_read_probe(f: Option<extern "C" fn()>) {
    READ_PROBE.store(
        f.map_or(core::ptr::null_mut(), |f| f as *mut ()),
        Ordering::SeqCst,
    );
}

fn read_probe() {
    let p = READ_PROBE.load(Ordering::Relaxed);
    if !p.is_null() {
        // SAFETY: only `__os_fd_read_probe` stores here, and only a `extern "C" fn()`.
        unsafe { core::mem::transmute::<*mut (), extern "C" fn()>(p)() }
    }
}

/// How often this process has taken the allocator's central lock (a test reads it).
#[no_mangle]
pub extern "C" fn __os_heap_central_takes() -> core::ffi::c_ulong {
    rt::heap::HEAP.central_takes() as core::ffi::c_ulong
}

#[no_mangle]
pub unsafe extern "C" fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize {
    let Some(entry) = lookup(fd) else {
        errno::set(9);
        return -1;
    };
    // (0 bytes of what can be read is 0; the wrong end of a pipe is refused first, and so are an eventfd, a timerfd and a signalfd,
    // which have no room for one record)
    let readable = match &entry {
        Entry::Stream(s) => s.kind != Kind::PipeWrite,
        Entry::Socket(_) => true,
        Entry::File(f) => f.readable,
        Entry::Epoll(_) | Entry::Special(_) => false,
    };
    if n == 0 && readable {
        return 0;
    }
    match entry {
        Entry::Epoll(_) => {
            errno::set(22);
            -1
        }
        Entry::Stream(s) => {
            if s.kind == Kind::PipeWrite {
                errno::set(9);
                return -1;
            }
            let h = s.h;
            if s.shut_rd.load(Ordering::Relaxed) {
                return read_shut(h, buf as *mut u8, n);
            }
            // A blocking stream read holds the handle, not the description: a signal's handler may `longjmp` out of it, which
            // would leave a held description open for good (a pipe whose end never closes).
            let dontwait = s.nonblock.load(Ordering::Relaxed);
            drop(s);
            read_stream(fd, h, buf as *mut u8, n, dontwait)
        }
        Entry::Socket(s) => {
            let out = core::slice::from_raw_parts_mut(buf as *mut u8, n);
            crate::socket::sock_recv(&s, out, false, None)
        }
        Entry::Special(s) => s.read(buf as *mut u8, n),
        Entry::File(f) => {
            if !f.readable {
                errno::set(9);
                return -1;
            }
            // (all that was asked, up to the file's end, as on Linux: `read_data` makes as many calls as that takes)
            let out = core::slice::from_raw_parts_mut(buf as *mut u8, n);
            if f.stream != 0 {
                // (the stream's offset is the description's: no lock of ours)
                return match f.stream_read(rt::abi::stream::AT_SEEK, out) {
                    Ok(k) => {
                        read_probe();
                        k as isize
                    }
                    Err(e) => fail(e) as isize,
                };
            }
            f.with_pos(|pos| match f.read_data(*pos, out) {
                Ok(k) => {
                    *pos += k as u64;
                    read_probe();
                    k as isize
                }
                Err(e) => fail(e) as isize,
            })
        }
    }
}

/// Write `data` at `off`, in pieces: how much was written (`Err` only if nothing was).
fn write_at(ch: u64, off: u64, data: &[u8]) -> Result<usize, i32> {
    let mut done = 0;
    while done < data.len() {
        let (r, sent) = transfer(data.len() - done, DATA_FLOOR, |n| {
            conn(ch).write(off + done as u64, &data[done..done + n])
        });
        match r {
            Ok(0) => break,
            // (never more than was sent: a server's count is not trusted)
            Ok(k) => done += k.min(sent),
            Err(e) if done == 0 => return Err(e.into()),
            Err(_) => break,
        }
    }
    Ok(done)
}

#[no_mangle]
pub unsafe extern "C" fn write(fd: c_int, buf: *const c_void, n: usize) -> isize {
    let data: &[u8] = if n == 0 {
        &[]
    } else {
        core::slice::from_raw_parts(buf as *const u8, n)
    };
    let Some(entry) = lookup(fd) else {
        errno::set(9);
        return -1;
    };
    match entry {
        Entry::Epoll(_) => {
            errno::set(22);
            -1
        }
        Entry::Stream(s) => {
            if s.kind == Kind::PipeRead {
                errno::set(9);
                return -1;
            }
            let (h, shut) = (s.h, s.shut_wr.load(Ordering::Relaxed));
            let dontwait = s.nonblock.load(Ordering::Relaxed);
            drop(s); // (as in `read`)
            write_stream(h, shut, data, false, dontwait)
        }
        Entry::Socket(s) => crate::socket::send_signalling(s, data, false, None, false),
        Entry::Special(s) => s.write(data),
        Entry::File(f) => {
            if !f.writable {
                errno::set(9);
                return -1;
            }
            if f.stream != 0 {
                // (at the stream's offset, or at its end when it appends: the kernel decides under its own lock)
                return match f.stream_write(rt::abi::stream::AT_SEEK, data) {
                    Ok(k) => k as isize,
                    Err(e) => fail(e) as isize,
                };
            }
            f.with_pos_append(|pos, append| {
                let written = if append {
                    append_at_end(f.ch, data)
                } else {
                    f.write_data(*pos, data).map(|k| (k, *pos + k as u64))
                };
                match written {
                    Ok((k, end)) => {
                        *pos = end;
                        k as isize
                    }
                    Err(e) => fail(e) as isize,
                }
            })
        }
    }
}

/// A read after `SHUT_RD`: what is queued, then the end; nothing is waited for (one call, so that two readers cannot both see the
/// last byte and one then sleep).
unsafe fn read_shut(h: u64, buf: *mut u8, n: usize) -> isize {
    let r = rt::sys::socket_read(h, buf, n.min(CHUNK));
    match r.status() {
        Some(Status::Ok) => r.a1 as isize,
        Some(Status::NoMemory) => {
            errno::set(12);
            -1
        }
        _ => 0,
    }
}

/// Write to a stream's handle; `shut` is that `shutdown` was made here, `nosignal` is `MSG_NOSIGNAL`.
fn write_stream(h: u64, shut: bool, data: &[u8], nosignal: bool, dontwait: bool) -> isize {
    let r = if shut {
        if !nosignal {
            crate::sig::sigpipe();
        }
        Err(32) // EPIPE
    } else {
        crate::sig::stream_write(h, data, nosignal, dontwait)
    };
    match r {
        Ok(w) => w as isize,
        Err(e) => {
            errno::set(e); // EPIPE, or EINTR when a signal's handler ran
            -1
        }
    }
}

/// `send` on a `socketpair`'s end (`None`: `fd` is not one).
pub fn pair_send(fd: c_int, data: &[u8], nosignal: bool, dontwait: bool) -> Option<isize> {
    let s = pair_of(fd)?;
    let (h, shut) = (s.h, s.shut_wr.load(Ordering::Relaxed));
    let dontwait = dontwait || s.nonblock.load(Ordering::Relaxed);
    drop(s); // (as in `read`)
    Some(write_stream(h, shut, data, nosignal, dontwait))
}

/// `recv` on a `socketpair`'s end (`None`: `fd` is not one).
pub unsafe fn pair_recv(fd: c_int, buf: *mut u8, n: usize, dontwait: bool) -> Option<isize> {
    let s = pair_of(fd)?;
    if n == 0 {
        return Some(0);
    }
    let h = s.h;
    if s.shut_rd.load(Ordering::Relaxed) {
        return Some(read_shut(h, buf, n));
    }
    let dontwait = dontwait || s.nonblock.load(Ordering::Relaxed);
    drop(s); // (as in `read`)
    Some(read_stream(fd, h, buf, n, dontwait))
}

/// `writev` to a file, at one hold of the position, so that the mode looked at is the mode written in (`None`: `fd` is not a file). Appending, the
/// parts are one `write`, gathered so that nobody's append falls between them; else they are written one after the other.
pub(crate) fn writev_file<'a>(
    fd: c_int,
    n: usize,
    part: impl Fn(usize) -> &'a [u8],
) -> Option<isize> {
    let Some(Entry::File(f)) = lookup(fd) else {
        return None;
    };
    if !f.writable {
        errno::set(9);
        return Some(-1);
    }
    if f.stream != 0 {
        // one `stream_writev` for all the parts: atomic with respect to the offset and to an append, and no copy
        let mut iov: Vec<[u64; 2]> = Vec::new();
        if iov.try_reserve(n).is_err() {
            errno::set(12);
            return Some(-1);
        }
        for i in 0..n {
            let p = part(i);
            if !p.is_empty() {
                iov.push([p.as_ptr() as u64, p.len() as u64]);
            }
        }
        if iov.is_empty() {
            return Some(0);
        }
        // (STR26, item 6: it goes on after a short count, as `stream_write` does, until all is written or a call moves nothing or fails: the kernel ends a write short where the server gave its leave in part)
        let total: u64 = iov.iter().map(|p| p[1]).sum();
        let mut done = 0u64;
        // (STR10: asks the server to make room after a refusal that says it can, and writes again, as `stream_write` does)
        let mut room = rt::fs::Room::new();
        while done < total {
            // (the parts that are left: the first of them cut at what went)
            let mut skip = done;
            let mut rest: Vec<[u64; 2]> = Vec::new();
            if rest.try_reserve(iov.len()).is_err() {
                if done == 0 {
                    errno::set(12);
                    return Some(-1);
                }
                break;
            }
            for p in &iov {
                if skip >= p[1] {
                    skip -= p[1];
                } else {
                    rest.push([p[0] + skip, p[1] - skip]);
                    skip = 0;
                }
            }
            let args = [
                rt::abi::stream::ARGS_V1,
                rest.as_ptr() as u64,
                rest.len() as u64,
                rt::abi::stream::AT_SEEK,
            ];
            let r = rt::sys::stream_writev(f.stream, args.as_ptr(), rt::abi::stream::ARGS_BYTES);
            if r.status != 0 {
                match room.after(
                    f.ch,
                    f.stream,
                    r.status,
                    r.a2,
                    rt::abi::stream::AT_SEEK,
                    (total - done) as usize,
                ) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(e) => {
                        if done == 0 {
                            return Some(fail(stream_err(e.status())) as isize);
                        }
                        break;
                    }
                }
                if done == 0 {
                    return Some(fail(stream_err(r.status)) as isize);
                }
                break;
            }
            // (a call that moved nothing ends it: the same call would answer the same)
            if r.a1 == 0 {
                break;
            }
            done += (r.a1 as u64).min(total - done);
        }
        return Some(done as isize);
    }
    Some(f.with_pos_append(|pos, append| {
        if append {
            let mut all = Vec::new();
            for i in 0..n {
                // (more than one write takes is not copied: the count says how much went)
                let p = part(i);
                let p = &p[..p.len().min(MAX_IO - all.len())];
                if all.try_reserve(p.len()).is_err() {
                    errno::set(12);
                    return -1;
                }
                all.extend_from_slice(p);
            }
            return match append_at_end(f.ch, &all) {
                Ok((k, end)) => {
                    *pos = end;
                    k as isize
                }
                Err(e) => fail(e) as isize,
            };
        }
        let mut total = 0;
        for i in 0..n {
            let p = part(i);
            if p.is_empty() {
                continue;
            }
            match f.write_data(*pos, p) {
                Ok(k) => {
                    *pos += k as u64;
                    total += k;
                    if k < p.len() {
                        break;
                    }
                }
                Err(e) if total == 0 => return fail(e) as isize,
                Err(_) => break,
            }
        }
        total as isize
    }))
}

/// `O_APPEND`: the server writes at the end as it finds it, so that no other process's write falls between. (how much, the offset after it).
/// One `write` is one `APPEND`, whatever else is in flight: the piece is never cut to fit [`DATA_BUDGET`], and a second piece is never sent, so
/// nobody's append lands inside it. A message holds [`MAX_IO`] bytes: a longer write says that many went (a short count). What the job's
/// allowance for queued bytes will not take is refused, and nothing is written. A server with no `APPEND` is asked for the size and written to
/// (two requests).
fn append_at_end(ch: u64, data: &[u8]) -> Result<(usize, u64), i32> {
    let n = data.len().min(MAX_IO);
    // (an empty write moves the offset to the end too)
    let (r, _) = transfer(n, n, |n| conn(ch).append(&data[..n]));
    match r {
        // (never more than was sent: a server's count is not trusted)
        Ok((k, at)) => Ok((k.min(n), at.saturating_add(k.min(n) as u64))),
        Err(e) if e == ps::BAD_REQUEST || e == rt::abi::status::Status::NotSupported.code() => {
            let at = conn(ch).size()?;
            let k = write_at(ch, at, &data[..n])?;
            Ok((k, at + k as u64))
        }
        Err(e) => Err(e.into()),
    }
}

/// `pread`: read at `off` of a file without moving the descriptor's offset (`ESPIPE` for a stream or a socket).
#[no_mangle]
pub unsafe extern "C" fn pread(fd: c_int, buf: *mut c_void, n: usize, off: c_long) -> isize {
    if off < 0 {
        errno::set(22);
        return -1;
    }
    match lookup(fd) {
        Some(Entry::File(f)) => {
            if !f.readable {
                errno::set(9);
                return -1;
            }
            if n == 0 {
                return 0;
            }
            let out = core::slice::from_raw_parts_mut(buf as *mut u8, n);
            match f.read_data(off as u64, out) {
                Ok(k) => k as isize,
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
    match lookup(fd) {
        Some(Entry::File(f)) => {
            if !f.writable {
                errno::set(9);
                return -1;
            }
            match f.write_data(off as u64, data) {
                Ok(k) => k as isize,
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

pub const SEEK_SET: c_int = 0;
pub const SEEK_CUR: c_int = 1;
pub const SEEK_END: c_int = 2;

#[no_mangle]
pub extern "C" fn lseek(fd: c_int, off: c_long, whence: c_int) -> c_long {
    let Some(f) = file(fd) else {
        errno::set(if fd < 3 { 29 } else { 9 }); // ESPIPE / EBADF
        return -1;
    };
    if f.stream != 0 {
        if !(SEEK_SET..=SEEK_END).contains(&whence) {
            errno::set(22);
            return -1;
        }
        // (the kernel's seek: from the stream's own offset or its content size, under its lock)
        let r = rt::sys::stream_seek(f.stream, whence as u64, off as i64);
        return if r.status != 0 {
            fail(stream_err(r.status)) as c_long
        } else {
            r.a1 as c_long
        };
    }
    f.with_pos(|pos| {
        let base = match whence {
            SEEK_SET => 0,
            SEEK_CUR => *pos as i64,
            SEEK_END => match conn(f.ch).size() {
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
                *pos = p as u64;
                p as c_long
            }
            None => {
                errno::set(22);
                -1
            }
        }
    })
}

/// `ftruncate`: set the size of an open file (the server grows with zeros or cuts).
#[no_mangle]
pub extern "C" fn ftruncate(fd: c_int, len: c_long) -> c_int {
    let Some(f) = file(fd) else {
        errno::set(22);
        return -1;
    };
    if !f.writable || len < 0 {
        errno::set(22);
        return -1;
    }
    match conn(f.ch).set_size(len as u64) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

/// `fsync` and `fdatasync`: the server's `SYNC` (the file system commits what the connection wrote: FS-SPEC F4); a standard stream or
/// a socket has nothing to commit.
#[no_mangle]
pub extern "C" fn fsync(fd: c_int) -> c_int {
    match lookup(fd) {
        Some(Entry::File(f)) => match conn(f.ch).sync() {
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

/// One entry of [`dir_entries`]: its name, whether it is a directory, whether it is a link and its id.
pub type DirEntryInfo = (Vec<u8>, bool, bool, u64);

/// The entries of a directory, read whole when it is opened: `(name, is_dir, is_link, id)` (the id is the node's on its server, the `st_ino` of the same
/// file, or 0). `Err` is an errno.
pub fn dir_entries(path: &[u8]) -> Result<Vec<DirEntryInfo>, c_int> {
    // (`opendir` and `glob` give a path like any other call: `PATH_MAX` bytes or more is `ENAMETOOLONG`)
    if path.len() >= pathres::PATH_MAX {
        return Err(ENAMETOOLONG);
    }
    match open_path(path, pf::DIRECTORY, rights::READ | rights::ENUMERATE) {
        Ok((mut fs, _)) => {
            let mut all: Vec<DirEntryInfo> = Vec::new();
            let r = loop {
                let cookie = all.last().map(|e| e.0.clone()).unwrap_or_default();
                // (a page is a reply like a read's, and is sized like one)
                match transfer(CHUNK, DATA_FLOOR, |n| fs.read_dir_page(&cookie, n)).0 {
                    Ok(page) if page.is_empty() => break Ok(()),
                    Ok(page) => all.extend(
                        page.into_iter()
                            .map(|e| (e.name.to_vec(), e.is_dir, e.is_link, e.id)),
                    ),
                    Err(e) => break Err(errno_of(e.status())),
                }
            };
            fs.close();
            r.map(|()| all)
        }
        Err(e) => Err(errno_of(e)),
    }
}

/// What a started program gets for its standard stream `fd` (spawn, `spawn.rs`): a handle, and the marker to put in its environment
/// (`STDIN`, `STDOUT` or `STDERR`): `tty` for the terminal the program was started on, `file:<mode>:<offset>` for a file (the
/// program gets a connection of its own to it: mode bit 1 readable, 2 writable, 3 append), nothing for a socket. A file that is
/// shared this way is written at its end from then on, by both sides: a writer's position is not shared, and an append is.
///
/// A file with a stream (STR9) gets, besides its connection, a duplicate of **the same stream** (the third of the answer, 0 for none): the offset and the append mode are
/// then shared for real, so the file is not made an append file for it and the marker's offset is 0 (the mode says what the program may do, the stream's flags how it writes).
pub fn stdio_for_child(fd: c_int) -> Option<(u64, Option<alloc::string::String>, u64)> {
    match lookup(fd)? {
        Entry::Stream(s) => {
            let d = rt::sys::handle_duplicate(s.h, rights_for_child(s.h, s.kind));
            if d.status != 0 {
                return None;
            }
            Some((
                d.a1 as u64,
                s.tty.then(|| alloc::string::String::from("tty")),
                0,
            ))
        }
        Entry::File(f) if f.stream != 0 => {
            let c = conn(f.ch).clone_conn_bare(f.rights()).ok()?;
            // (the clone is the connection only, with no stream made for it; the child is given this file's stream, whose offset it shares)
            let d = rt::sys::handle_duplicate(f.stream, Rights::SAME.0);
            if d.status != 0 {
                rt::sys::handle_close(c.ch);
                return None;
            }
            let mode = u8::from(f.readable) << 1 | u8::from(f.writable) << 2;
            Some((c.ch, Some(alloc::format!("file:{mode}:0")), d.a1 as u64))
        }
        Entry::File(f) => {
            let c = conn(f.ch).clone_conn_bare(f.rights()).ok()?;
            let mode =
                u8::from(f.readable) << 1 | u8::from(f.writable) << 2 | u8::from(f.writable) << 3;
            if f.writable {
                f.set_append();
            }
            let off = f.with_pos(|p| *p);
            Some((c.ch, Some(alloc::format!("file:{mode}:{off}")), 0))
        }
        _ => None,
    }
}

/// A started program's standard stream that is a file: replace the socket entry `init_std` made.
///
/// `stream` is the stream the starter gave with it (STR9; 0 for none): the offset and the append mode are its.
pub fn init_file_std(fd: c_int, handle: u64, mode: u8, off: u64, stream: u64) {
    let Some(slot) = usize::try_from(fd).ok().filter(|&i| i < 3) else {
        return;
    };
    let file = File::new(
        handle,
        None,
        off,
        mode & 8 != 0,
        mode & 2 != 0,
        mode & 4 != 0,
        stream,
    );
    install_at(slot, Entry::File(Arc::new(file)));
}

/// `pipe`: a connected pair of stream sockets; `fds[0]` is the end to read and `fds[1]` the end to write (the kernel's sockets are
/// two-way, so a pipe is one used one way).
#[no_mangle]
pub unsafe extern "C" fn pipe(fds: *mut c_int) -> c_int {
    two(fds, |a, b| {
        (
            stream(a, true, false, Kind::PipeRead, false),
            stream(b, true, false, Kind::PipeWrite, false),
        )
    })
}

/// A connected pair of the kernel's sockets, each end made a description by `make`, in the two lowest free descriptors.
unsafe fn two(fds: *mut c_int, make: impl FnOnce(u64, u64) -> (Entry, Entry)) -> c_int {
    let c = rt::sys::socket_create();
    if c.status != 0 {
        errno::set(24);
        return -1;
    }
    let (a, b) = make(c.a1 as u64, c.a2 as u64);
    let mut t = FDS.lock();
    let r = match t.insert(0, limit(), a) {
        Ok(r) => r,
        Err((why, a)) => {
            drop(t);
            drop((a, b));
            errno::set(table_errno(why));
            return -1;
        }
    };
    match t.insert(0, limit(), b) {
        Ok(w) => {
            drop(t);
            *fds = r as c_int;
            *fds.add(1) = w as c_int;
            0
        }
        Err((why, b)) => {
            let a = t.take(r);
            drop(t);
            drop((a, b));
            errno::set(table_errno(why));
            -1
        }
    }
}

/// While a `vfork` child runs (`spawn.rs`), it has a descriptor table of its own, whose descriptors share its parent's
/// descriptions (POSIX): what it closes or redirects (`dup2` of a pipe onto 1, the usual step before `exec`) does not touch its
/// parent's table ([`Tables`]).
pub fn vfork_enter() {
    let mut t = FDS.lock();
    // (with no room for a copy the child has no descriptors but what it opens; its parent's table is safe either way)
    let child = t.own.duplicate().unwrap_or_default();
    let old = t.vfork.replace((crate::thread::owner_id(), child));
    drop(t);
    drop(old);
}

pub fn vfork_leave() {
    let child = FDS.lock().vfork.take();
    drop(child);
}

/// `fcntl`: `F_DUPFD` on a stream; the descriptor flags a socket supports (`O_NONBLOCK`); other descriptors answer the harmless
/// defaults.
#[no_mangle]
pub extern "C" fn fcntl(fd: c_int, cmd: c_int, arg: usize) -> c_int {
    // F_GETLK, F_SETLK, F_SETLKW (STR13): record locks held through the file's server (`locks.rs`); `arg` is the pointer to the `struct flock`.
    if (5..=7).contains(&cmd) {
        return locks::fcntl_lock(fd, cmd, arg);
    }
    if cmd == 0 || cmd == 1030 {
        // F_DUPFD, F_DUPFD_CLOEXEC: the lowest free descriptor from `arg`
        let min = arg as c_int;
        if min < 0 || min as usize >= limit() {
            errno::set(if lookup(fd).is_some() { 22 } else { 9 });
            return -1;
        }
        return dup_from(fd, min as usize);
    }
    match lookup(fd) {
        Some(Entry::Socket(s)) => crate::socket::sock_fcntl(&s, cmd, arg as c_int),
        Some(Entry::Stream(s)) => stream_fcntl(&s, cmd, arg as c_int),
        Some(Entry::Special(s)) => s.fcntl(cmd, arg as c_int),
        Some(Entry::File(f)) => match cmd {
            // F_GETFL: the access mode the file was opened with, and `O_APPEND` while it appends (the stream's flag, or the description's)
            3 => {
                (match (f.readable, f.writable) {
                    (true, false) => O_RDONLY,
                    (false, true) => O_WRONLY,
                    _ => O_RDWR,
                }) | if f.appends() { O_APPEND } else { 0 }
            }
            // F_SETFL: `O_APPEND` on or off (the other status flags are ignored, as before)
            4 => match f.set_append_mode(arg as c_int & O_APPEND != 0) {
                Ok(()) => 0,
                Err(e) => fail(e),
            },
            1 | 2 => 0,
            _ => fail(-4),
        },
        Some(_) => match cmd {
            1..=4 => 0,
            _ => fail(-4),
        },
        None => {
            errno::set(9);
            -1
        }
    }
}

/// `fcntl` on a standard stream, a pipe's end or a `socketpair`'s: the access mode and `O_NONBLOCK`.
fn stream_fcntl(s: &Stream, cmd: c_int, arg: c_int) -> c_int {
    const O_NONBLOCK: c_int = 0o4000;
    match cmd {
        3 => {
            let mode = match s.kind {
                Kind::PipeRead => O_RDONLY,
                Kind::PipeWrite => O_WRONLY,
                _ => O_RDWR,
            };
            let nonblock = s.nonblock.load(Ordering::Relaxed);
            mode | if nonblock { O_NONBLOCK } else { 0 }
        }
        4 => {
            s.nonblock.store(arg & O_NONBLOCK != 0, Ordering::Relaxed);
            0
        }
        1 | 2 => 0, // F_GETFD / F_SETFD
        _ => fail(-4),
    }
}

/// Is `fd` a terminal (the one this program was started on, or a duplicate of it)?
pub fn is_tty(fd: c_int) -> bool {
    matches!(lookup(fd), Some(Entry::Stream(s)) if s.tty)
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
    unlink_b(path_or!(path, -1))
}

/// `unlink` on a path already bounded (the `*at` calls pass a path joined from a directory's and a name, which `PATH_MAX` does not bound).
pub(crate) fn unlink_b(p: &[u8]) -> c_int {
    match with_parent(p, rights::READ | rights::WRITE, |d, name| {
        Ok(d.unlink(name)?)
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
pub unsafe extern "C" fn mkdir(path: *const c_char, mode: c_int) -> c_int {
    mkdir_b(path_or!(path, -1), mode)
}

/// `mkdir` on a path already bounded (see [`unlink_b`]).
pub(crate) fn mkdir_b(p: &[u8], _mode: c_int) -> c_int {
    let r = with_parent(
        p,
        rights::READ | rights::WRITE,
        |d, name| Ok(d.mkdir(name)?),
    );
    match r {
        Ok(()) => {
            // the mode (less the mask) is an advisory attribute; the default needs no record
            let want = _mode as u32 & !UMASK.load(Ordering::Relaxed) & 0o7777;
            if want != 0o755 {
                let _ = set_posix(p, proto::file::ATTR_POSIX_MODE, u64::from(want));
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
/// `st_dev` and `st_ino` are the server's id of the volume and of the node (STR13), the same in `stat`, `fstat` and `readdir`, so two names of one file
/// are equal on both and the files of two servers never are; a server with no ids (devd, procd, registryd) is told by a hash of the path.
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
        // (the server's own ids when it gives them: the volume and the node, the same in `stat`, `fstat` and `readdir` of any process; a server that has
        // none (the device and process servers) is named by the path, as before)
        st_dev: if info.dev != 0 { info.dev } else { dev },
        st_ino: if info.ino != 0 { info.ino } else { fnv(abs) },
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
    stat_b(path_or!(path, -1), out, nofollow)
}

/// `stat_path` on a path already bounded (see [`unlink_b`]).
pub(crate) unsafe fn stat_b(p: &[u8], out: *mut Stat, nofollow: bool) -> c_int {
    let table = TABLE.lock().clone();
    let fl = if nofollow { pf::NOFOLLOW } else { 0 };
    let r = pathres::open_following(&table, p, |h, rel| {
        dir_view(h)
            .stat_stop(rel, fl)
            .map(|s| (s, h))
            .map_err(stop_of)
    })
    .map_err(status_of);
    match r {
        Ok(((s, _), abs)) => {
            fill_stat(out, &s.info, 0, &abs);
            0
        }
        Err(e) => fail(e),
    }
}

/// `pathconf` and `fpathconf` names (glibc's numbers, `unistd.h`).
const PC_NAME_MAX: c_int = 3;
const PC_PATH_MAX: c_int = 4;
const PC_PIPE_BUF: c_int = 5;
const PC_SYMLINK_MAX: c_int = 19;

/// The limit `name` names, Linux's figures (IOL1): `PATH_MAX` 4096, `NAME_MAX` 255, `PIPE_BUF` 4096; `_PC_SYMLINK_MAX` has no figure of its
/// own (-1 with `errno` unchanged, glibc's answer); any other name is `EINVAL`.
fn pc_value(name: c_int) -> core::ffi::c_long {
    match name {
        PC_PATH_MAX => pathres::PATH_MAX as core::ffi::c_long,
        PC_NAME_MAX => proto::file::MAX_COMPONENT as core::ffi::c_long,
        PC_PIPE_BUF => 4096,
        PC_SYMLINK_MAX => -1,
        _ => {
            errno::set(22); // EINVAL
            -1
        }
    }
}

/// `pathconf`: `path` is resolved as `stat` does and fails as `stat` would; then the figure for `name`.
#[no_mangle]
pub unsafe extern "C" fn pathconf(path: *const c_char, name: c_int) -> core::ffi::c_long {
    let mut st = core::mem::MaybeUninit::<Stat>::zeroed();
    if stat_path(path, st.as_mut_ptr(), false) != 0 {
        return -1;
    }
    pc_value(name)
}

/// `fpathconf`: `EBADF` for a descriptor that is not open, else the figure for `name`.
#[no_mangle]
pub extern "C" fn fpathconf(fd: c_int, name: c_int) -> core::ffi::c_long {
    if lookup(fd).is_none() {
        errno::set(9); // EBADF
        return -1;
    }
    pc_value(name)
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
    let f = match lookup(fd) {
        Some(Entry::File(f)) => f,
        Some(_) => return Err(19), // ENODEV: a stream or a socket
        None => return Err(9),
    };
    if !f.readable {
        return Err(13);
    }
    let writable = f.writable && !f.appends();
    match conn(f.ch).get_vmo() {
        Ok((vmo, off, len)) => {
            let mut sync = 0;
            if shared && writable {
                match conn(f.ch).clone_conn_bare(rights::READ) {
                    Ok(c) => {
                        sync = c.ch;
                    }
                    Err(s) => {
                        rt::sys::handle_close(vmo);
                        return Err(errno_of(s.status()));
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
        Err(s) if s == ps::BAD_REQUEST => Err(19),
        Err(s) => Err(errno_of(s.status())),
    }
}

#[no_mangle]
pub unsafe extern "C" fn fstat(fd: c_int, out: *mut Stat) -> c_int {
    match lookup(fd) {
        Some(Entry::File(f)) => match conn(f.ch).fstat() {
            Ok(mut s) => {
                if f.stream != 0 {
                    // (the stream's content size is the length now, whatever the server's record says)
                    if let Ok(i) = f.stream_info() {
                        s.info.size = i.content_size;
                    }
                }
                let abs = f.path.clone().unwrap_or_default();
                fill_stat(out, &s.info, 0, &abs);
                0
            }
            Err(e) => fail(e),
        },
        Some(Entry::Stream(s)) => {
            let (tty, pair) = (s.tty, s.pair);
            let info = proto::file::StatInfo {
                kind: 1,
                size: 0,
                mtime: 0,
                mode: 0o620,
                uid: proto::file::ABSENT,
                gid: proto::file::ABSENT,
                ino: 0,
                dev: 0,
            };
            fill_stat(out, &info, 0, &[]);
            (*out).st_mode = if pair {
                S_IFSOCK | 0o777
            } else if tty {
                S_IFCHR | 0o620
            } else {
                S_IFIFO | 0o600
            };
            0
        }
        Some(Entry::Epoll(_) | Entry::Special(_)) => {
            let info = proto::file::StatInfo {
                kind: 1,
                size: 0,
                mtime: 0,
                mode: 0o600,
                uid: proto::file::ABSENT,
                gid: proto::file::ABSENT,
                ino: 0,
                dev: 0,
            };
            fill_stat(out, &info, 0, &[]);
            (*out).st_mode = 0o600;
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
                ino: 0,
                dev: 0,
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
    Ok(r?)
}

#[no_mangle]
pub unsafe extern "C" fn chmod(path: *const c_char, mode: u32) -> c_int {
    chmod_b(path_or!(path, -1), mode)
}

/// `chmod` on a path already bounded (see [`unlink_b`]).
pub(crate) fn chmod_b(p: &[u8], mode: u32) -> c_int {
    match set_posix(p, proto::file::ATTR_POSIX_MODE, u64::from(mode & 0o7777)) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn chown(path: *const c_char, uid: c_int, gid: c_int) -> c_int {
    chown_b(path_or!(path, -1), uid, gid)
}

/// `chown` on a path already bounded (see [`unlink_b`]).
pub(crate) fn chown_b(p: &[u8], uid: c_int, gid: c_int) -> c_int {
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
    match lookup(fd) {
        Some(Entry::File(f)) => match conn(f.ch).attr_set(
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
    match lookup(fd) {
        Some(Entry::File(f)) => {
            let mut c = conn(f.ch);
            for (v, name) in [
                (uid, proto::file::ATTR_POSIX_UID),
                (gid, proto::file::ATTR_POSIX_GID),
            ] {
                if v != -1 {
                    if let Err(e) = c.attr_set(2, name, &(v as u32 as u64).to_le_bytes()) {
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
    access_b(path_or!(path, -1), mode)
}

/// `access` on a path already bounded (see [`unlink_b`]).
pub(crate) unsafe fn access_b(p: &[u8], mode: c_int) -> c_int {
    let mut st: Stat = core::mem::zeroed();
    if stat_b(p, &mut st, false) != 0 {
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
    readlink_b(path_or!(path, -1), buf, size)
}

/// `readlink` on a path already bounded (see [`unlink_b`]).
pub(crate) unsafe fn readlink_b(p: &[u8], buf: *mut c_char, size: usize) -> isize {
    match with_parent(p, rights::READ, |d, name| Ok(d.readlink(name)?)) {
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
    symlink_b(path_or!(target, -1), path_or!(linkpath, -1))
}

/// `symlink` with the link's path already bounded (see [`unlink_b`]); the target is bounded by the caller.
pub(crate) fn symlink_b(t: &[u8], linkpath: &[u8]) -> c_int {
    match with_parent(
        linkpath,
        rights::READ | rights::WRITE | rights::CREATE,
        |d, name| Ok(d.symlink(name, t)?),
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
    rename_b(path_or!(from, -1), path_or!(to, -1))
}

/// `rename` on paths already bounded (see [`unlink_b`]).
pub(crate) fn rename_b(from: &[u8], to: &[u8]) -> c_int {
    rename_with(from, to, false)
}

/// `rename` that does not replace (`RENAME_NOREPLACE`): `EEXIST` when `to` names anything, and nothing is moved (the file protocol's `EXCLUSIVE`).
pub(crate) fn rename_noreplace_b(from: &[u8], to: &[u8]) -> c_int {
    rename_with(from, to, true)
}

fn rename_with(from: &[u8], to: &[u8], noreplace: bool) -> c_int {
    let table = TABLE.lock().clone();
    let place = |p: &[u8]| {
        table
            .place(p)
            .map(|pl| (pl.handle, pathres::join_rel(&pl.rel)))
    };
    let (Some((d1, old)), Some((d2, new))) = (place(from), place(to)) else {
        errno::set(2); // ENOENT
        return -1;
    };
    if d1 != d2 {
        errno::set(18); // EXDEV: the two paths are in different namespace entries
        return -1;
    }
    let done = if noreplace {
        dir_view(d1).rename_noreplace(&old, &new)
    } else {
        dir_view(d1).rename(&old, &new)
    };
    match done {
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
unsafe fn read_stream(fd: c_int, h: u64, buf: *mut u8, n: usize, dontwait: bool) -> isize {
    let tty = fd == 0 && is_tty(0);
    if !tty {
        // (nothing to keep back: straight into the caller's buffer, so that a pipe read allocates nothing)
        let out = core::slice::from_raw_parts_mut(buf, n.min(CHUNK));
        return match crate::sig::stream_read(h, out, dontwait) {
            Err(e) if e == 4 || e == 11 || e == 12 => {
                errno::set(e); // EINTR, EAGAIN, or ENOMEM: no room to wait (never an end of file)
                -1
            }
            Ok(got) => got as isize,
            Err(_) => 0,
        };
    }
    let mut data: Vec<u8> = if tty {
        core::mem::take(&mut *PENDING.lock())
    } else {
        Vec::new()
    };
    if data.is_empty() {
        // a terminal in non-canonical mode with VMIN = 0: the read gives up after VTIME tenths of a second (at once for 0)
        if tty
            && !dontwait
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
                crate::sig::Wait::NoRoom => {
                    errno::set(12);
                    return -1;
                }
                crate::sig::Wait::Ready(_) => {}
            }
        }
        let mut tmp = alloc::vec![0u8; n.min(CHUNK)];
        match crate::sig::stream_read(h, &mut tmp, dontwait) {
            Err(e) if e == 4 || e == 11 || e == 12 => {
                errno::set(e); // EINTR, EAGAIN or ENOMEM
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
        // (no signal says that there is still something to read)
        if let Some(Entry::Stream(s)) = lookup(fd) {
            s.changed(false);
        }
    }
    if eof {
        0
    } else {
        give as isize
    }
}
