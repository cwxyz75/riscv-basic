//! `fcntl` record locks and `flock` (STR13, S4-SPEC section 7 item 6), over the file protocol's lock operations (`fileserver`, `filelock`).
//!
//! **Who holds a lock.** A `flock` lock is the **file connection's** (`File::ch`): a duplicated descriptor, a forked child and a started program share the connection, so
//! they share the lock, and the last close of the description ends it. A record lock (`fcntl`) is the **process's**: a *lock owner*, one channel per process and file, made
//! by `LOCK_OWNER` on the first lock of the file (`Owner`), through which every descriptor of the file asks. The server ends an owner's locks when its channel closes, which
//! a process's death does with the rest of its handles, so a killed holder frees its locks and the next waiter is granted.
//!
//! **Which file.** An owner is found by the file's `(st_dev, st_ino)` (an `FSTAT`), so two descriptors, opened by two names, share one. Closing any descriptor of a file
//! with an owner sends `UNLOCK` of everything on it first (POSIX), and then lets the owner go. A `fork` child closes its copies of the owners' channels (`fork_child`): the
//! locks are the parent's, and its death still releases them.
//!
//! **Waiting.** A request that may wait is sent with a channel of its own (one wait, one channel); the server answers at once, and when the request must wait writes one
//! message to that channel and closes it at the grant. The wait is `sig::wait_any` on the channel, so a signal ends it: `LOCK_CANCEL` then says whether the grant came first
//! (the call succeeds) or not (`EINTR`). A channel that closes with no message is a server that went (`ENOLCK`). A deadlock the server finds among its owners is `EDEADLK`:
//! the token an owner carries is the koid of an event the process made, which is what it is told apart by (a client could name another's: see `filelock`). A circle that runs through two servers is not found (it waits).
//!
//! A descriptor that is not a file (a pipe, a socket, an epoll set) takes the call as it always did: granted, nothing held.

use super::*;
use rt::abi::signals::{PEER_CLOSED, READABLE};

const F_RDLCK: i16 = 0;
const F_WRLCK: i16 = 1;
const F_UNLCK: i16 = 2;
const F_GETLK: c_int = 5;
const F_SETLKW: c_int = 7;
const LOCK_SH: c_int = 1;
const LOCK_EX: c_int = 2;
const LOCK_NB: c_int = 4;
const LOCK_UN: c_int = 8;
const EAGAIN: c_int = 11;
const EDEADLK: c_int = 35;
const ENOLCK: c_int = 37;
const EOVERFLOW: c_int = 75;

/// The process's lock owner of one file. It closes its channel when the last reference goes (a call that is using it keeps it until it ends).
struct Owner {
    dev: u64,
    ino: u64,
    ch: u64,
}

impl Drop for Owner {
    fn drop(&mut self) {
        rt::sys::handle_close(self.ch);
    }
}

/// The owners the process has, and the count of them (so that a `close` of a process that never locked asks for nothing).
static OWNERS: Mutex<Vec<Arc<Owner>>> = Mutex::new(Vec::new());
static COUNT: AtomicUsize = AtomicUsize::new(0);
/// The process's deadlock token: the koid of an event it made (0: not made yet), and the event's handle.
static TOKEN: AtomicU64 = AtomicU64::new(0);
static TOKEN_H: AtomicU64 = AtomicU64::new(0);

/// What a lock request's status is as an errno: the lock statuses, a server that has no locks (the device and process servers answer BAD_REQUEST) and a shortage are `ENOLCK`.
fn lock_errno(status: i32) -> c_int {
    match status {
        ps::LOCK_BUSY => EAGAIN,
        ps::DEADLOCK => EDEADLK,
        ps::LOCK_LIMIT | ps::BAD_REQUEST | -5 | -15 | ps::QUOTA => ENOLCK,
        s => errno_of(s),
    }
}

fn fail_lock(status: i32) -> c_int {
    errno::set(lock_errno(status));
    -1
}

/// The process's token, made at the first record lock.
fn token() -> Result<u64, c_int> {
    let t = TOKEN.load(Ordering::Acquire);
    if t != 0 {
        return Ok(t);
    }
    let e = rt::sys::event_create();
    if e.status != 0 {
        return Err(ENOLCK);
    }
    let h = e.a1 as u64;
    let koid = rt::sys::koids(h).a1 as u64;
    match TOKEN.compare_exchange(0, koid, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {
            TOKEN_H.store(h, Ordering::Release);
            Ok(koid)
        }
        Err(other) => {
            rt::sys::handle_close(h);
            Ok(other)
        }
    }
}

