//! Barriers, read-write locks and semaphores on the kernel's futexes, process-private or process-shared (OF5, OD265, OD270).
//!
//! Every object has a `flags` word: 0 for the default **private** one, whose calls are the plain futex calls of this process, and `PTHREAD_PROCESS_SHARED` (1) for a shared
//! one, whose calls name the futex by the VMO and the offset of the word (`futex_flags::SHARED`), so that the processes that map the memory (a `MAP_SHARED` mapping, a file's,
//! what a `fork` child inherits) wait and wake on one word. A read-write lock waits on its one state word with a **bitset**: readers and writers sleep on the same word and
//! each wake names the kind it wants.

use crate::errno;
use crate::thread::{deadline_of_ptr, wait_on, wake_on, Timespec};
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_uint, c_void};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use rt::abi::futex_flags::SHARED;
use rt::abi::status::Status;
use rt::sync::Mutex;

const EBUSY: c_int = 16;
const EINVAL: c_int = 22;
const EAGAIN: c_int = 11;
const ETIMEDOUT: c_int = 110;
const EOVERFLOW: c_int = 75;
const ENOENT: c_int = 2;
const EEXIST: c_int = 17;
const ENAMETOOLONG: c_int = 36;
const ENOMEM: c_int = 12;

/// The futex flags of an object whose `flags` word is `flags` (1: process-shared).
fn futex_flags(flags: u32) -> u64 {
    if flags & 1 != 0 {
        SHARED
    } else {
        0
    }
}

/// Wait on `w` as a sleeper of the kinds in `bits` (a bitset wait: a wake that names other kinds leaves it asleep).
fn wait_bits(w: &AtomicU32, expected: u32, deadline: u64, flags: u64, bits: u32) -> rt::Ret {
    crate::thread::wait_flags(w, expected, deadline, flags, bits)
}

fn wake_bits(w: &AtomicU32, count: u32, flags: u64, bits: u32) {
    crate::thread::wake_flags(w, count, flags, bits);
}

// ---- attributes (the same for barriers and read-write locks: the one question is whether the object is shared) ----

#[repr(C)]
pub struct PsAttr {
    pshared: c_uint,
}

fn attr_set(a: *mut PsAttr, shared: c_int) -> c_int {
    match shared {
        0 | 1 => {
            // SAFETY: the caller's attribute object.
            unsafe { (*a).pshared = shared as c_uint };
            0
        }
        _ => EINVAL,
    }
}

macro_rules! attr_calls {
    ($init:ident, $destroy:ident, $set:ident, $get:ident) => {
        #[no_mangle]
        pub unsafe extern "C" fn $init(a: *mut PsAttr) -> c_int {
            (*a).pshared = 0;
            0
        }
        #[no_mangle]
        pub extern "C" fn $destroy(_a: *mut PsAttr) -> c_int {
            0
        }
        #[no_mangle]
        pub extern "C" fn $set(a: *mut PsAttr, shared: c_int) -> c_int {
            attr_set(a, shared)
        }
        #[no_mangle]
        pub unsafe extern "C" fn $get(a: *const PsAttr, shared: *mut c_int) -> c_int {
            *shared = (*a).pshared as c_int;
            0
        }
    };
}

attr_calls!(
    pthread_barrierattr_init,
    pthread_barrierattr_destroy,
    pthread_barrierattr_setpshared,
    pthread_barrierattr_getpshared
);
attr_calls!(
    pthread_rwlockattr_init,
    pthread_rwlockattr_destroy,
    pthread_rwlockattr_setpshared,
    pthread_rwlockattr_getpshared
);

// ---- barriers ----

/// A barrier (`pthread_barrier_t`, 32 bytes). `in_use` counts the threads inside `pthread_barrier_wait` (bit 31: a destroy is waiting for them to leave), so that a barrier
/// may be destroyed, and its memory reused, as soon as every thread has returned from the wait. `lock` is a small mutex over `arrived`; `gen` changes when the last thread arrives,
/// and the others sleep until it does.
#[repr(C)]
pub struct Barrier {
    in_use: AtomicU32,
    lock: AtomicU32,
    arrived: u32,
    count: u32,
    gen: AtomicU32,
    flags: u32,
    reserved: u64,
}

const DESTROYING: u32 = 1 << 31;
/// `PTHREAD_BARRIER_SERIAL_THREAD`.
const SERIAL_THREAD: c_int = -1;

