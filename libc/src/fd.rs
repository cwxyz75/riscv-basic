//! File descriptors over the file protocol (S7c-3, OS-ARCHITECTURE section 10): `open`, `read`, `write`,
//! `lseek`, `close`, `unlink`, `mkdir`, `stat`, `isatty`. Paths resolve against the namespace the
//! program was started with: absolute paths against the `/` entry, relative ones against `.`; `..` is
//! refused by the server (a directory handle is a sandbox boundary). fds 0-2 are the standard streams
//! (sockets); a file fd is a connection to the file's server with an offset kept here.
//!
//! **The table and the descriptions (LSC2, OD373).** A descriptor is a reference to an open file description ([`Entry`]: a
//! stream, a [`File`] or a socket), counted; `dup`, `vfork` and `fork` share it. **[`FDS`] is taken only to look an entry up,
//! clone it, insert or remove it**: never across a system call that can block or a request to a server, and an entry is never
//! dropped under it (the last drop closes handles and may talk to a server). `pread`, `pwrite`, `fstat` and the other calls that do
//! not use the position take no lock: each is a request of its own, with its own transaction id ([`conn`]).
//!
//! **A file with a stream (STR9, STR17).** A server that stores a file's data answers `OPEN` with a handle the client makes the kernel **stream** from, and the
//! description keeps it ([`File::stream`]). The stream's own offset is the description's offset, so for such a file there is no offset of ours and no lock of ours: `read`,
//! `write`, `writev`, `lseek` and the `O_APPEND` mode (the stream's `APPEND` flag, set at `OPEN`, by `fcntl(F_SETFL)` or by the start of a program with the descriptor)
//! are system calls on the stream, and the kernel makes each atomic with respect to the offset; `pread` and `pwrite` give the stream an offset and leave its own where it is.
//! A `fork` shares the offset because the child's handles are the parent's objects, and a program
//! started with the descriptor gets a duplicate of the same stream ([`crate::bundle`]). A call that is interrupted goes back to the caller (`EINTR`): none is made again here.
//! Everything else (`fstat`, `ftruncate`, `fsync`, `mmap`'s VMO) stays a message on the connection.
//!
//! **A file with no stream** (a server with no stored data: `devd`'s `/dev/null`, `/dev/zero` and `/dev/urandom`) is read and written by message (`READ`, `WRITE`) at an offset this
//! description keeps under its own lock, held across the server's answer. That offset is this process's own: a `fork` child has a copy, as it has of the rest of the description.
//! An append (`O_APPEND`) asks the server for the file's size and writes there.

pub(crate) mod locks;
pub(crate) mod step;

use crate::descflags::{Shared, NONBLOCK};
use crate::errno;
use crate::poll::{Look, Watchers};
use crate::sync::Mutex;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_long, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use fdtable::Table;
use proto::file::{flags as pf, rights, status as ps, MAX_IO};
use rt::abi::rights::Rights;
use rt::abi::status::Status;
use rt::fs::Fs;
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
    let (cpu_soft, cpu_hard) = crate::ptimer::cpu_limits();
    if (soft, hard) == (DEFAULT_SOFT as u64, HARD_LIMIT as u64)
        && (cpu_soft, cpu_hard) == (u64::MAX, u64::MAX)
    {
        return None;
    }
    Some(alloc::format!("{LIMITS_ENV}={soft}:{hard}:{cpu_soft}:{cpu_hard}").into_bytes())
}