/// The file's ids on its server, or `None` for a server that has none (it takes no locks).
fn identity(f: &File) -> Result<Option<(u64, u64)>, c_int> {
    match conn(f.ch).fstat() {
        Ok(s) if s.info.ino != 0 => Ok(Some((s.info.dev, s.info.ino))),
        Ok(_) => Ok(None),
        Err(e) => Err(lock_errno(e.status())),
    }
}

fn find(dev: u64, ino: u64) -> Option<Arc<Owner>> {
    OWNERS
        .lock()
        .iter()
        .find(|o| o.dev == dev && o.ino == ino)
        .cloned()
}

/// The owner of `f`'s file, made if the process has none (`make`), or `None` if it has none and `make` is not set.
fn owner(f: &File, make: bool) -> Result<Option<Arc<Owner>>, c_int> {
    let Some((dev, ino)) = identity(f)? else {
        return Err(ENOLCK);
    };
    if let Some(o) = find(dev, ino) {
        return Ok(Some(o));
    }
    if !make {
        return Ok(None);
    }
    let token = token()?;
    let ch = match conn(f.ch).lock_owner(token, crate::sig::getpid() as u64) {
        Ok(fs) => fs.ch,
        Err(e) => return Err(lock_errno(e.status())),
    };
    let made = Arc::new(Owner { dev, ino, ch });
    let mut all = OWNERS.lock();
    // (two threads' first locks of one file made two: the first one in is the process's, the other, which holds nothing, closes)
    if let Some(o) = all.iter().find(|o| o.dev == dev && o.ino == ino) {
        return Ok(Some(o.clone()));
    }
    if all.try_reserve(1).is_err() {
        return Err(ENOLCK);
    }
    all.push(made.clone());
    COUNT.fetch_add(1, Ordering::Release);
    Ok(Some(made))
}

/// Ask for `start..end` on `fs` (a lock owner for a record lock, a file connection for `flock`) and, if `wait`, wait for it. `Err` is an errno.
fn take(fs: &mut Fs, shared: bool, start: u64, end: u64, wait: bool) -> Result<(), c_int> {
    if !wait {
        return fs
            .lock(shared, start, end)
            .map_err(|e| lock_errno(e.status()));
    }
    let c = rt::sys::channel_create();
    if c.status != 0 {
        return Err(ENOLCK);
    }
    let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
    // (`theirs` is the server's whatever the answer: it closes it)
    let ticket = match fs.lock_wait(shared, start, end, theirs) {
        Ok(0) => {
            rt::sys::handle_close(mine);
            return Ok(());
        }
        Ok(t) => t,
        Err(e) => {
            rt::sys::handle_close(mine);
            return Err(lock_errno(e.status()));
        }
    };
    let r = loop {
        match crate::sig::wait_any(&[(mine, READABLE | PEER_CLOSED)], u64::MAX, true) {
            crate::sig::Wait::Ready(_) => {
                let mut b = [0u8; 8];
                // (one message is the grant; a channel that closed with none is a server that dropped the wait)
                let got =
                    rt::sys::channel_read(mine, b.as_mut_ptr(), b.len(), core::ptr::null_mut(), 0);
                break if got.status == 0 { Ok(()) } else { Err(ENOLCK) };
            }
            crate::sig::Wait::Timeout => continue,
            crate::sig::Wait::Interrupted => break ended(fs, ticket, mine, 4),
            crate::sig::Wait::NoRoom => break ended(fs, ticket, mine, 12),
        }
    };
    rt::sys::handle_close(mine);
    r
}

/// A wait that is given up (a signal, or no room to wait): `Ok` if the grant came first, else `Err(errno)`. When the server cannot say, the channel does: the grant is a
/// message on it.
fn ended(fs: &mut Fs, ticket: u64, mine: u64, errno: c_int) -> Result<(), c_int> {
    match fs.lock_cancel(ticket) {
        Ok(true) => Err(errno),
        Ok(false) => Ok(()),
        Err(_) => {
            let mut b = [0u8; 8];
            let got =
                rt::sys::channel_read(mine, b.as_mut_ptr(), b.len(), core::ptr::null_mut(), 0);
            if got.status == 0 {
                Ok(())
            } else {
                Err(errno)
            }
        }
    }
}