#[no_mangle]
pub unsafe extern "C" fn pthread_barrier_init(
    b: *mut Barrier,
    attr: *const PsAttr,
    count: c_uint,
) -> c_int {
    if count == 0 {
        return EINVAL;
    }
    (*b).in_use.store(0, Ordering::Relaxed);
    (*b).lock.store(0, Ordering::Relaxed);
    (*b).arrived = 0;
    (*b).count = count;
    (*b).gen.store(0, Ordering::Relaxed);
    (*b).flags = if attr.is_null() { 0 } else { (*attr).pshared };
    (*b).reserved = 0;
    0
}

/// Wait until `count` threads have arrived; the last gets `PTHREAD_BARRIER_SERIAL_THREAD` and the others 0.
#[no_mangle]
pub unsafe extern "C" fn pthread_barrier_wait(b: *mut Barrier) -> c_int {
    // (everything about the barrier is read before the thread leaves it: once `in_use` drops the memory may be gone)
    let flags = futex_flags((*b).flags);
    (*b).in_use.fetch_add(1, Ordering::SeqCst);
    lock(&(*b).lock, flags);
    (*b).arrived += 1;
    let serial = (*b).arrived == (*b).count;
    let rc = if serial {
        (*b).arrived = 0;
        (*b).gen.fetch_add(1, Ordering::SeqCst);
        unlock(&(*b).lock, flags);
        wake_on(&(*b).gen, u32::MAX, flags);
        SERIAL_THREAD
    } else {
        let g = (*b).gen.load(Ordering::SeqCst);
        unlock(&(*b).lock, flags);
        while (*b).gen.load(Ordering::SeqCst) == g {
            wait_on(&(*b).gen, g, u64::MAX, flags);
        }
        0
    };
    let old = (*b).in_use.fetch_sub(1, Ordering::SeqCst);
    if old == DESTROYING | 1 {
        // (the address only: the destroying thread may already have the memory back)
        wake_on(&(*b).in_use, u32::MAX, flags);
    }
    rc
}

/// Destroy a barrier: `EBUSY` while threads wait at it, and otherwise after the threads that have just been let go have left the wait.
#[no_mangle]
pub unsafe extern "C" fn pthread_barrier_destroy(b: *mut Barrier) -> c_int {
    // (under the lock: `arrived` is the lock's)
    let flags = futex_flags((*b).flags);
    lock(&(*b).lock, flags);
    let busy = (*b).arrived != 0;
    unlock(&(*b).lock, flags);
    if busy {
        return EBUSY;
    }
    (*b).in_use.fetch_or(DESTROYING, Ordering::SeqCst);
    loop {
        let v = (*b).in_use.load(Ordering::SeqCst);
        if v & !DESTROYING == 0 {
            return 0;
        }
        wait_on(&(*b).in_use, v, u64::MAX, flags);
    }
}

/// A 0/1/2 mutex over a word (the barrier's own).
fn lock(w: &AtomicU32, flags: u64) {
    if w.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
    {
        return;
    }
    while w.swap(2, Ordering::Acquire) != 0 {
        wait_on(w, 2, u64::MAX, flags);
    }
}

fn unlock(w: &AtomicU32, flags: u64) {
    if w.swap(0, Ordering::Release) == 2 {
        wake_on(w, 1, flags);
    }
}

// ---- read-write locks ----

/// A read-write lock (`pthread_rwlock_t`, 16 bytes), one 64-bit word and the flags. The low half is the futex word: bit 31 a writer holds it, the rest the readers that do. The high
/// half counts the sleepers, readers (bits 32 to 47, sleeping with bitset 1) and writers (bits 48 to 63, bitset 2), so that an unlock is one atomic step whose result says who to wake
/// (and touches nothing after it: the lock may be destroyed and its memory reused as soon as the last holder has let go) and one that finds nobody asleep makes no call. Readers are
/// preferred (a reader gets in while no writer holds it), as glibc's default is: a thread that holds a read lock may take another without waiting for a writer that waits behind
/// the first.
#[repr(C)]
pub struct RwLock {
    word: AtomicU64,
    flags: u32,
    reserved: u32,
}