/// Take the limits a parent passed on (`soft:hard:cpu soft:cpu hard`); anything else leaves the defaults.
pub fn inherit_limits(v: &[u8]) {
    let parsed = core::str::from_utf8(v).ok().and_then(|v| {
        let mut n = v.split(':').map(|x| x.parse::<u64>().ok());
        Some((n.next()??, n.next()??, n.next()??, n.next()??))
    });
    if let Some((soft, hard, cpu_soft, cpu_hard)) = parsed {
        // (a hard limit above the library's own is not one: `set_limits` refuses it)
        let _ = set_limits(soft, hard);
        if cpu_hard != u64::MAX || cpu_soft != u64::MAX {
            let _ = crate::ptimer::set_cpu_limits(cpu_soft, cpu_hard);
        }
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

/// A standard stream or a pipe's end: the handle of a socket, closed with the last descriptor (a description like any other, whether the
/// program was given it at its start or made it: `close(1)` ends the startup stream, DSC2).
pub struct Stream {
    pub(crate) h: u64,
    pub(crate) tty: bool,
    /// What `poll` and epoll see it as, and whether it is an end of a `socketpair`.
    pub(crate) kind: Kind,
    pub(crate) pair: bool,
    /// Its number among the open descriptions ([`crate::poll::next_uid`]).
    uid: u64,
    /// `O_NONBLOCK`: shared by every process that holds the description (DSC3). The shut halves of a stream are the kernel socket's (SC3), not a flag.
    pub(crate) flags: Shared,
    /// The sets to tell of what no signal says (`shutdown`).
    watchers: Mutex<Watchers>,
    /// A connected AF_UNIX stream socket (SKT8, OD464): its kernel socket pair was made to carry rights (`socket_create` with `RIGHTS`), so a `recvmsg` and a `MSG_WAITALL` receive ask the
    /// kernel for the handle of the record they take. A pipe and a standard stream never do.
    pub(crate) rights: bool,
}

impl Stream {
    pub fn uid(&self) -> u64 {
        self.uid
    }

    pub fn watch(&self, set: &Weak<crate::poll::Set>) {
        self.watchers.lock().add(set);
    }

    pub fn nonblock(&self) -> bool {
        self.flags.get(NONBLOCK)
    }

    /// Make the flags the description event's (a `fork` or a start is about to give the description to another process), and tell the sets that watch it.
    pub fn share(&self) -> Result<(), c_int> {
        self.flags.share(|| self.changed(false))
    }

    /// `news`: an `EPOLLET` registration is told ([`crate::poll::tell`]).
    pub(crate) fn changed(&self, news: bool) {
        let sets = self.watchers.lock().list();
        crate::poll::tell(sets, self.uid, news);
    }

    /// What `poll` and epoll are told of it, asked for `want`.
    pub fn look(&self, want: i16, edge: bool) -> Look {
        // (the shut halves of a stream are the kernel socket's signals, WRITE_CLOSED and WRITE_SHUT: nothing here says them, SC3)
        let local = Local::default();
        // (an edge look reads the counts first: the signals are then at least as new, and a rise is never taken for an old one)
        let marks = if edge {
            rt::sys::socket_record(self.h)
                .ok()
                .map(|i| (i.written, i.peer_read))
        } else {
            None
        };
        let signals = rt::sys::object_signals(self.h).a1 as u32;
        let watch = alloc::vec![Watch {
            object: self.h,
            mask: sockshim::signals_to_watch(self.kind, want, local, signals),
            edge: false,
        }];
        Look {
            now: sockshim::events(self.kind, signals, local),
            // (the shut halves never come down, and a level that is up is not watched (`signals_to_watch`): what they say is true whatever a binding tells, so it is always told)
            always: sockshim::events(
                self.kind,
                signals
                    & (rt::abi::signals::PEER_CLOSED
                        | rt::abi::signals::WRITE_CLOSED
                        | rt::abi::signals::WRITE_SHUT),
                local,
            ),
            watch,
            marks,
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        rt::sys::handle_close(self.h);
    }
}

/// An open file: a connection to its server, and what `open` said.
pub struct File {
    pub(crate) ch: u64,
    /// The absolute components of the path this was opened by: `openat` resolves relative to it, `..` included (a descriptor
    /// with no path cannot be the base of a path that climbs).
    pub(crate) path: Option<pathres::Comps>,
    pub(crate) readable: bool,
    pub(crate) writable: bool,
    /// Opened with `O_DIRECTORY`: its connection has the right to enumerate, which a started program's copy keeps.
    pub(crate) directory: bool,
    /// `O_APPEND` of a file with no stream (a file with one has the stream's flag).
    append: AtomicBool,
    /// The offset of a file with no stream, under the description's lock (held across the server's answer).
    pos: Mutex<u64>,
    /// The stream its server gave (STR9), 0 for none: the description's offset and its append mode are the stream's, and `pos` and `append` are not used.
    pub(crate) stream: u64,
    /// A **memfd** (DSC5): the resizable VMO the stream was made over, 0 for any other file. A memfd has no server (`ch` is 0): its size, seals and mapping are the VMO's, its
    /// bytes and offset the stream's.
    pub(crate) vmo: u64,
}

impl File {
    /// A memfd over `vmo`, whose stream is `stream` (`crate::fdkinds::memfd_create`, and what a bundle gives).
    pub(crate) fn memfd(vmo: u64, stream: u64) -> File {
        File {
            ch: 0,
            path: None,
            readable: true,
            writable: true,
            append: AtomicBool::new(false),
            pos: Mutex::new(0),
            stream,
            vmo,
            directory: false,
        }
    }

    /// A kernel status of a write on this file, as a status `errno_of` knows: a memfd sealed against the write is `EPERM`, as on Linux (a file's own refusal is `EACCES`).
    fn write_err(&self, status: i32) -> i32 {
        if self.vmo != 0 && status == Status::AccessDenied.code() {
            return EPERM_STATUS;
        }
        stream_err(status)
    }

    pub(crate) fn new(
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
            directory: false,
            append: AtomicBool::new(append),
            pos: Mutex::new(off),
            stream,
            vmo: 0,
        }
    }

    /// The stream's state, or the status.
    pub(crate) fn stream_info(&self) -> Result<rt::abi::info::StreamInfo, i32> {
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
            let r = rt::rpc::stream_xfer(self.stream, false, rest.as_mut_ptr(), rest.len(), at);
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
                rt::rpc::stream_xfer(self.stream, true, rest.as_ptr() as *mut u8, rest.len(), at);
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
                    Err(self.write_err(r.status))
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

    /// Fill `out` from `off`: how much was read, short only at the file's end (`Err` only if nothing was read).
    fn read_data(&self, off: u64, out: &mut [u8]) -> Result<usize, i32> {
        if self.stream != 0 {
            return self.stream_read(off, out);
        }
        read_at(self.ch, off, out)
    }

    /// Write `data` at `off`: how much was written (`Err` only if nothing was).
    fn write_data(&self, off: u64, data: &[u8]) -> Result<usize, i32> {
        if self.stream != 0 {
            return self.stream_write(off, data);
        }
        write_at(self.ch, off, data)
    }

    /// This description as a directory (`O_DIRECTORY`).
    pub(crate) fn with_directory(mut self, directory: bool) -> File {
        self.directory = directory;
        self
    }

    /// The rights this description was opened with.
    pub(crate) fn rights(&self) -> u32 {
        (if self.readable { rights::READ } else { 0 })
            | (if self.writable { rights::WRITE } else { 0 })
            | (if self.directory { rights::ENUMERATE } else { 0 })
    }

    /// Is every write made at the file's end (`O_APPEND`, or since a program was started with this description)?
    pub(crate) fn appends(&self) -> bool {
        if self.stream != 0 {
            return self
                .stream_info()
                .is_ok_and(|i| i.flags & rt::abi::stream::APPEND != 0);
        }
        self.append.load(Ordering::Relaxed)
    }

    /// From now on every write is made at the file's end.
    pub(crate) fn set_append(&self) {
        if self.stream != 0 {
            let _ = self.set_append_mode(true);
            return;
        }
        self.append.store(true, Ordering::Relaxed);
    }

    /// `fcntl(F_SETFL)`'s `O_APPEND`: on or off. For a stream it is the stream's `APPEND` flag, which every holder of the stream sees; else this description's mode.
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
        let _p = self.pos.lock();
        self.append.store(on, Ordering::Relaxed);
        Ok(())
    }

    /// Run `f` on the offset of a file with no stream, atomically with respect to every other use of it by this process's threads.
    pub(crate) fn with_pos<R>(&self, f: impl FnOnce(&mut u64) -> R) -> R {
        self.with_pos_append(|off, _| f(off))
    }

    /// [`File::with_pos`], with whether the description appends ([`File::appends`]) as of the same moment.
    fn with_pos_append<R>(&self, f: impl FnOnce(&mut u64, bool) -> R) -> R {
        let mut p = self.pos.lock();
        let append = self.append.load(Ordering::Relaxed);
        f(&mut p, append)
    }
}

impl Drop for File {
    /// The description goes: its stream, then its connection, close.
    fn drop(&mut self) {
        if self.stream != 0 {
            rt::sys::handle_close(self.stream);
        }
        if self.vmo != 0 {
            rt::sys::handle_close(self.vmo);
        }
        if self.ch != 0 {
            rt::sys::handle_close(self.ch);
        }
    }
}

/// An open file description, as a descriptor holds it: a clone shares it.
#[derive(Clone)]
pub(crate) enum Entry {
    Stream(Arc<Stream>),
    File(Arc<File>),
    /// A socket (S9 step 6).
    Socket(crate::socket::SockRef),
    /// An AF_UNIX socket (SKT7): a connected stream is its kernel socket's [`Stream`] for every call that has no meaning of its own here ([`lookup`] gives that).
    Unix(crate::unix::UnixRef),
    /// An epoll set (EPL1).
    Epoll(Arc<crate::poll::Set>),
    /// An eventfd, a timerfd or a signalfd (EPL2).
    Special(Arc<crate::fdkinds::Special>),
    /// A dead end (OT1): [`DeadEnd`].
    Dead(Arc<DeadEnd>),
}

/// What a program starts with at descriptor 0, 1 or 2 when its starter gave it nothing there (S4-SPEC, the amendment of 2026-12-30 (eighth)): a number taken, which behaves as
/// `/dev/null`. It holds no handle, no kernel object and no connection, and reaches no server. It is never written into a bundle.
pub(crate) struct DeadEnd {
    /// `F_SETFL`'s `O_APPEND` and `O_NONBLOCK`, which `F_GETFL` answers and nothing else looks at.
    flags: AtomicU32,
}

/// Put a dead end at each of 0, 1 and 2 that is empty: the library's start, after the bundle has been read and before `main`. The one place that does (no starter does); only
/// at start, so a running program that closes one has the number free.
pub(crate) fn fill_dead_ends() {
    for fd in 0..3 {
        if FDS.lock().get(fd).is_none() {
            install_at(
                fd,
                Entry::Dead(Arc::new(DeadEnd {
                    flags: AtomicU32::new(0),
                })),
            );
        }
    }
}

impl Entry {
    /// The description's number ([`crate::poll::next_uid`]), which an epoll registration is keyed by; 0 for a kind with none (a file).
    pub(crate) fn uid(&self) -> u64 {
        match self {
            Entry::Stream(s) => s.uid(),
            Entry::Socket(s) => s.uid(),
            Entry::Unix(s) => s.uid(),
            Entry::Special(s) => s.uid(),
            Entry::File(_) | Entry::Epoll(_) | Entry::Dead(_) => 0,
        }
    }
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

/// One try to write `bytes` to standard error, that waits for nothing: no lock that is held is waited for, and a full stream takes what it
/// takes. A file is not written. For the signal thread's watchdog, when the library's own state may be broken (SGN3). False: no stream
/// was tried.
pub(crate) fn try_stderr(bytes: &[u8]) -> bool {
    let Some(table) = FDS.try_lock() else {
        return false;
    };
    match table.get(2) {
        Some(Entry::Stream(s)) => {
            rt::sys::socket_write(s.h, bytes.as_ptr(), bytes.len());
            true
        }
        _ => false,
    }
}

/// The description behind `fd` exactly as the table has it, held for as long as the caller keeps it.
pub(crate) fn lookup_raw(fd: c_int) -> Option<Entry> {
    FDS.lock().get(usize::try_from(fd).ok()?).cloned()
}

/// The description behind `fd` as the calls that move bytes and ask for readiness see it: an AF_UNIX stream socket that is connected is its kernel socket's [`Stream`] (a
/// `socketpair`'s end: reads, writes, `shutdown`, `poll`, `fcntl` and the rest are the stream code's, SKT7); any other is itself. The table's lock is gone before the socket's own is taken.
pub(crate) fn lookup(fd: c_int) -> Option<Entry> {
    match lookup_raw(fd)? {
        Entry::Unix(u) => Some(u.io_entry().unwrap_or(Entry::Unix(u))),
        e => Some(e),
    }
}

/// The AF_UNIX socket behind `fd`, if it is one (connected or not).
pub(crate) fn unix_of(fd: c_int) -> Option<crate::unix::UnixRef> {
    match lookup_raw(fd)? {
        Entry::Unix(u) => Some(u),
        _ => None,
    }
}

/// Close descriptor `fd` and say nothing (a refused call's cleanup).
pub(crate) fn close_quietly(fd: c_int) {
    let old = usize::try_from(fd).ok().and_then(|i| FDS.lock().take(i));
    drop(old);
}

/// A kernel socket's end that is a connected AF_UNIX stream socket's (SKT7): a `socketpair`'s end, whose description number is the AF_UNIX socket's.
pub(crate) fn pair_stream(h: u64, nonblock: bool, uid: u64) -> Arc<Stream> {
    let s = Arc::new(Stream {
        h,
        tty: false,
        kind: Kind::Duplex,
        pair: true,
        uid,
        flags: Shared::new(0),
        watchers: Mutex::new(Watchers::new()),
        rights: true,
    });
    s.flags.set(NONBLOCK, nonblock);
    s
}

/// The open file behind `fd`.
fn file(fd: c_int) -> Option<Arc<File>> {
    match lookup(fd) {
        Some(Entry::File(f)) => Some(f),
        _ => None,
    }
}

pub(crate) fn stream(h: u64, tty: bool, kind: Kind, pair: bool) -> Entry {
    Entry::Stream(Arc::new(Stream {
        h,
        tty,
        kind,
        pair,
        uid: crate::poll::next_uid(),
        flags: Shared::new(0),
        watchers: Mutex::new(Watchers::new()),
        rights: false,
    }))
}

/// `O_CLOEXEC` (and `SOCK_CLOEXEC`, `EFD_CLOEXEC` and the others, which are the same bit): the new descriptor is closed by a started program's start.
pub const O_CLOEXEC: c_int = 0o2000000;
/// `FD_CLOEXEC`, the descriptor flag `F_GETFD` and `F_SETFD` read and write.
const FD_CLOEXEC: c_int = 1;

/// Put `e` in the lowest free descriptor, close-on-exec if `cloexec`: its number, or the errno.
pub(crate) fn install_cx(e: Entry, cloexec: bool) -> Result<c_int, c_int> {
    // (the guard is gone before a refused entry is dropped: a drop may talk to a server)
    let r = FDS.lock().insert_cx(0, limit(), e, cloexec);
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
/// The working directory's handle, the bundle's or the one `chdir` opened (closed when the next one replaces it); 0 with no working directory.
static OWN_CWD: AtomicU64 = AtomicU64::new(0);

/// Install the namespace table (start-up).
pub fn set_table(t: pathres::Table) {
    *TABLE.lock() = t;
}

/// `ELOOP`, as a status of this layer (too many symlinks).
const LOOP: i32 = -999;

/// The rights a started program gets for the stream `h` of `kind`: all of this handle's, but for a pipe's end only those of
/// its way.
pub(crate) fn rights_for_child(h: u64, kind: Kind) -> u32 {
    let other_way = match kind {
        Kind::PipeRead => Rights::WRITE.0,
        Kind::PipeWrite => Rights::READ.0,
        _ => return Rights::SAME.0,
    };
    rt::sys::handle_basic(h).map_or(Rights::SAME.0, |b| b.rights as u32 & !other_way)
}

/// Put `e` at descriptor `fd` (replacing what is there), whatever the soft limit: a started program's inherited descriptors (DSC2). `fd` is below the
/// hard limit. What was there is closed with no lock held.
pub(crate) fn install_inherited(fd: usize, e: Entry) {
    install_at(fd, e);
}

/// Put a socket in the lowest free descriptor.
pub fn install_socket(s: crate::socket::SockRef, cloexec: bool) -> Option<c_int> {
    // (the guard is gone before a refused entry is dropped: the drop talks to the stack)
    let r = FDS.lock().insert_cx(0, limit(), Entry::Socket(s), cloexec);
    r.ok().map(|fd| fd as c_int)
}

/// `dup`, `F_DUPFD` and `F_DUPFD_CLOEXEC`: the lowest free descriptor from `min` shares `fd`'s description; its close-on-exec bit is
/// `cloexec` (the bit is the descriptor's, not the description's: the copy never has the original's).
pub fn dup_from(fd: c_int, min: usize, cloexec: bool) -> c_int {
    let mut t = FDS.lock();
    let Some(e) = usize::try_from(fd).ok().and_then(|i| t.get(i)).cloned() else {
        drop(t);
        errno::set(9);
        return -1;
    };
    let r = t.insert_cx(min, limit(), e, cloexec);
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

/// `dup2` and `dup3`: `to` shares `from`'s description (what was there is closed), with the close-on-exec bit `cloexec`. `dup2` onto
/// itself changes nothing (the bit included); `dup3` onto itself is `EINVAL` (`three`).
pub fn dup_to(from: c_int, to: c_int, cloexec: bool, three: bool) -> c_int {
    if three && from == to {
        // (Linux checks this before it looks at the descriptor)
        errno::set(22);
        return -1;
    }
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
        Ok(to) => t.replace_cx(to, limit(), e, cloexec),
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
    // (SC3, OD467: the shut halves are the kernel socket's, one call whichever they are: SHUT_RD shuts the peer's write side, SHUT_WR this end's, in one take of the pair's locks, so a
    // process killed right after the call has told the peer, and every holder of either end sees it in the signals)
    let way = match how {
        0 => abi::socket_shutdown_how::READ,
        1 => abi::socket_shutdown_how::WRITE,
        _ => abi::socket_shutdown_how::BOTH,
    };
    rt::sys::socket_shutdown(s.h, way);
    Some(0)
}

/// Is `fd` a `socketpair`'s end? (`send` and `recv` on one are `write` and `read`.)
pub fn is_pair(fd: c_int) -> bool {
    pair_of(fd).is_some()
}

/// `socketpair(AF_UNIX, type, 0)` (SKT7): a stream pair is a kernel socket pair, a datagram or sequenced-packet pair a channel pair (`unix.rs`). `SOCK_CLOEXEC` marks both descriptors close-on-exec.
#[no_mangle]
pub unsafe extern "C" fn socketpair(
    domain: c_int,
    kind: c_int,
    protocol: c_int,
    fds: *mut c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    const AF_UNIX: c_int = 1;
    if domain != AF_UNIX {
        errno::set(97); // EAFNOSUPPORT
        return -1;
    }
    if fds.is_null() {
        errno::set(14); // EFAULT
        return -1;
    }
    crate::unix::socketpair(kind, protocol, fds)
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
        -11 => 95, // EOPNOTSUPP: NOT_SUPPORTED (a server that cannot hold a channel: `fsd` refuses a bind, SKT6)
        ps::TEXT_BUSY => 26, // ETXTBSY: a running program's file opened for writing or cut, or a file open for writing run (OD426)
        ps::IS_SOCKET => 6, // ENXIO: an `open` of a socket node, as Linux answers an `open` of a socket (SKT6, OD442 (8))
        -3 => 13,           // EACCES
        EPERM_STATUS => 1,  // EPERM: a write on a memfd sealed against it
        -19 => 28,          // ENOSPC: NoSpace, a stream write that a full volume refused (STR10)
        -20 => 105, // ENOBUFS: Budget, a write the server's own budget of unwritten data refused (STR10)
        -9 => 27,   // EFBIG: TOO_BIG, a stream write past the largest size a file may have
        -14 | -18 => 4, // EINTR: a call that a signal interrupted (no byte had moved), or whose request was not read (NOT_DELIVERED)
        -5 | -15 => 12, // ENOMEM: NO_MEMORY and QUOTA (OD188)
        _ => 5,         // EIO
    }
}

/// The status [`File::write_err`] makes of a refusal that is `EPERM` (not one a kernel call answers).
const EPERM_STATUS: i32 = -100_001;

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

/// Fail with the errno `e` itself (`fail` takes a status).
fn efail(e: c_int) -> c_int {
    errno::set(e);
    -1
}

fn fail(status: impl Into<i32>) -> c_int {
    errno::set(errno_of(status.into()));
    -1
}

// ---- `fork` ----

/// Before a `fork` takes its snapshot: the lock owners are held still from here to the child's start, so that the child's copy of them is whole (`fork_release` or
/// `fork_abort` lets go). A file's offset needs nothing: a file with a stream has the stream's, whose handles the child has too.
pub fn fork_prepare() -> Result<(), c_int> {
    // (every description that has flags to share is made to share them: the child's copy of the word then names the event the parent's does, DSC3. Before the
    // lock owners are held: this makes events, which may fail, and the walk is one pass over the descriptors, once per fork)
    let mut held: Vec<Entry> = Vec::new();
    {
        let t = FDS.lock();
        if held.try_reserve_exact(t.iter().count()).is_err() {
            return Err(12);
        }
        held.extend(t.iter().map(|(_, e)| e.clone()));
    }
    let mut shared = Ok(());
    for e in &held {
        let r = match e {
            Entry::Stream(s) => s.share(),
            Entry::Special(s) => s.share(),
            // (a socket's flags, and what each process remembers of it, are the description's from now on: the stack's record is asked where the memory may be stale)
            Entry::Socket(s) => s.share(),
            Entry::Unix(u) => u.cross(),
            _ => Ok(()),
        };
        if r.is_err() {
            shared = r;
            break;
        }
    }
    // (the guard is gone before the descriptions are dropped: a drop may talk to a server)
    drop(held);
    shared?;
    locks::fork_hold();
    Ok(())
}

/// The child was made: the lock owners the parent held across the snapshot are free.
pub fn fork_release() {
    locks::fork_release();
}

/// The child was not made: the lock owners are free.
pub fn fork_abort() {
    locks::fork_release();
}

/// In the child: its descriptor table is its own.
pub fn fork_child() {
    // (the parent's lock owners are the parent's: the copies of their channels are closed, so that the parent's death still releases its locks)
    locks::fork_child();
    crate::unixrec::fork_child();
    // (forked from inside a `vfork` child: its table is this process's only one. The other is forgotten and not dropped: its
    // descriptions were not passed to this process)
    let mut t = FDS.lock();
    if let Some((_, child)) = t.vfork.take() {
        core::mem::forget(core::mem::replace(&mut t.own, child));
    }
}

/// In a `fork` child (SGN6): the `/proc` mount is the parent's connection, on which the process server knows `self` as the parent. The child gets
/// one of its own, tagged with its PID; where that cannot be made it has no `/proc` (never the parent's `self`).
pub fn retag_proc(pid: u32) {
    if crate::pids::conn() == 0 {
        return;
    }
    let mut t = TABLE.lock();
    let Some(i) = t
        .mounts
        .iter()
        .position(|(at, _)| at.len() == 1 && at[0] == b"proc")
    else {
        return;
    };
    let old = t.mounts[i].1;
    let own = dir_view(old)
        .clone_conn_bare(rights::READ | rights::ENUMERATE)
        .ok()
        .map(|c| c.ch)
        .filter(|&h| {
            let sent = rt::pid::tag(h, pid) == 0;
            if !sent {
                rt::sys::handle_close(h);
            }
            sent
        });
    match own {
        Some(h) => t.mounts[i].1 = h,
        None => {
            t.mounts.remove(i);
        }
    }
    rt::sys::handle_close(old);
}

/// A view of a directory's connection for one call: `Fs` keeps no state a call needs but the connection, so views of one connection need no scheme of
/// request ids (the kernel gives each call its own reply, CALL2).
pub(crate) fn dir_view(h: u64) -> Fs {
    Fs::new(h)
}

/// A view of a file's connection for one call, so that threads use one description at once, each getting its own replies (`channel_call`), with no lock.
pub(crate) fn conn(ch: u64) -> Fs {
    Fs::new(ch)
}

/// What is queued with the servers for file data calls (a write's request, a read's reply, a directory's page) is charged to the
/// program's job, whose allowance for queued bytes (192 KiB, which also pays for its pipes and sockets) refuses what is over it. So
/// a data message (a directory's page, a read or write of a file with no stream) is sized by what else is in flight: it takes what is free of [`DATA_BUDGET`], and never less than
/// [`DATA_FLOOR`]. No call waits for another's sake, and with the job's 128 threads all inside one the sum is about
/// 160 KiB. The budget is the process's own (STR11: a `fork` child no longer shares the count): a family of processes in one job that all read a device or a directory at once may together ask more than the job's allowance, and a message the job refuses is a plain failure (NR1). A call that was given less than it asked for is made again for the rest ([`read_at`], [`write_at`]).
const DATA_BUDGET: usize = 64 * 1024;
const DATA_FLOOR: usize = 512;
/// What a message in flight costs beside its data (the kernel's and the protocol's headers, both ways).
const DATA_OVERHEAD: usize = 256;

/// The bytes in flight (a count, not a lock): this process's own. (A `fork` child has a copy of the word and counts from there; the budget only sizes messages.)
static DATA_QUEUED: AtomicU64 = AtomicU64::new(0);

/// Make one data message of at most `want` bytes, never cut below `floor` of them: `call` is told how many, which is returned with its answer.
fn transfer<R>(want: usize, floor: usize, call: impl FnOnce(usize) -> R) -> (R, usize) {
    let queued = &DATA_QUEUED;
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
    open_path_in(&table, path, flags, rights)
}

/// `open_path` against a table of the caller's (`posix_spawn`'s actions see the directory an earlier `addchdir_np` made).
fn open_path_in(
    table: &pathres::Table,
    path: &[u8],
    flags: u16,
    rights: u32,
) -> Result<(Fs, pathres::Comps), i32> {
    pathres::open_following(table, path, |h, rel| {
        dir_view(h).open_stop(rel, flags, rights).map_err(stop_of)
    })
    .map_err(status_of)
}

/// [`open_path_in`] that follows no link: the one the server meets is `ELOOP` (`O_NOFOLLOW_ANY`).
fn open_path_no_links(
    table: &pathres::Table,
    path: &[u8],
    flags: u16,
    rights: u32,
) -> Result<(Fs, pathres::Comps), i32> {
    pathres::open_following(table, path, |h, rel| {
        dir_view(h)
            .open_stop(rel, flags, rights)
            .map_err(|s| match s {
                rt::fs::Stopped::Link { .. } => pathres::Stop::Status(proto::file::status::SYMLINK),
                status => stop_of(status),
            })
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
/// A symbolic link anywhere in the path is `ELOOP` (macOS's): the server's report of the first link is the answer, not followed.
pub const O_NOFOLLOW_ANY: c_int = 0x20000000;
pub const AT_FDCWD: c_int = -100;

#[no_mangle]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, _mode: c_int) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    open_bytes(path_or!(path, -1), flags)
}

fn open_bytes(path: &[u8], flags: c_int) -> c_int {
    // The number first, so that a full table refuses with nothing made or truncated; the server is asked with no lock held.
    let reserved = FDS.lock().reserve(limit());
    let slot = match reserved {
        Ok(s) => s,
        Err(e) => {
            errno::set(table_errno(e));
            return -1;
        }
    };
    match open_entry(None, path, flags) {
        Ok(e) => {
            FDS.lock().fill_cx(slot, e, flags & O_CLOEXEC != 0);
            slot as c_int
        }
        Err(e) => {
            FDS.lock().cancel(slot);
            errno::set(e);
            -1
        }
    }
}

/// A descriptor number made ready for a call that waits before it has what to put there (`accept`): `Err` is the `errno` of a full table. The number is not in use by anything until
/// [`fill_reserved`] gives it its entry, and [`cancel_reserved`] gives it back.
pub(crate) fn reserve_fd() -> Result<usize, c_int> {
    FDS.lock().reserve(limit()).map_err(table_errno)
}

/// The entry of a number [`reserve_fd`] made.
pub(crate) fn fill_reserved(slot: usize, e: Entry, cloexec: bool) -> c_int {
    FDS.lock().fill_cx(slot, e, cloexec);
    slot as c_int
}

/// A number [`reserve_fd`] made, given back.
pub(crate) fn cancel_reserved(slot: usize) {
    FDS.lock().cancel(slot);
}

/// A file to be mapped as code (`dlopen` of a path): a File of it, EXECUTE where the connection it was found on has the right, the extent of the
/// file in it, and the server's ids of the volume and the node, by which two names of one file are known to be one. `errno` on a failure.
pub struct Image {
    pub handle: u64,
    pub offset: u64,
    pub len: u64,
    pub id: (u64, u64),
}

/// Open `path` (the working directory's, if relative) as an [`Image`]. The process's own namespace: nothing it could not open and run.
pub fn open_image(path: &[u8]) -> Result<Image, c_int> {
    if path.len() >= pathres::PATH_MAX {
        return Err(ENAMETOOLONG);
    }
    let (mut fs, _) = with_execute(rights::READ, |r| open_path(path, 0, r)).map_err(errno_of)?;
    let found = fs.fstat().and_then(|st| {
        let (handle, offset, len) = fs.get_vmo_exec()?;
        Ok(Image {
            handle,
            offset,
            len,
            id: (st.info.dev, st.info.ino),
        })
    });
    fs.close();
    // (a directory's is no image: its `GETVMO` is refused)
    found.map_err(|e| errno_of(e.status()))
}

/// `open`'s work without the descriptor: the open file description, or the `errno`. (`posix_spawn`'s `addopen` opens into a table of its own.)
fn open_entry(table: Option<&pathres::Table>, path: &[u8], flags: c_int) -> Result<Entry, c_int> {
    let access = flags & 3;
    let mut r = 0;
    if access == O_RDONLY || access == O_RDWR {
        r |= rights::READ;
    }
    if access == O_WRONLY || access == O_RDWR {
        r |= rights::WRITE;
    }
    // (`O_APPEND` asks for no read right: a server that stores by stream appends in the stream's write, and `GETSIZE` of one that sends no stream
    // takes a writer; the right was added for finding the end by `GETSIZE`, which a writer may do since FS-SPEC)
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
    let one = |r: u32| match (table, flags & O_NOFOLLOW_ANY != 0) {
        (Some(t), false) => open_path_in(t, path, f, r),
        (Some(t), true) => open_path_no_links(t, path, f, r),
        (None, false) => open_path(path, f, r),
        (None, true) => {
            let table = TABLE.lock().clone();
            open_path_no_links(&table, path, f, r)
        }
    };
    // (a directory's descriptor is handed on to children, which run files below it)
    let opened = if f & pf::DIRECTORY != 0 {
        with_execute(r, one)
    } else {
        one(r)
    };
    match opened {
        Ok((mut fs, abs)) => {
            // an append stream starts at the end (so `ftell` is right before the first write)
            let off = if flags & O_APPEND != 0 {
                if fs.stream != 0 {
                    // (the stream's own offset: one call, and the length it answers is the stream's)
                    let r = rt::sys::stream_seek(fs.stream, rt::abi::stream::SEEK_END, 0);
                    if r.status != 0 {
                        fs.close();
                        return Err(errno_of(stream_err(r.status)));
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
            )
            .with_directory(flags & O_DIRECTORY != 0);
            Ok(Entry::File(Arc::new(file)))
        }
        Err(e) => Err(errno_of(e)),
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
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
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

/// Open the directory `p` as a working directory is opened: following links, with all the rights it gives (relative names are made and removed
/// through this handle, and a handle cannot gain rights; a directory that refuses writing is opened for reading only).
fn open_cwd(table: Option<&pathres::Table>, p: &[u8]) -> Result<(Fs, pathres::Comps), i32> {
    let one = |r: u32| match table {
        Some(t) => open_path_in(t, p, pf::DIRECTORY, r),
        None => open_path(p, pf::DIRECTORY, r),
    };
    with_execute(
        rights::READ | rights::WRITE | rights::ENUMERATE | rights::CREATE,
        one,
    )
    .or_else(|_| with_execute(rights::READ | rights::ENUMERATE, one))
}

/// `open` asking for EXECUTE beside `r`, and without it where the connection it is asked of has none (`/proc`, `/dev`, `/run`: rights are never gained). EXECUTE
/// goes with READ on a connection made for a program (OD517), so a directory that is opened to work below keeps it.
pub(crate) fn with_execute<T>(r: u32, open: impl Fn(u32) -> Result<T, i32>) -> Result<T, i32> {
    match open(r | rights::EXECUTE) {
        Err(e) if e == rt::abi::status::Status::AccessDenied.code() => open(r),
        other => other,
    }
}

/// `chdir`: open the directory (following links), make it the cwd and remember its path.
#[no_mangle]
pub unsafe extern "C" fn chdir(path: *const c_char) -> c_int {
    let _entry = crate::sig::enter();
    let p = path_or!(path, -1);
    match open_cwd(None, p) {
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

/// The working directory's connection, if the program has one ([`crate::native::cwd`]).
pub(crate) fn cwd_handle() -> Option<u64> {
    TABLE.lock().cwd_handle
}

/// The working directory's path, if the program has one ([`crate::native::cwd_path`]).
pub(crate) fn cwd_path() -> Option<Vec<u8>> {
    TABLE.lock().cwd.as_ref().map(|c| pathres::join_abs(c))
}

/// The socket behind `fd`, if it is a stream ([`crate::native::socket_handle`]).
pub(crate) fn stream_handle(fd: c_int) -> Option<u64> {
    match lookup(fd) {
        Some(Entry::Stream(s)) => Some(s.h),
        _ => None,
    }
}

/// A started program's working directory (DSC2, OT7): the connection `h` the bundle gave and its path from the root, the one way a program gets one. `chdir` closes it
/// when it replaces it.
pub(crate) fn adopt_cwd(h: u64, path: &[u8]) {
    let old = OWN_CWD.swap(h, Ordering::Relaxed);
    let mut t = TABLE.lock();
    t.cwd = Some(pathres::parse_abs(path));
    t.cwd_handle = Some(h);
    drop(t);
    if old != 0 {
        rt::sys::handle_close(old);
    }
}

/// `getcwd`: the cwd as an absolute path string; `ENOENT` if the program has no working directory.
#[no_mangle]
pub unsafe extern "C" fn getcwd(buf: *mut c_char, size: usize) -> *mut c_char {
    let _entry = crate::sig::enter();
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
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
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

pub(super) fn read_probe() {
    let p = READ_PROBE.load(Ordering::Relaxed);
    if !p.is_null() {
        // SAFETY: only `__os_fd_read_probe` stores here, and only a `extern "C" fn()`.
        unsafe { core::mem::transmute::<*mut (), extern "C" fn()>(p)() }
    }
}

/// How often this process has taken the allocator's central lock (a test reads it).
#[no_mangle]
pub extern "C" fn __os_heap_central_takes() -> core::ffi::c_ulong {
    let _entry = crate::sig::enter();
    rt::heap::HEAP.central_takes() as core::ffi::c_ulong
}

#[no_mangle]
pub unsafe extern "C" fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    let Some(entry) = lookup(fd) else {
        errno::set(9);
        return -1;
    };
    // (0 bytes of what can be read is 0; the wrong end of a pipe is refused first, and so are an eventfd, a timerfd and a signalfd,
    // which have no room for one record)
    let readable = match &entry {
        Entry::Stream(s) => s.kind != Kind::PipeWrite,
        Entry::Socket(_) | Entry::Unix(_) => true,
        Entry::File(f) => f.readable,
        Entry::Dead(_) => true,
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
            // A blocking stream read holds the handle, not the description: a signal's handler may `longjmp` out of it, which
            // would leave a held description open for good (a pipe whose end never closes).
            let (gate, pair) = (s.flags.gate(), s.pair);
            drop(s);
            read_stream(fd, h, buf as *mut u8, n, gate, pair, false)
        }
        Entry::Socket(s) => {
            let out = core::slice::from_raw_parts_mut(buf as *mut u8, n);
            crate::socket::sock_recv(&s, out, false, None)
        }
        Entry::Unix(u) => crate::unix::read(&u, buf, n),
        Entry::Special(s) => s.read(buf as *mut u8, n),
        // (the end of the file)
        Entry::Dead(_) => 0,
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
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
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
            let (h, tty) = (s.h, s.tty);
            let gate = s.flags.gate();
            drop(s); // (as in `read`)
                     // (SGN11: a background write under `TOSTOP` is SIGTTOU)
            if tty {
                if let Err(e) = crate::jobctl::check(h, true) {
                    errno::set(e);
                    return -1;
                }
            }
            write_stream(h, data, false, gate)
        }
        Entry::Socket(s) => crate::socket::send_signalling(s, data, false, None, false),
        Entry::Unix(u) => crate::unix::write(&u, buf, n),
        Entry::Special(s) => s.write(data),
        // (taken and dropped)
        Entry::Dead(_) => n as isize,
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
                    write_at_end(f.ch, data)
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

/// Write to a stream's handle; `nosignal` is `MSG_NOSIGNAL`.
fn write_stream(h: u64, data: &[u8], nosignal: bool, gate: crate::descflags::Gate) -> isize {
    let iov = [[data.as_ptr() as u64, data.len() as u64]];
    write_streamv(h, &iov, nosignal, gate)
}

/// [`write_stream`] from a vector: one `socket_writev` for all the parts (a `writev`, a `sendmsg`).
fn write_streamv(h: u64, iov: &[[u64; 2]], nosignal: bool, gate: crate::descflags::Gate) -> isize {
    match crate::sig::stream_writev(h, iov, nosignal, gate) {
        Ok(w) => w as isize,
        Err(e) => {
            errno::set(e); // EPIPE, or EINTR when a signal's handler ran
            -1
        }
    }
}

/// `send` on a `socketpair`'s end, from a vector (`None`: `fd` is not one).
pub fn pair_sendv(fd: c_int, iov: &[[u64; 2]], nosignal: bool, dontwait: bool) -> Option<isize> {
    let s = pair_of(fd)?;
    let h = s.h;
    let gate = s.flags.gate().dontwait(dontwait);
    drop(s); // (as in `read`)
    Some(write_streamv(h, iov, nosignal, gate))
}

/// `recv` on a `socketpair`'s end, into a vector (`None`: `fd` is not one). `peek` is `MSG_PEEK` and `waitall` `MSG_WAITALL`.
pub fn pair_recvv(
    fd: c_int,
    iov: &[[u64; 2]],
    peek: bool,
    waitall: bool,
    dontwait: bool,
) -> Option<isize> {
    let s = pair_of(fd)?;
    let h = s.h;
    let gate = s.flags.gate().dontwait(dontwait);
    let rights = s.rights;
    drop(s); // (as in `read`)
             // (a `MSG_WAITALL` receive of an AF_UNIX stream asks for the rights, so that it ends at a read that delivered them, as Linux's does; any other receive asks nothing, and the kernel closes
             // the handle of the record it takes)
    if rights && waitall && !peek {
        return Some(crate::unixrights::read_into(h, iov, peek, waitall, gate));
    }
    Some(read_streamv(h, iov, peek, waitall, gate, true))
}

/// Read from a stream's handle into a vector (`readv`, `recvmsg`): one `socket_readv` for all the parts, and with `waitall` (`MSG_WAITALL`) as many as it takes to fill them (with `peek`, a wait until all are queued, T410), unless the
/// stream ends, a handler runs or an error comes after something was read. `pair` is a `socketpair`'s end (`SHUT_RD` ends a read).
fn read_streamv(
    h: u64,
    iov: &[[u64; 2]],
    peek: bool,
    waitall: bool,
    gate: crate::descflags::Gate,
    pair: bool,
) -> isize {
    let Some(total) = crate::sig::iov_total(iov) else {
        return efail(22) as isize;
    };
    let mut done = 0usize;
    loop {
        let window;
        let part = if done == 0 {
            iov
        } else {
            match crate::sig::iov_window(iov, done, total - done) {
                Ok(w) => {
                    window = w;
                    &window[..]
                }
                Err(e) => {
                    return if done > 0 {
                        done as isize
                    } else {
                        efail(e) as isize
                    }
                }
            }
        };
        // (`MSG_WAITALL` with `MSG_PEEK` is one wait for the whole count, then one peek: the bytes stay queued, so going round again would see the same ones)
        match crate::sig::stream_readv(h, part, peek, waitall && peek, gate, pair) {
            Ok(n) => {
                done += n;
                if n == 0 || !waitall || peek || done >= total {
                    return done as isize;
                }
            }
            Err(e) => {
                return if done > 0 {
                    done as isize
                } else {
                    efail(e) as isize
                }
            }
        }
    }
}

/// `readv` of a pipe's end, a `socketpair`'s end or a socket, as one call that moves one message's worth (`None`: the parts are read one after the other: a file, a terminal,
/// a descriptor of a kind that is not a stream).
pub(crate) fn readv_entry(fd: c_int, iov: &[[u64; 2]]) -> Option<isize> {
    match lookup(fd)? {
        Entry::Stream(s) if !s.tty => {
            if s.kind == Kind::PipeWrite {
                errno::set(9);
                return Some(-1);
            }
            let (h, pair) = (s.h, s.pair);
            let gate = s.flags.gate();
            drop(s); // (as in `read`)
            Some(read_streamv(h, iov, false, false, gate, pair))
        }
        Entry::Socket(s) => Some(crate::socket::sock_recvv(
            &s,
            iov,
            crate::socket::RecvFlags::default(),
            None,
        )),
        Entry::Unix(u) => {
            let mut info = crate::unix::UnixInfo::default();
            // SAFETY: the caller's vectors, as for `readv`.
            Some(unsafe { crate::unix::recvv(&u, iov, 0, &mut info) })
        }
        _ => None,
    }
}

/// `writev` to a pipe's end, a `socketpair`'s end or a socket, as one write (`None`: a file or another kind: the parts are written one after the other).
pub(crate) fn writev_entry(fd: c_int, iov: &[[u64; 2]]) -> Option<isize> {
    match lookup(fd)? {
        Entry::Stream(s) => {
            if s.kind == Kind::PipeRead {
                errno::set(9);
                return Some(-1);
            }
            let (h, tty) = (s.h, s.tty);
            let gate = s.flags.gate();
            drop(s); // (as in `read`)
                     // (SGN11, as `write`)
            if tty {
                if let Err(e) = crate::jobctl::check(h, true) {
                    errno::set(e);
                    return Some(-1);
                }
            }
            Some(write_streamv(h, iov, false, gate))
        }
        Entry::Socket(s) => Some(crate::socket::send_signallingv(s, iov, false, None, false)),
        // SAFETY: the caller's vectors, as for `writev`.
        Entry::Unix(u) => Some(unsafe { crate::unix::sendv(&u, iov, 0, None) }),
        _ => None,
    }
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
                if rt::rpc::ran_handlers(r.status) {
                    continue;
                }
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
                    return Some(fail(f.write_err(r.status)) as isize);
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
            return match write_at_end(f.ch, &all) {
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

/// `O_APPEND` of a file with no stream: the server is asked for the size, and the data is written there (how much, the offset after it). A server that has no stored data has
/// nothing for another process's write to fall inside.
fn write_at_end(ch: u64, data: &[u8]) -> Result<(usize, u64), i32> {
    let n = data.len().min(MAX_IO);
    let at = conn(ch).size()?;
    let k = write_at(ch, at, &data[..n])?;
    Ok((k, at + k as u64))
}

/// `pread`: read at `off` of a file without moving the descriptor's offset (`ESPIPE` for a stream or a socket).
#[no_mangle]
pub unsafe extern "C" fn pread(fd: c_int, buf: *mut c_void, n: usize, off: c_long) -> isize {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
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
        Some(Entry::Dead(_)) => 0,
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
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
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
        Some(Entry::Dead(_)) => n as isize,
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
    let _entry = crate::sig::enter();
    let f = match lookup(fd) {
        Some(Entry::File(f)) => f,
        // (a dead end is at 0, whatever is asked, as `/dev/null`)
        Some(Entry::Dead(_)) => return 0,
        _ => {
            errno::set(if fd < 3 { 29 } else { 9 }); // ESPIPE / EBADF
            return -1;
        }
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
    let _entry = crate::sig::enter();
    let Some(f) = file(fd) else {
        errno::set(22);
        return -1;
    };
    if !f.writable || len < 0 {
        errno::set(22);
        return -1;
    }
    if f.vmo != 0 {
        return match crate::fdkinds::memfd_truncate(&f, len as u64) {
            Ok(()) => 0,
            Err(e) => {
                errno::set(e);
                -1
            }
        };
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
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    match lookup(fd) {
        Some(Entry::File(f)) if f.vmo != 0 => 0, // (a memfd has nothing to commit)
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
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    fsync(fd)
}

/// One entry of [`dir_entries`]: its name, whether it is a directory, whether it is a link, its id and whether it is a socket node (SKT6).
pub type DirEntryInfo = (Vec<u8>, bool, bool, u64, bool);

/// The entries of a directory, read whole when it is opened: `(name, is_dir, is_link, id, is_socket)` (the id is the node's on its server, the `st_ino` of the same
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
                            .map(|e| (e.name.to_vec(), e.is_dir, e.is_link, e.id, e.is_socket)),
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

/// `exec` has started the program and waits for it: this process lets go of everything it held but what the wait needs (the
/// program's process handle and the signal channel are not descriptors). Every descriptor is closed (what is closed last by this
/// goes as a close does it, the last descriptor of a description ending it: a pipe's reader hears the end, a socket ends its
/// connection and an epoll set its port), the standard streams included, and the connection to the network stack is
/// given up. Called only once the shell has answered that the program started, and never in a `vfork` child, which is its parent.
pub fn release_for_exec() {
    // (the table is taken whole under the lock, which is O(1); what its entries do as they go, they do with no lock held)
    let old = {
        let mut g = FDS.lock();
        let t: &mut Table<Entry> = &mut g;
        core::mem::take(t)
    };
    drop(old);
    // (the streams' buffers: the memory of a program that is only waiting)
    // (only when no other thread can be inside a stream: the buffers have no lock, and a thread may go on running through the wait)
    if crate::thread::single_threaded() {
        crate::file::release_for_exec();
    }
    crate::socket::release_for_exec();
    crate::unixrec::release_for_exec();
}

/// What a program started now is given (DSC2): the descriptors that cross (every open one not marked close-on-exec, each with its number), and the
/// working directory, as the handle of a duplicate of its connection (this owns it until the bundle takes it) and its path.
pub(crate) struct Passing {
    /// Files with no stream that the bundle shares by appending: the start sets append on them once it has succeeded (a refused start changes nothing).
    pub(crate) appends: Vec<Arc<File>>,
    pub(crate) entries: Vec<(usize, Entry)>,
    /// What only an `exec` in place keeps (SGN9).
    pub(crate) keep: Option<crate::spawn::Keep>,
    pub(crate) cwd: Option<(Vec<u8>, u64)>,
    /// `exec` only: `alarm`'s next expiry on the monotonic clock and its interval, which the program takes over (ns).
    pub(crate) alarm: Option<(u64, u64)>,
}

impl Drop for Passing {
    fn drop(&mut self) {
        if let Some((_, h)) = self.cwd.take() {
            rt::sys::handle_close(h);
        }
    }
}

/// The table a started program's descriptors are made in: a copy of the caller's (every descriptor, whatever its close-on-exec bit: a file action may name one),
/// which `posix_spawn`'s file actions change in order. The caller's own is not touched, so an action that fails fails the call with nothing done. What
/// then crosses is what is open with its bit clear ([`Spawned::passing`]), as at an `exec`.
pub(crate) struct Spawned {
    t: Table<Entry>,
    /// A working directory a `chdir` action made: its path and connection (closed with this). `None`: the caller's own.
    cwd: Option<(pathres::Comps, u64)>,
    /// The names the actions resolve against: the caller's table, with the directory of the last `addchdir_np` as its cwd (as the child would have it).
    names: pathres::Table,
}

impl Drop for Spawned {
    fn drop(&mut self) {
        if let Some((_, h)) = self.cwd.take() {
            rt::sys::handle_close(h);
        }
    }
}

impl Spawned {
    /// A copy of the table the calling thread sees (a `vfork` child's, in one).
    pub(crate) fn of_table() -> Result<Spawned, c_int> {
        let t = {
            let g = FDS.lock();
            let tb: &Table<Entry> = &g;
            tb.duplicate()
        };
        let names = TABLE.lock().clone();
        Ok(Spawned {
            t: t.map_err(table_errno)?,
            cwd: None,
            names,
        })
    }

    /// The files that are close-on-exec: an `exec` releases the record locks on them.
    pub(crate) fn closing_on_exec(&self) -> impl Iterator<Item = &File> {
        self.t.iter().filter_map(|(i, e)| match e {
            Entry::File(f) if self.t.cloexec(i) == Some(true) => Some(&**f),
            _ => None,
        })
    }

    /// `adddup2(from, to)`: `to` is the same description as `from`, open for the program. `to == from` keeps `from` open for the program even if it was close-on-exec.
    pub(crate) fn dup2(&mut self, from: c_int, to: c_int) -> Result<(), c_int> {
        let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else {
            return Err(9);
        };
        let Some(e) = self.t.get(from).cloned() else {
            return Err(9);
        };
        if from == to {
            self.t.set_cloexec(to, false);
            return Ok(());
        }
        match self.t.replace_cx(to, limit(), e, false) {
            Ok(old) => {
                drop(old);
                Ok(())
            }
            Err((why, e)) => {
                drop(e);
                Err(table_errno(why))
            }
        }
    }

    /// `addclose(fd)`: `fd` is not open for the program. A descriptor that is not open is no error below the soft limit (glibc and musl ignore the failed
    /// close); a negative one or one at or above the limit is `EBADF`.
    pub(crate) fn close(&mut self, fd: c_int) -> Result<(), c_int> {
        let Ok(i) = usize::try_from(fd) else {
            return Err(9);
        };
        match self.t.take(i) {
            Some(e) => {
                drop(e);
                Ok(())
            }
            None if i < limit() => Ok(()),
            None => Err(9),
        }
    }

    /// `addopen(fd, path, flags, mode)`: the file opened at `path` is descriptor `fd` for the program (what is there is closed). `O_CLOEXEC` in `flags` leaves it
    /// closed at the start.
    pub(crate) fn open(&mut self, fd: c_int, path: &[u8], flags: c_int) -> Result<(), c_int> {
        let Ok(to) = usize::try_from(fd) else {
            return Err(9);
        };
        let e = open_entry(Some(&self.names), path, flags)?;
        match self.t.replace_cx(to, limit(), e, flags & O_CLOEXEC != 0) {
            Ok(old) => {
                drop(old);
                Ok(())
            }
            Err((why, e)) => {
                drop(e);
                Err(table_errno(why))
            }
        }
    }

    /// `addchdir_np(path)`: the program's working directory is `path` (opened now, from the caller's own, as `chdir` would).
    pub(crate) fn chdir(&mut self, path: &[u8]) -> Result<(), c_int> {
        if path.len() >= pathres::PATH_MAX {
            return Err(ENAMETOOLONG);
        }
        let (fs, abs) = open_cwd(Some(&self.names), path).map_err(errno_of)?;
        self.names.cwd = Some(abs.clone());
        self.names.cwd_handle = Some(fs.ch);
        if let Some((_, old)) = self.cwd.replace((abs, fs.ch)) {
            rt::sys::handle_close(old);
        }
        Ok(())
    }

    /// What crosses to the program: the descriptors open with the close-on-exec bit clear, and the working directory (a duplicate of its connection).
    pub(crate) fn passing(&self) -> Result<Passing, c_int> {
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(self.t.len())
            .map_err(|_| 12 as c_int)?;
        entries.extend(self.t.for_exec().map(|(i, e)| (i, e.clone())));
        let mut p = Passing {
            appends: Vec::new(),
            entries,
            cwd: None,
            keep: None,
            alarm: None,
        };
        let own = self.cwd.as_ref().map(|(c, h)| (c.clone(), *h));
        let (comps, h) = match own {
            Some((c, h)) => (Some(c), Some(h)),
            None => {
                let t = TABLE.lock();
                // (duplicated under the lock: `chdir` closes the old connection only after it has put the new one here)
                let h = t.cwd_handle;
                let c = t.cwd.clone();
                let d = h.map(|h| rt::sys::handle_duplicate(h, Rights::SAME.0));
                drop(t);
                if let (Some(c), Some(d)) = (c, d) {
                    // (no connection to give is a refused start, as for any other descriptor)
                    if d.status != 0 {
                        return Err(12);
                    }
                    p.cwd = Some((pathres::join_abs(&c), d.a1 as u64));
                }
                return Ok(p);
            }
        };
        if let (Some(c), Some(h)) = (comps, h) {
            let d = rt::sys::handle_duplicate(h, Rights::SAME.0);
            if d.status != 0 {
                return Err(12);
            }
            p.cwd = Some((pathres::join_abs(&c), d.a1 as u64));
        }
        Ok(p)
    }
}

/// `pipe`: a connected pair of stream sockets; `fds[0]` is the end to read and `fds[1]` the end to write (the kernel's sockets are
/// two-way, so a pipe is one used one way).
#[no_mangle]
pub unsafe extern "C" fn pipe(fds: *mut c_int) -> c_int {
    let _entry = crate::sig::enter();
    pipe2(fds, 0)
}

/// `pipe2`: `pipe` with `O_CLOEXEC` (both descriptors close-on-exec) and `O_NONBLOCK` (both ends non-blocking). Packet mode (`O_DIRECT`) is not here: `EINVAL`.
#[no_mangle]
pub unsafe extern "C" fn pipe2(fds: *mut c_int, flags: c_int) -> c_int {
    let _entry = crate::sig::enter();
    const O_NONBLOCK: c_int = 0o4000;
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        errno::set(22);
        return -1;
    }
    let nonblock = flags & O_NONBLOCK != 0;
    two(
        fds,
        |a, b| {
            let end = |h, kind| {
                let e = stream(h, false, kind, false);
                if let Entry::Stream(s) = &e {
                    s.flags.set(NONBLOCK, nonblock);
                }
                e
            };
            (end(a, Kind::PipeRead), end(b, Kind::PipeWrite))
        },
        flags & O_CLOEXEC != 0,
    )
}

/// A connected pair of the kernel's sockets, each end made a description by `make`, in the two lowest free descriptors.
unsafe fn two(
    fds: *mut c_int,
    make: impl FnOnce(u64, u64) -> (Entry, Entry),
    cloexec: bool,
) -> c_int {
    let c = rt::sys::socket_create();
    if c.status != 0 {
        errno::set(24);
        return -1;
    }
    let (a, b) = make(c.a1 as u64, c.a2 as u64);
    let mut t = FDS.lock();
    let r = match t.insert_cx(0, limit(), a, cloexec) {
        Ok(r) => r,
        Err((why, a)) => {
            drop(t);
            drop((a, b));
            errno::set(table_errno(why));
            return -1;
        }
    };
    match t.insert_cx(0, limit(), b, cloexec) {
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
    // F_SETLKW is a cancellation point (POSIX).
    let _point = (cmd == 7).then(crate::cancel::point);
    let _entry = crate::sig::enter();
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
        return dup_from(fd, min as usize, cmd == 1030);
    }
    // F_GETFD, F_SETFD: the descriptor's close-on-exec bit, read and written under the table's lock (whatever the description is)
    if cmd == 1 || cmd == 2 {
        let mut t = FDS.lock();
        let i = usize::try_from(fd).unwrap_or(usize::MAX);
        let r = if cmd == 1 {
            t.cloexec(i).map(c_int::from)
        } else {
            t.set_cloexec(i, arg as c_int & FD_CLOEXEC != 0)
                .then_some(0)
        };
        drop(t);
        return match r {
            Some(v) => v,
            None => {
                errno::set(9);
                -1
            }
        };
    }
    // F_ADD_SEALS and F_GET_SEALS (DSC5): a memfd's, and `EINVAL` for any other description
    if cmd == 1033 || cmd == 1034 {
        let r = match lookup(fd) {
            Some(Entry::File(f)) if f.vmo != 0 => {
                crate::fdkinds::memfd_seals(&f, cmd, arg as c_int)
            }
            Some(_) => Err(22),
            None => Err(9),
        };
        return match r {
            Ok(v) => v,
            Err(e) => {
                errno::set(e);
                -1
            }
        };
    }
    match lookup(fd) {
        Some(Entry::Socket(s)) => crate::socket::sock_fcntl(&s, cmd, arg as c_int),
        Some(Entry::Unix(u)) => crate::unix::fcntl(&u, cmd, arg as c_int),
        Some(Entry::Stream(s)) => stream_fcntl(&s, cmd, arg as c_int),
        Some(Entry::Special(s)) => s.fcntl(cmd, arg as c_int),
        Some(Entry::Dead(d)) => match cmd {
            // F_GETFL, F_SETFL: open for reading and writing, and the two flags as set
            3 => O_RDWR | d.flags.load(Ordering::Relaxed) as c_int,
            4 => {
                d.flags
                    .store(arg as u32 & (O_APPEND | 0o4000) as u32, Ordering::Relaxed);
                0
            }
            _ => fail(-4),
        },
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

/// `ioctl(FIONREAD)` and `ioctl(SIOCOUTQ)` (SKT4): the bytes a pipe's end, a `socketpair`'s end or a socket has queued to read, and the bytes it wrote that the other end has not taken
/// (the SOCKET topic of its kernel socket, read in one hold of the pair); a TCP socket's `SIOCOUTQ` adds what the stack holds unacknowledged, and `nsd` (`SIOCOUTQNSD`) is the bytes not yet sent
/// (T408). A pipe has no `SIOCOUTQ` (`ENOTTY`, as Linux's). A terminal and the other kinds answer what they did before (`ENOTTY`).
pub(crate) unsafe fn ioctl_count(fd: c_int, outq: bool, nsd: bool, out: *mut c_int) -> c_int {
    let n = match lookup(fd) {
        None => return efail(9),
        // (`SIOCOUTQNSD` is a TCP socket's: the rest have no such request)
        Some(Entry::Stream(_) | Entry::Unix(_)) if nsd => return efail(25),
        Some(Entry::Stream(s)) if !s.tty => {
            if outq && matches!(s.kind, Kind::PipeRead | Kind::PipeWrite) {
                return efail(25);
            }
            let r = match rt::sys::socket_record(s.h) {
                Ok(r) => r,
                Err(_) => return efail(9),
            };
            // (a pipe's write end counts what its peer holds, as Linux counts the pipe's)
            let n = if outq || s.kind == Kind::PipeWrite {
                r.peer_written.saturating_sub(r.peer_read)
            } else {
                r.queued
            };
            n.min(c_int::MAX as u64) as c_int
        }
        Some(Entry::Socket(s)) => match crate::socket::sock_count(&s, outq, nsd) {
            Ok(n) => n,
            Err(e) => return efail(e),
        },
        Some(Entry::Unix(u)) => match crate::unix::count(&u, outq) {
            Ok(n) => n,
            Err(e) => return efail(e),
        },
        Some(_) => return efail(25),
    };
    if out.is_null() {
        return efail(14);
    }
    *out = n;
    0
}

const F_SETPIPE_SZ: c_int = 1031;
const F_GETPIPE_SZ: c_int = 1032;
/// `/proc/sys/fs/pipe-max-size`: the largest a pipe can be made without privilege. There is no privilege here, so it is the largest there is.
const PIPE_MAX_SIZE: c_int = 1 << 20;

/// `F_SETPIPE_SZ` and `F_GETPIPE_SZ` (SKT4, T406) on a pipe's end, either end, as Linux has it. The size is the capacity of the pipe's read end (`socket_set_capacity`, IPK2): the reader
/// sets its own, a writer sets the reader's with the `PEER` flag (the right to write is the right to size what is written to, at most `SOCKET_PEER_CAPACITY_MAX`, which is the
/// pipe's maximum here). A write end answers `F_GETPIPE_SZ` from what the other end could take. Linux rounds a size up to a power of two (at least one page) and refuses more
/// than the maximum (`EPERM`) and less than what is queued (`EBUSY`).
fn pipe_size(s: &Stream, cmd: c_int, arg: c_int) -> c_int {
    if !matches!(s.kind, Kind::PipeRead | Kind::PipeWrite) {
        return efail(9); // EBADF, as for any descriptor that is not a pipe
    }
    let Ok(r) = rt::sys::socket_record(s.h) else {
        return efail(9);
    };
    if cmd == F_GETPIPE_SZ {
        let cap = if s.kind == Kind::PipeRead {
            r.capacity
        } else {
            // (the read end's capacity: what is queued there and what it could still take)
            let n = r.peer_written.saturating_sub(r.peer_read) + r.peer_room;
            // (a reader that has closed has no room to report: the default, which is what a pipe is unless its reader resized it)
            if n == 0 {
                rt::abi::limits::SOCKET_CAPACITY_DEFAULT as u64
            } else {
                n
            }
        };
        return cap
            .next_multiple_of(rt::abi::limits::SOCKET_PAGE as u64)
            .min(c_int::MAX as u64) as c_int;
    }
    if arg < 0 {
        return efail(22);
    }
    if arg > PIPE_MAX_SIZE {
        return efail(1); // EPERM
    }
    let size = (arg as u32)
        .max(rt::abi::limits::SOCKET_PAGE as u32)
        .next_power_of_two();
    // (what is queued is in the read end's queue: this end's own, or the other end's, which this end's writes fill)
    let (queued, flags) = if s.kind == Kind::PipeWrite {
        (
            r.peer_written.saturating_sub(r.peer_read),
            rt::abi::socket_capacity_flags::PEER,
        )
    } else {
        (r.queued, 0)
    };
    if u64::from(size) < queued {
        return efail(16); // EBUSY
    }
    let c = rt::sys::socket_set_capacity_flags(s.h, u64::from(size), flags);
    // (the reader has closed: a write end of a pipe nobody reads has no queue to size, and Linux's `fcntl` still answers the size)
    if c.status == Status::PeerClosed.code() {
        return size as c_int;
    }
    if c.status != 0 {
        return efail(match Status::from_code(c.status) {
            Some(Status::NoMemory | Status::Quota) => 12,
            _ => 22,
        });
    }
    size as c_int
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
            mode | if s.nonblock() { O_NONBLOCK } else { 0 }
        }
        4 => {
            s.flags.set(NONBLOCK, arg & O_NONBLOCK != 0);
            0
        }
        1 | 2 => 0, // F_GETFD / F_SETFD
        F_SETPIPE_SZ | F_GETPIPE_SZ => pipe_size(s, cmd, arg),
        _ => fail(-4),
    }
}

/// Is `fd` a terminal (the one this program was started on, or a duplicate of it)?
pub fn is_tty(fd: c_int) -> bool {
    matches!(lookup(fd), Some(Entry::Stream(s)) if s.tty)
}

#[no_mangle]
pub extern "C" fn isatty(fd: c_int) -> c_int {
    let _entry = crate::sig::enter();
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
    let _entry = crate::sig::enter();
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
    let _entry = crate::sig::enter();
    unlink(path)
}

#[no_mangle]
pub unsafe extern "C" fn mkdir(path: *const c_char, mode: c_int) -> c_int {
    let _entry = crate::sig::enter();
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

/// The path of the node of an AF_UNIX name and the flags `MKSOCK` is given: a path is itself; an abstract name is a node in a hidden directory of the session's `/run`, which goes
/// when its owner does (`WITH_OWNER`).
fn sock_node_path(a: &unixshim::Addr) -> Option<(Vec<u8>, u8)> {
    match a {
        unixshim::Addr::Path(p) => Some((p.clone(), 0)),
        unixshim::Addr::Abstract(n) => Some((
            unixshim::abstract_node_path(n),
            proto::file::sock::WITH_OWNER,
        )),
        unixshim::Addr::Unnamed => None,
    }
}

/// `bind` of an AF_UNIX socket (SKT7): make the socket node of `a` holding `handle`, the write end of the socket's channel, which **this takes whether or not it succeeds** (the server keeps it, or
/// it is closed here). The errno is Linux's: a name that is taken is `EADDRINUSE`.
pub(crate) fn bind_node(a: &unixshim::Addr, ty: u8, handle: u64) -> Result<(), c_int> {
    let Some((path, flags)) = sock_node_path(a) else {
        rt::sys::handle_close(handle);
        return Err(22);
    };
    if flags != 0 {
        // (the hidden directory is made at the first abstract bind; it exists already the other times)
        let made = with_parent(
            &[b"/run/".as_slice(), unixshim::ABSTRACT_DIR].concat(),
            rights::READ | rights::WRITE,
            |d, name| Ok(d.mkdir(name)?),
        );
        if let Err(e) = made {
            if e != ps::EXISTS {
                rt::sys::handle_close(handle);
                return Err(unixshim::bind_errno(e).unwrap_or_else(|| errno_of(e)));
            }
        }
    }
    let mode = 0o777 & !UMASK.load(Ordering::Relaxed);
    let taken = core::cell::Cell::new(false);
    // (`MKSOCK` makes a node, so it needs CREATE of the directory, as `open` with `O_CREAT` does)
    let r = with_parent(
        &path,
        rights::READ | rights::WRITE | rights::CREATE,
        |d, name| {
            taken.set(true);
            d.mksock(name, mode, ty, flags, handle)
                .map_err(|e| e.status())
        },
    );
    if !taken.get() {
        rt::sys::handle_close(handle);
    }
    r.map_err(|e| unixshim::bind_errno(e).unwrap_or_else(|| errno_of(e)))
}

/// `connect` and `sendto` of an AF_UNIX socket (SKT7): ask the server of the node of `a` once for the socket's channel: the node's type and a duplicate of its write end. The errno is
/// Linux's: a node that is not a socket is `ECONNREFUSED`, a missing one `ENOENT`.
pub(crate) fn connect_node(a: &unixshim::Addr) -> Result<(u8, u64), c_int> {
    let Some((path, _)) = sock_node_path(a) else {
        return Err(22);
    };
    let table = TABLE.lock().clone();
    pathres::open_following(&table, &path, |h, rel| {
        dir_view(h).connsock_stop(rel).map_err(stop_of)
    })
    .map(|(found, _)| found)
    .map_err(|f| {
        let s = status_of(f);
        // (an abstract name nobody holds is refused, as Linux's is: it has no file for `ENOENT` to be about)
        if s == ps::NOT_FOUND && matches!(a, unixshim::Addr::Abstract(_)) {
            return 111; // ECONNREFUSED
        }
        unixshim::connect_errno(s).unwrap_or_else(|| errno_of(s))
    })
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
pub(crate) static UMASK: AtomicU32 = AtomicU32::new(0o022);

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
        // (a socket node, SKT6: the permission bits are the ones its bind asked for)
        proto::file::KIND_SOCKET => (S_IFSOCK, 0o755),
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
    let _entry = crate::sig::enter();
    let mut st = core::mem::MaybeUninit::<Stat>::zeroed();
    if stat_path(path, st.as_mut_ptr(), false) != 0 {
        return -1;
    }
    pc_value(name)
}

/// `fpathconf`: `EBADF` for a descriptor that is not open, else the figure for `name`.
#[no_mangle]
pub extern "C" fn fpathconf(fd: c_int, name: c_int) -> core::ffi::c_long {
    let _entry = crate::sig::enter();
    if lookup(fd).is_none() {
        errno::set(9); // EBADF
        return -1;
    }
    pc_value(name)
}

#[no_mangle]
pub unsafe extern "C" fn stat(path: *const c_char, out: *mut Stat) -> c_int {
    let _entry = crate::sig::enter();
    stat_path(path, out, false)
}

#[no_mangle]
pub unsafe extern "C" fn lstat(path: *const c_char, out: *mut Stat) -> c_int {
    let _entry = crate::sig::enter();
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
    /// A memfd (DSC5): the VMO is a plain one, so a private mapping is a copy-on-write child of it and a refusal to map it writable is `EPERM`.
    pub memfd: bool,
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
    if f.vmo != 0 {
        return crate::fdkinds::memfd_map_source(&f, writable);
    }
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
                memfd: false,
            })
        }
        Err(s) if s == ps::BAD_REQUEST => Err(19),
        Err(s) => Err(errno_of(s.status())),
    }
}

/// `fstat` of a memfd (DSC5): a regular file of its content size, mode 0777 as Linux's, numbered by its VMO.
unsafe fn memfd_stat(f: &File, out: *mut Stat) -> c_int {
    let size = match f.stream_info() {
        Ok(i) => i.content_size,
        Err(e) => return fail(e),
    };
    let info = proto::file::StatInfo {
        kind: 1,
        size,
        mtime: 0,
        mode: 0o777,
        uid: proto::file::ABSENT,
        gid: proto::file::ABSENT,
        ino: rt::sys::koids(f.vmo).a1 as u64,
        dev: 0,
    };
    fill_stat(out, &info, 0, &[]);
    0
}

#[no_mangle]
pub unsafe extern "C" fn fstat(fd: c_int, out: *mut Stat) -> c_int {
    let _entry = crate::sig::enter();
    match lookup(fd) {
        Some(Entry::File(f)) if f.vmo != 0 => memfd_stat(&f, out),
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
        Some(Entry::Dead(_)) => {
            let info = proto::file::StatInfo {
                kind: 1,
                size: 0,
                mtime: 0,
                mode: 0o666,
                uid: proto::file::ABSENT,
                gid: proto::file::ABSENT,
                ino: 0,
                dev: 0,
            };
            fill_stat(out, &info, 0, &[]);
            (*out).st_mode = S_IFCHR | 0o666;
            0
        }
        Some(Entry::Socket(_) | Entry::Unix(_)) => {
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

/// Set advisory attribute `name` of the node at `path` to `value` (a `U64`).
fn set_posix(path: &[u8], name: &[u8], value: u64) -> Result<(), i32> {
    // (the node itself, `OPEN_NODE`: a socket node opens so, to take its mode; an open of it for data is ENXIO)
    let table = TABLE.lock().clone();
    let open = |flags: u16| {
        pathres::open_following(&table, path, |h, rel| {
            dir_view(h)
                .open_node_stop(rel, flags, rights::READ | rights::WRITE)
                .map_err(stop_of)
        })
        .map_err(status_of)
    };
    let mut f = match open(0) {
        Err(ps::IS_DIRECTORY) => open(pf::DIRECTORY)?.0,
        r => r?.0,
    };
    let r = f.attr_set(2, name, &value.to_le_bytes());
    f.close();
    Ok(r?)
}

#[no_mangle]
pub unsafe extern "C" fn chmod(path: *const c_char, mode: u32) -> c_int {
    let _entry = crate::sig::enter();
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
    let _entry = crate::sig::enter();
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
    let _entry = crate::sig::enter();
    match lookup(fd) {
        Some(Entry::File(f)) if f.vmo != 0 => 0, // (a memfd keeps no mode of its own)
        Some(Entry::Socket(_) | Entry::Unix(_)) => 0, // (nor does a socket's descriptor, as on Linux)
        Some(Entry::Dead(_)) => 0,                    // (nor a dead end: there is no node)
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
    let _entry = crate::sig::enter();
    match lookup(fd) {
        Some(Entry::File(f)) if f.vmo != 0 => 0,
        Some(Entry::Socket(_) | Entry::Unix(_) | Entry::Dead(_)) => 0,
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
    let _entry = crate::sig::enter();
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
    let _entry = crate::sig::enter();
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
    let _entry = crate::sig::enter();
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
    let _entry = crate::sig::enter();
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

/// Held by a reader of the terminal from the look at the bytes that wait to the take of them (never across a wait): two threads of this process read the front of the stream
/// one after the other, so that neither takes what the other's cut was made for.
static TTY_READ: Mutex<()> = Mutex::new(());

/// Read from a standard stream. On a terminal the end of input is the byte `0x04`, delivered in the stream like any other (SC4, OD467): a read peeks at the bytes that wait,
/// cuts at the first `0x04` (`proto::tty::eof_cut`) and takes exactly up to the cut. The bytes before it come out first, then a read takes the `0x04` alone and returns 0 (end of
/// input), and the bytes after it stay in the stream, for the next read of anyone who holds the terminal, a program started later included: this library keeps nothing back.
///
/// The rule, exactly: a read takes at most `n` bytes, all of them before the first `0x04` that waits, or that `0x04` alone (the result 0). Reads by threads of one process are
/// serialised from the look to the take. Readers in several processes are not (any holder of the terminal socket: a `fork`'s child, a duplicate given to a started program): if
/// another holder takes bytes between this one's look and take, the take reaches further than the cut was made for. A `0x04` in what it got ends the read there, and then both the
/// bytes after that `0x04` and the end of file itself are lost (the `0x04` is consumed, so the next read waits); only a kernel take-up-to-a-byte would be atomic. A line is only ever whole in the stream (the console server delivers a canonical line when it is finished), so no partial line
/// is cut; a read shorter than the line takes its first `n` bytes and the rest stays.
unsafe fn read_stream(
    fd: c_int,
    h: u64,
    buf: *mut u8,
    n: usize,
    gate: crate::descflags::Gate,
    pair: bool,
    // (a stream's step: its `prepare` has just looked at who may read, outside any held region)
    looked: bool,
) -> isize {
    if !is_tty(fd) {
        // (nothing to look at: straight into the caller's buffer, so that a pipe read allocates nothing)
        let out = core::slice::from_raw_parts_mut(buf, n.min(CHUNK));
        return match crate::sig::stream_read(h, out, gate, pair) {
            Err(e) if e == 4 || e == 11 || e == 12 => {
                errno::set(e); // EINTR, EAGAIN, or ENOMEM: no room to wait (never an end of file)
                -1
            }
            Ok(got) => got as isize,
            Err(_) => 0,
        };
    }
    if n == 0 {
        return 0;
    }
    let want = n.min(CHUNK);
    let mut seen: Vec<u8> = Vec::new();
    if seen.try_reserve_exact(want).is_err() {
        errno::set(12);
        return -1;
    }
    seen.resize(want, 0);
    // (VTIME is counted from the call, not from each retry after a lost race)
    let vtime_deadline =
        rt::sys::clock_get() + u64::from(crate::term::TERM_VTIME.load(Ordering::Relaxed)) * 100;
    let iov = [[seen.as_mut_ptr() as u64, want as u64]];
    const ENDS: u32 =
        rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED | rt::abi::signals::WRITE_CLOSED;
    loop {
        // (SGN11: from the background the read is SIGTTIN, or EIO; it is looked at again after every wait, and before the take)
        let wake = match if looked {
            Ok(0)
        } else {
            crate::jobctl::check(h, false)
        } {
            Ok(w) => w,
            Err(e) => {
                errno::set(e);
                return -1;
            }
        };
        // is something there: a peek that does not wait (nothing is taken)
        let there = rt::sys::socket_xferv(h, false, &iov, rt::abi::socket_read_flags::PEEK);
        match there.status() {
            Some(Status::Ok) if there.a1 != 0 => {}
            Some(Status::ShouldWait) => {
                if gate.flags() & NONBLOCK != 0 {
                    errno::set(11); // EAGAIN
                    return -1;
                }
                // (a terminal in non-canonical mode with VMIN = 0: the read gives up after VTIME tenths of a second, at once for 0)
                let timed = crate::term::TERM_RAWISH.load(Ordering::Relaxed) != 0
                    && crate::term::TERM_VMIN.load(Ordering::Relaxed) == 0;
                let deadline = if timed { vtime_deadline } else { u64::MAX };
                match crate::sig::wait_any(&[(h, ENDS | wake)], deadline, true) {
                    crate::sig::Wait::Timeout => return 0,
                    crate::sig::Wait::Interrupted => {
                        errno::set(4);
                        return -1;
                    }
                    crate::sig::Wait::NoRoom => {
                        errno::set(12);
                        return -1;
                    }
                    crate::sig::Wait::Ready(_) => continue,
                }
            }
            Some(Status::InvalidArgs) => {
                errno::set(14);
                return -1;
            }
            _ => return 0,
        }
        // the take: look again and take up to the cut, with no wait, one reader of this process at a time
        let _one = TTY_READ.lock();
        let looked = rt::sys::socket_xferv(h, false, &iov, rt::abi::socket_read_flags::PEEK);
        let got = match looked.status() {
            Some(Status::Ok) => looked.a1,
            // (another reader took what the wait saw: wait again)
            Some(Status::ShouldWait) => continue,
            Some(Status::PeerClosed) => return 0,
            Some(Status::InvalidArgs) => {
                errno::set(14);
                return -1;
            }
            _ => return 0,
        };
        let take = match proto::tty::eof_cut(&seen[..got]) {
            proto::tty::Cut::Data(k) => k,
            proto::tty::Cut::Eof => 1,
        };
        let into = [[buf as u64, take as u64]];
        let r = rt::sys::socket_xferv(h, false, &into, 0);
        let took = match r.status() {
            Some(Status::Ok) => r.a1,
            Some(Status::ShouldWait) => continue,
            Some(Status::PeerClosed) => return 0,
            Some(Status::InvalidArgs) => {
                errno::set(14);
                return -1;
            }
            _ => return 0,
        };
        // (what was taken is what was cut for, unless a reader of another process took first: the end-of-file byte ends the read where it is)
        let mine = core::slice::from_raw_parts(buf, took);
        return match mine.iter().position(|&b| b == proto::tty::EOF_BYTE) {
            Some(0) => 0,
            Some(i) => i as isize,
            None => took as isize,
        };
    }
}