/// `flock`.
pub(crate) fn flock(fd: c_int, op: c_int) -> c_int {
    let entry = lookup(fd);
    let Some(entry) = entry else {
        errno::set(9);
        return -1;
    };
    let nb = op & LOCK_NB != 0;
    let kind = op & !LOCK_NB;
    if !matches!(kind, LOCK_SH | LOCK_EX | LOCK_UN) {
        errno::set(22);
        return -1;
    }
    let Entry::File(f) = entry else {
        // (a descriptor that is not a file: granted, nothing held, as before)
        return 0;
    };
    let mut fs = conn(f.ch);
    let r = if kind == LOCK_UN {
        fs.unlock(0, proto::file::lock::END)
            .map_err(|e| lock_errno(e.status()))
    } else {
        take(&mut fs, kind == LOCK_SH, 0, proto::file::lock::END, !nb)
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

/// `fcntl`'s `F_GETLK`, `F_SETLK` and `F_SETLKW`: `arg` is the `struct flock` (`short l_type, short l_whence, long l_start, long l_len, int l_pid`).
pub(crate) fn fcntl_lock(fd: c_int, cmd: c_int, arg: usize) -> c_int {
    let Some(entry) = lookup(fd) else {
        errno::set(9);
        return -1;
    };
    let Entry::File(f) = entry else {
        // (not a file: as before, granted and nothing held, and `F_GETLK` says nothing is locked)
        if cmd == F_GETLK && arg != 0 {
            // SAFETY: the caller passes a `struct flock` for F_GETLK; `l_type` is its first field (a `short`)
            unsafe { *(arg as *mut i16) = F_UNLCK };
        }
        return 0;
    };
    if arg == 0 {
        errno::set(14);
        return -1;
    }
    // SAFETY: the caller passes a `struct flock` (the C contract of `fcntl`); the fields are read as that struct's.
    let (ty, whence, l_start, l_len) = unsafe {
        let p = arg as *const u8;
        (
            *(p as *const i16),
            *(p.add(2) as *const i16),
            *(p.add(8) as *const i64),
            *(p.add(16) as *const i64),
        )
    };
    let (start, end) = match range(&f, whence, l_start, l_len) {
        Ok(r) => r,
        Err(e) => {
            errno::set(e);
            return -1;
        }
    };
    match (cmd, ty) {
        (F_GETLK, F_RDLCK | F_WRLCK) => getlk(&f, arg, ty == F_RDLCK, start, end),
        (F_GETLK, _) => {
            errno::set(22);
            -1
        }
        (_, F_UNLCK) => match owner(&f, false) {
            // (nothing was ever locked here: nothing to let go)
            Ok(None) => 0,
            Ok(Some(o)) => match conn(o.ch).unlock(start, end) {
                Ok(()) => 0,
                Err(e) => fail_lock(e.status()),
            },
            Err(e) => {
                errno::set(e);
                -1
            }
        },
        (_, F_RDLCK | F_WRLCK) => {
            // (the descriptor must be open for what the lock is for)
            if (ty == F_RDLCK && !f.readable) || (ty == F_WRLCK && !f.writable) {
                errno::set(9);
                return -1;
            }
            let o = match owner(&f, true) {
                Ok(Some(o)) => o,
                Ok(None) => return 0,
                Err(e) => {
                    errno::set(e);
                    return -1;
                }
            };
            match take(&mut conn(o.ch), ty == F_RDLCK, start, end, cmd == F_SETLKW) {
                Ok(()) => 0,
                Err(e) => {
                    errno::set(e);
                    -1
                }
            }
        }
        _ => {
            errno::set(22);
            -1
        }
    }
}

fn getlk(f: &File, arg: usize, shared: bool, start: u64, end: u64) -> c_int {
    let o = match owner(f, true) {
        Ok(Some(o)) => o,
        Ok(None) => return 0,
        Err(e) => {
            errno::set(e);
            return -1;
        }
    };
    match conn(o.ch).test_lock(shared, start, end) {
        Ok(found) => {
            // SAFETY: as in `fcntl_lock`, `arg` is the caller's `struct flock`, written as that struct.
            unsafe {
                let p = arg as *mut u8;
                match found {
                    None => *(p as *mut i16) = F_UNLCK,
                    Some(c) => {
                        *(p as *mut i16) = if c.kind == proto::file::lock::SHARED {
                            F_RDLCK
                        } else {
                            F_WRLCK
                        };
                        *(p.add(2) as *mut i16) = 0;
                        *(p.add(8) as *mut i64) = c.start as i64;
                        *(p.add(16) as *mut i64) = if c.end == proto::file::lock::END {
                            0
                        } else {
                            (c.end - c.start) as i64
                        };
                        *(p.add(24) as *mut i32) = c.pid as i32;
                    }
                }
            }
            0
        }
        Err(e) => fail_lock(e.status()),
    }
}

/// The byte range a `struct flock` names, `start..end` with `lock::END` for "to the end of the file" (`l_len` 0). `Err` is an errno.
fn range(f: &File, whence: i16, l_start: i64, l_len: i64) -> Result<(u64, u64), c_int> {
    let base: i64 = match whence {
        0 => 0,
        1 => {
            if f.stream != 0 {
                let r = rt::sys::stream_seek(f.stream, 1, 0);
                if r.status != 0 {
                    return Err(errno_of(stream_err(r.status)));
                }
                r.a1 as i64
            } else {
                f.with_pos(|p| *p) as i64
            }
        }
        2 => {
            let size = if f.stream != 0 {
                f.stream_info().map(|i| i.content_size).map_err(errno_of)?
            } else {
                conn(f.ch).size().map_err(|e| errno_of(e.status()))?
            };
            size as i64
        }
        _ => return Err(22),
    };
    let s = base.checked_add(l_start).ok_or(EOVERFLOW)?;
    let (lo, hi) = if l_len > 0 {
        (s, s.checked_add(l_len).ok_or(EOVERFLOW)?)
    } else if l_len < 0 {
        // (a negative length is the bytes before the start)
        (s.checked_add(l_len).ok_or(EOVERFLOW)?, s)
    } else {
        (s, -1)
    };
    if lo < 0 {
        return Err(22);
    }
    Ok((
        lo as u64,
        if hi < 0 {
            proto::file::lock::END
        } else {
            hi as u64
        },
    ))
}

/// A descriptor of a file is being closed (`close`, or a `dup2` that replaces it): the process's record locks on that file end, then its owner goes.
pub(super) fn closing(e: &Entry) {
    if COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    // (a `vfork` child shares the process's locks and has a descriptor table of its own: what it closes does not end the parent's locks)
    if crate::spawn::in_vfork_child() {
        return;
    }
    let Entry::File(f) = e else {
        return;
    };
    let Ok(Some((dev, ino))) = identity(f) else {
        return;
    };
    let gone = {
        let mut all = OWNERS.lock();
        let Some(i) = all.iter().position(|o| o.dev == dev && o.ino == ino) else {
            return;
        };
        COUNT.fetch_sub(1, Ordering::Release);
        all.swap_remove(i)
    };
    // (said, not left to the close of the channel, so that what it frees is free when this returns; the waits of other threads of the process on this owner end
    // first, so that none of them is granted a lock that is let go of as it arrives)
    let _ = conn(gone.ch).lock_cancel(0);
    let _ = conn(gone.ch).unlock(0, proto::file::lock::END);
}

/// In a `fork` parent, as the snapshot is planned: the owners are held (the guard forgotten) until the child is started or the fork given up, so that the
/// child's copy of them is whole.
pub(super) fn fork_hold() {
    core::mem::forget(OWNERS.lock());
}

/// The parent lets go of what `fork_hold` took.
pub(super) fn fork_release() {
    // SAFETY: `fork_hold` took the lock and forgot its guard, and every path of the fork gives it up once (`fork_abort` for a fork given up, `fork_release` for
    // one that started its child); nothing else keeps a guard of it in the meantime.
    unsafe { OWNERS.force_unlock() };
}

/// In a `fork` child: the owners are the parent's (their channels are closed here, so the parent's death still ends its locks) and the child's token is its own.
pub(super) fn fork_child() {
    // (the child's copy of the lock is held, as the parent held it across the snapshot; no one else is here to hold it)
    // SAFETY: the copy was made while `fork_hold`'s lock was held and has no guard in this process: this is the child's one thread, which gives it up.
    unsafe { OWNERS.force_unlock() };
    // (the `Arc`s are the copied memory's, dropped here, and drop closes each channel)
    OWNERS.lock().clear();
    COUNT.store(0, Ordering::Release);
    let h = TOKEN_H.swap(0, Ordering::AcqRel);
    if h != 0 {
        rt::sys::handle_close(h);
    }
    TOKEN.store(0, Ordering::Release);
}