const WRITER: u32 = 1 << 31;
const READER_BITS: u32 = 1;
const WRITER_BITS: u32 = 2;
const MAX_READERS: u32 = WRITER - 2;
const RWAIT: u64 = 1 << 32;
const WWAIT: u64 = 1 << 48;

// (the futex word is the low half of `word`)
const _: () = assert!(cfg!(target_endian = "little"));

impl RwLock {
    fn futex(&self) -> &AtomicU32 {
        // SAFETY: the low half of an 8-byte aligned word, on a little-endian machine.
        unsafe { &*(self.word.as_ptr() as *const AtomicU32) }
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_init(l: *mut RwLock, attr: *const PsAttr) -> c_int {
    (*l).word.store(0, Ordering::Relaxed);
    (*l).flags = if attr.is_null() { 0 } else { (*attr).pshared };
    (*l).reserved = 0;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_destroy(l: *mut RwLock) -> c_int {
    if (*l).word.load(Ordering::SeqCst) as u32 != 0 {
        return EBUSY;
    }
    0
}

#[derive(Clone, Copy, PartialEq)]
enum Wait {
    Forever,
    Never,
    Until(u64),
}

unsafe fn rd_lock(l: *mut RwLock, wait: Wait) -> c_int {
    let flags = futex_flags((*l).flags);
    loop {
        let w = (*l).word.load(Ordering::SeqCst);
        let s = w as u32;
        if s & WRITER == 0 {
            if s >= MAX_READERS {
                return EAGAIN;
            }
            if (*l)
                .word
                .compare_exchange(w, w + 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return 0;
            }
            continue;
        }
        let deadline = match wait {
            Wait::Never => return EBUSY,
            Wait::Forever => u64::MAX,
            Wait::Until(ms) => ms,
        };
        (*l).word.fetch_add(RWAIT, Ordering::SeqCst);
        let r = wait_bits((*l).futex(), s, deadline, flags, READER_BITS);
        (*l).word.fetch_sub(RWAIT, Ordering::SeqCst);
        if r.status() == Some(Status::TimedOut) {
            return ETIMEDOUT;
        }
    }
}

unsafe fn wr_lock(l: *mut RwLock, wait: Wait) -> c_int {
    let flags = futex_flags((*l).flags);
    loop {
        let w = (*l).word.load(Ordering::SeqCst);
        if w as u32 == 0 {
            if (*l)
                .word
                .compare_exchange(
                    w,
                    w | u64::from(WRITER),
                    Ordering::Acquire,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                return 0;
            }
            continue;
        }
        let deadline = match wait {
            Wait::Never => return EBUSY,
            Wait::Forever => u64::MAX,
            Wait::Until(ms) => ms,
        };
        // (counted before the value is looked at for the last time: an unlock that does not see the count has changed the value)
        (*l).word.fetch_add(WWAIT, Ordering::SeqCst);
        let s = (*l).word.load(Ordering::SeqCst) as u32;
        let mut timed_out = false;
        if s != 0 {
            timed_out = wait_bits((*l).futex(), s, deadline, flags, WRITER_BITS).status()
                == Some(Status::TimedOut);
        }
        (*l).word.fetch_sub(WWAIT, Ordering::SeqCst);
        if timed_out {
            return ETIMEDOUT;
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_rdlock(l: *mut RwLock) -> c_int {
    rd_lock(l, Wait::Forever)
}
#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_tryrdlock(l: *mut RwLock) -> c_int {
    rd_lock(l, Wait::Never)
}
#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_timedrdlock(l: *mut RwLock, abs: *const Timespec) -> c_int {
    rd_lock(l, Wait::Until(deadline_of_ptr(abs)))
}
#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_wrlock(l: *mut RwLock) -> c_int {
    wr_lock(l, Wait::Forever)
}
#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_trywrlock(l: *mut RwLock) -> c_int {
    wr_lock(l, Wait::Never)
}
#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_timedwrlock(l: *mut RwLock, abs: *const Timespec) -> c_int {
    wr_lock(l, Wait::Until(deadline_of_ptr(abs)))
}

/// Let go of a read lock or the write lock, whichever the caller holds (the lock does not know the thread). One atomic step; the wakes use the address alone.
#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_unlock(l: *mut RwLock) -> c_int {
    let flags = futex_flags((*l).flags);
    let w = (*l).word.load(Ordering::SeqCst);
    if w as u32 == 0 {
        return EINVAL; // (not held)
    }
    let futex = (*l).futex() as *const AtomicU32;
    if w as u32 & WRITER != 0 {
        let old = (*l).word.fetch_sub(u64::from(WRITER), Ordering::SeqCst);
        // every sleeping reader, and one writer: they compete for it
        // SAFETY: the address only (the lock may be gone already).
        if (old >> 32) & 0xffff != 0 {
            wake_bits(&*futex, u32::MAX, flags, READER_BITS);
        }
        if old >> 48 != 0 {
            wake_bits(&*futex, 1, flags, WRITER_BITS);
        }
    } else {
        let old = (*l).word.fetch_sub(1, Ordering::SeqCst);
        if old as u32 == 1 && old >> 48 != 0 {
            // SAFETY: as above.
            wake_bits(&*futex, 1, flags, WRITER_BITS);
        }
    }
    0
}

// ---- semaphores ----

/// A semaphore (`sem_t`, 32 bytes). `word`: the low half is the value (and the futex word), the high half counts the threads asleep or about to sleep on it, so that a post is
/// one atomic step whose result says whether to wake (and touches nothing after it: the semaphore may be destroyed as soon as the last waiter has taken its count) and a post with
/// nobody waiting makes no call. `flags` 1: the semaphore is process-shared (`sem_init` with a non-zero `pshared`, and every named semaphore).
#[repr(C)]
pub struct Sem {
    word: AtomicU64,
    flags: u32,
    magic: AtomicU32,
    reserved: [u64; 2],
}

const SEM_VALUE_MAX: u32 = 2_147_483_647;
const SEM_WAITER: u64 = 1 << 32;
/// What a named semaphore's file says once the semaphore in it is made.
const SEM_MAGIC: u32 = 0x5345_4d31;

impl Sem {
    fn futex(&self) -> &AtomicU32 {
        // SAFETY: the low half of an 8-byte aligned word, on a little-endian machine.
        unsafe { &*(self.word.as_ptr() as *const AtomicU32) }
    }
}

#[no_mangle]
pub unsafe extern "C" fn sem_init(s: *mut Sem, pshared: c_int, value: c_uint) -> c_int {
    if value > SEM_VALUE_MAX {
        errno::set(EINVAL);
        return -1;
    }
    (*s).word.store(u64::from(value), Ordering::Relaxed);
    (*s).flags = c_uint::from(pshared != 0);
    (*s).magic.store(0, Ordering::Relaxed);
    (*s).reserved = [0; 2];
    0
}

#[no_mangle]
pub extern "C" fn sem_destroy(_s: *mut Sem) -> c_int {
    0
}

#[no_mangle]
pub unsafe extern "C" fn sem_post(s: *mut Sem) -> c_int {
    let flags = futex_flags((*s).flags);
    let futex = (*s).futex() as *const AtomicU32;
    let old = loop {
        let w = (*s).word.load(Ordering::SeqCst);
        if w as u32 == SEM_VALUE_MAX {
            errno::set(EOVERFLOW);
            return -1;
        }
        if (*s)
            .word
            .compare_exchange(w, w + 1, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            break w;
        }
    };
    // (a waiter counts itself before it looks at the value for the last time, so one that this does not see sees the value; the semaphore is not touched again)
    if old >> 32 != 0 {
        // SAFETY: the address only.
        wake_on(&*futex, 1, flags);
    }
    0
}

unsafe fn sem_take(s: *mut Sem, wait: Wait) -> c_int {
    let flags = futex_flags((*s).flags);
    loop {
        let w = (*s).word.load(Ordering::SeqCst);
        if w as u32 > 0 {
            if (*s)
                .word
                .compare_exchange(w, w - 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return 0;
            }
            continue;
        }
        let deadline = match wait {
            Wait::Never => {
                errno::set(EAGAIN);
                return -1;
            }
            Wait::Forever => u64::MAX,
            Wait::Until(ms) => ms,
        };
        (*s).word.fetch_add(SEM_WAITER, Ordering::SeqCst);
        let r = wait_on((*s).futex(), 0, deadline, flags);
        (*s).word.fetch_sub(SEM_WAITER, Ordering::SeqCst);
        if r.status() == Some(Status::TimedOut) {
            errno::set(ETIMEDOUT);
            return -1;
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn sem_wait(s: *mut Sem) -> c_int {
    sem_take(s, Wait::Forever)
}

#[no_mangle]
pub unsafe extern "C" fn sem_trywait(s: *mut Sem) -> c_int {
    sem_take(s, Wait::Never)
}

#[no_mangle]
pub unsafe extern "C" fn sem_timedwait(s: *mut Sem, abs: *const Timespec) -> c_int {
    if (*abs).tv_nsec < 0 || (*abs).tv_nsec >= 1_000_000_000 {
        // (a value that can be had without waiting is still had, but a time that is not one is refused)
        if (*s).word.load(Ordering::SeqCst) as u32 == 0 {
            errno::set(EINVAL);
            return -1;
        }
    }
    sem_take(s, Wait::Until(deadline_of_ptr(abs)))
}

#[no_mangle]
pub unsafe extern "C" fn sem_getvalue(s: *mut Sem, out: *mut c_int) -> c_int {
    *out = (*s).word.load(Ordering::SeqCst) as u32 as c_int;
    0
}

// ---- named semaphores ----
//
// A named semaphore is a file under `/tmp` (`/tmp/sem.NAME`, as glibc keeps its in `/dev/shm`) of one page, mapped `MAP_SHARED`: the mapping is the file's VMO, so
// every process that opens the name maps the same page and the semaphore in it is process-shared. The creator makes the file with `O_EXCL`, sizes it and initialises the
// semaphore, and marks it ready last; an opener that finds the file waits for the mark. A process that opens one name twice gets the same address both times until
// `sem_unlink` (POSIX), which this table is for.

const NAMED_LEN: usize = 4096;
/// How long an opener waits for a creator to size and mark the file (milliseconds).
const READY_MS: u64 = 1000;
/// Where in a semaphore (and so in its file) the nonce is that tells one made under a name from another made later under it.
const NONCE_AT: i64 = 16;

/// A number no two semaphores made by the same name share in practice (the clock, the thread, a count).
fn nonce() -> u64 {
    static COUNT: AtomicU64 = AtomicU64::new(1);
    rt::sys::clock_ns()
        ^ (u64::from(crate::thread::my_tid()) << 40)
        ^ COUNT.fetch_add(1, Ordering::Relaxed).rotate_left(52)
}

/// Whether `path` still names the semaphore at `sem` (the nonce in the file is the one in the mapping): a file read, which is the page the mapping shows.
unsafe fn still_named(path: *const c_char, sem: *const Sem) -> bool {
    let fd = crate::fd::open(path, O_RDWR, 0);
    if fd < 0 {
        return false;
    }
    let mut got = 0u64;
    let ok = crate::fd::lseek(fd, NONCE_AT, 0) == NONCE_AT
        && crate::fd::read(fd, &mut got as *mut u64 as *mut c_void, 8) == 8;
    crate::fd::close(fd);
    ok && got == (*sem).reserved[0]
}
const NAME_MAX: usize = 255;

struct Named {
    sem: usize,
    name: Vec<u8>,
    refs: usize,
    /// Cleared by `sem_unlink` in this process: the name no longer finds it, but its handles stay good until closed.
    linked: bool,
}

static NAMED: Mutex<Vec<Named>> = Mutex::new(Vec::new());

/// `/tmp/sem.NAME` for a semaphore `name` (`/NAME`, one slash, first, then at least one character), NUL terminated; the errno if the name is no good.
fn named_path(name: *const c_char) -> Result<(Vec<u8>, Vec<u8>), c_int> {
    named_path_in(name, b"/tmp/sem.")
}

/// `prefix` and the name's part after its slash, NUL terminated (`named_path`'s rule, for another family of names).
fn named_path_in(name: *const c_char, prefix: &[u8]) -> Result<(Vec<u8>, Vec<u8>), c_int> {
    if name.is_null() {
        return Err(EINVAL);
    }
    // SAFETY: the caller's NUL-terminated string.
    let bytes = unsafe { core::ffi::CStr::from_ptr(name) }.to_bytes();
    if bytes.len() < 2 || bytes[0] != b'/' || bytes[1..].contains(&b'/') {
        return Err(EINVAL);
    }
    if bytes.len() - 1 > NAME_MAX - 4 {
        return Err(ENAMETOOLONG);
    }
    let mut path = Vec::new();
    if path.try_reserve(bytes.len() + 16).is_err() {
        return Err(ENOMEM);
    }
    path.extend_from_slice(prefix);
    path.extend_from_slice(&bytes[1..]);
    path.push(0);
    Ok((path, bytes.to_vec()))
}

const O_RDWR: c_int = 2;
const O_CREAT: c_int = 0x40;
const O_EXCL: c_int = 0x80;
const PROT_RW: c_int = 3;
const MAP_SHARED: c_int = 1;

const O_TRUNC: c_int = 0x200;

/// `shm_open(name, oflag, mode)`: a POSIX shared memory object is a file `/tmp/shm.NAME` (as a semaphore is `/tmp/sem.NAME`) (descriptors here are not close-on-exec at all: `open` ignores `O_CLOEXEC`); it is the file's pages
/// that `mmap(MAP_SHARED)` of the descriptor shares, between processes that open the same name. `oflag` is `O_RDONLY` or `O_RDWR` with `O_CREAT`, `O_EXCL` and `O_TRUNC`
/// (`EINVAL` for any other bit); the name is `/NAME` as for `sem_open`.
#[no_mangle]
pub unsafe extern "C" fn shm_open(name: *const c_char, oflag: c_int, mode: c_uint) -> c_int {
    let (path, _) = match named_path_in(name, b"/tmp/shm.") {
        Ok(p) => p,
        Err(e) => {
            errno::set(e);
            return -1;
        }
    };
    if oflag & !(3 | O_CREAT | O_EXCL | O_TRUNC) != 0 || oflag & 3 == 3 || oflag & 3 == 1 {
        errno::set(EINVAL);
        return -1;
    }
    crate::fd::open(path.as_ptr() as *const c_char, oflag, mode as c_int)
}

/// `shm_unlink(name)`: remove the name; mappings and descriptors already made keep the object. `ENOENT` for a name nobody made.
#[no_mangle]
pub unsafe extern "C" fn shm_unlink(name: *const c_char) -> c_int {
    match named_path_in(name, b"/tmp/shm.") {
        Ok((path, _)) => crate::fd::unlink(path.as_ptr() as *const c_char),
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

/// `sem_open(name, oflag, mode, value)`: the last two only with `O_CREAT` (read here as plain arguments, which is how a variadic call passes them).
#[no_mangle]
pub unsafe extern "C" fn sem_open(
    name: *const c_char,
    oflag: c_int,
    _mode: c_uint,
    value: c_uint,
) -> *mut Sem {
    let failed = core::ptr::null_mut();
    let (path, key) = match named_path(name) {
        Ok(p) => p,
        Err(e) => {
            errno::set(e);
            return failed;
        }
    };
    let create = oflag & O_CREAT != 0;
    let excl = create && oflag & O_EXCL != 0;
    if create && value > SEM_VALUE_MAX {
        errno::set(EINVAL);
        return failed;
    }
    let mut table = NAMED.lock();
    // (an entry whose name now finds another semaphore, or none, was unlinked by another process: the name is looked up again)
    for n in table.iter_mut().filter(|n| n.linked && n.name == key) {
        if !still_named(path.as_ptr() as *const c_char, n.sem as *const Sem) {
            n.linked = false;
        }
    }
    if let Some(n) = table.iter_mut().find(|n| n.linked && n.name == key) {
        if excl {
            errno::set(EEXIST);
            return failed;
        }
        n.refs += 1;
        return n.sem as *mut Sem;
    }
    // (a name made by another process, or unlinked and made again, is found by the file)
    let mut made = false;
    let mut fd = -1;
    for _ in 0..4 {
        if create {
            fd = crate::fd::open(
                path.as_ptr() as *const c_char,
                O_RDWR | O_CREAT | O_EXCL,
                0o600,
            );
            if fd >= 0 {
                made = true;
                break;
            }
            if errno::get() != EEXIST || excl {
                return failed;
            }
        }
        fd = crate::fd::open(path.as_ptr() as *const c_char, O_RDWR, 0);
        if fd >= 0 || !create || errno::get() != ENOENT {
            break; // (a name unlinked between the two opens is made again)
        }
    }
    if fd < 0 {
        return failed; // (errno is the file system's: ENOENT for a name nobody made)
    }
    if made && crate::fd::ftruncate(fd, NAMED_LEN as i64) != 0 {
        let e = errno::get();
        crate::fd::close(fd);
        crate::fd::unlink(path.as_ptr() as *const c_char);
        errno::set(e);
        return failed;
    }
    if !made {
        // the creator sizes the file before it marks it ready: wait for the size, then for the mark (bounded: a creator that died leaves a file that is never ready)
        // (by the clock: a creator may be waiting on the file server for its size)
        let until = rt::sys::clock_get() + READY_MS;
        while crate::fd::lseek(fd, 0, 2) < NAMED_LEN as i64 && rt::sys::clock_get() < until {
            rt::sys::thread_yield();
        }
        if crate::fd::lseek(fd, 0, 2) < NAMED_LEN as i64 {
            // (a creator that never sized it is gone: the name is made good again by removing the file)
            crate::fd::close(fd);
            crate::fd::unlink(path.as_ptr() as *const c_char);
            errno::set(EINVAL);
            return failed;
        }
    }
    let at = crate::compat::mmap(core::ptr::null_mut(), NAMED_LEN, PROT_RW, MAP_SHARED, fd, 0);
    let e = errno::get();
    crate::fd::close(fd);
    if at as usize == usize::MAX {
        if made {
            crate::fd::unlink(path.as_ptr() as *const c_char);
        }
        errno::set(e);
        return failed;
    }
    let sem = at as *mut Sem;
    if made {
        sem_init(sem, 1, value);
        (*sem).reserved[0] = nonce();
        (*sem).magic.store(SEM_MAGIC, Ordering::Release);
    } else {
        let until = rt::sys::clock_get() + READY_MS;
        while (*sem).magic.load(Ordering::Acquire) != SEM_MAGIC && rt::sys::clock_get() < until {
            rt::sys::thread_yield();
        }
        if (*sem).magic.load(Ordering::Acquire) != SEM_MAGIC {
            crate::compat::munmap(at, NAMED_LEN);
            // (a creator that died before it marked the semaphore ready: the name is made good again by removing the file)
            crate::fd::unlink(path.as_ptr() as *const c_char);
            errno::set(EINVAL);
            return failed;
        }
    }
    if table.try_reserve(1).is_err() {
        crate::compat::munmap(at, NAMED_LEN);
        if made {
            crate::fd::unlink(path.as_ptr() as *const c_char);
        }
        errno::set(ENOMEM);
        return failed;
    }
    table.push(Named {
        sem: at as usize,
        name: key,
        refs: 1,
        linked: true,
    });
    sem
}

/// Close one open of a named semaphore: the last close in the process unmaps it. `-1` (`EINVAL`) for a pointer `sem_open` did not return.
#[no_mangle]
pub unsafe extern "C" fn sem_close(s: *mut Sem) -> c_int {
    let mut table = NAMED.lock();
    let Some(at) = table.iter().position(|n| n.sem == s as usize) else {
        errno::set(EINVAL);
        return -1;
    };
    table[at].refs -= 1;
    if table[at].refs == 0 {
        table.remove(at);
        crate::compat::munmap(s as *mut c_void, NAMED_LEN);
    }
    0
}

/// Remove a name: later opens do not find it (the semaphore lives on for those that have it open). `ENOENT` for a name nobody made.
#[no_mangle]
pub unsafe extern "C" fn sem_unlink(name: *const c_char) -> c_int {
    let (path, key) = match named_path(name) {
        Ok(p) => p,
        Err(e) => {
            // (a name that cannot be a semaphore's names none: ENOENT, as glibc says it; the Open POSIX test `sem_unlink/4-1` passes a string of no name at all)
            errno::set(if e == EINVAL { ENOENT } else { e });
            return -1;
        }
    };
    let mut table = NAMED.lock();
    let r = crate::fd::unlink(path.as_ptr() as *const c_char);
    if r == 0 {
        for n in table.iter_mut().filter(|n| n.name == key) {
            n.linked = false;
        }
        return 0;
    }
    // (an open that this process holds is gone from the name with the file)
    if errno::get() == ENOENT {
        for n in table.iter_mut().filter(|n| n.name == key) {
            n.linked = false;
        }
    }
    -1
}

// (the sizes the headers' `sizeof` tests pin)
const _: () = {
    assert!(core::mem::size_of::<Barrier>() == 32);
    assert!(core::mem::size_of::<RwLock>() == 16);
    assert!(core::mem::size_of::<Sem>() == 32);
    assert!(core::mem::size_of::<PsAttr>() == 4);
};
