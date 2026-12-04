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
use core::sync::atomic::{AtomicU32, Ordering};
use rt::abi::futex_flags::{BITSET, SHARED};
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
    rt::sys::futex_wait_ext(w.as_ptr(), expected, deadline, flags | BITSET, bits)
}

fn wake_bits(w: &AtomicU32, count: u32, flags: u64, bits: u32) {
    rt::sys::futex_wake_ext(w.as_ptr(), count, flags | BITSET, bits);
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
    if (*b).arrived != 0 {
        return EBUSY;
    }
    let flags = futex_flags((*b).flags);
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

/// A read-write lock (`pthread_rwlock_t`, 16 bytes). `state`: bit 31 a writer holds it, the rest the readers that do. Readers sleep on it with bitset 1 and writers with bitset 2,
/// counted in `rwait` and `wwait` so that an unlock which finds nobody asleep makes no call. Readers are preferred (a reader gets in while no writer holds it), as glibc's default is: a
/// thread that holds a read lock may take another without waiting for a writer that waits behind the first.
#[repr(C)]
pub struct RwLock {
    state: AtomicU32,
    rwait: AtomicU32,
    wwait: AtomicU32,
    flags: u32,
}

const WRITER: u32 = 1 << 31;
const READER_BITS: u32 = 1;
const WRITER_BITS: u32 = 2;
const MAX_READERS: u32 = WRITER - 2;

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_init(l: *mut RwLock, attr: *const PsAttr) -> c_int {
    (*l).state.store(0, Ordering::Relaxed);
    (*l).rwait.store(0, Ordering::Relaxed);
    (*l).wwait.store(0, Ordering::Relaxed);
    (*l).flags = if attr.is_null() { 0 } else { (*attr).pshared };
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_destroy(l: *mut RwLock) -> c_int {
    if (*l).state.load(Ordering::SeqCst) != 0 {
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
        let s = (*l).state.load(Ordering::SeqCst);
        if s & WRITER == 0 {
            if s & !WRITER >= MAX_READERS {
                return EAGAIN;
            }
            if (*l)
                .state
                .compare_exchange(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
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
        (*l).rwait.fetch_add(1, Ordering::SeqCst);
        let r = wait_bits(&(*l).state, s, deadline, flags, READER_BITS);
        (*l).rwait.fetch_sub(1, Ordering::SeqCst);
        if r.status() == Some(Status::TimedOut) {
            return ETIMEDOUT;
        }
    }
}

unsafe fn wr_lock(l: *mut RwLock, wait: Wait) -> c_int {
    let flags = futex_flags((*l).flags);
    loop {
        if (*l)
            .state
            .compare_exchange(0, WRITER, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return 0;
        }
        let deadline = match wait {
            Wait::Never => return EBUSY,
            Wait::Forever => u64::MAX,
            Wait::Until(ms) => ms,
        };
        (*l).wwait.fetch_add(1, Ordering::SeqCst);
        let s = (*l).state.load(Ordering::SeqCst);
        let mut timed_out = false;
        if s != 0 {
            timed_out = wait_bits(&(*l).state, s, deadline, flags, WRITER_BITS).status()
                == Some(Status::TimedOut);
        }
        (*l).wwait.fetch_sub(1, Ordering::SeqCst);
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

/// Let go of a read lock or the write lock, whichever the caller holds (the lock does not know the thread).
#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_unlock(l: *mut RwLock) -> c_int {
    let flags = futex_flags((*l).flags);
    let s = (*l).state.load(Ordering::SeqCst);
    if s == 0 {
        return EINVAL; // (not held)
    }
    if s & WRITER != 0 {
        (*l).state.store(0, Ordering::SeqCst);
        // every sleeping reader, and one writer: they compete for it
        if (*l).rwait.load(Ordering::SeqCst) > 0 {
            wake_bits(&(*l).state, u32::MAX, flags, READER_BITS);
        }
        if (*l).wwait.load(Ordering::SeqCst) > 0 {
            wake_bits(&(*l).state, 1, flags, WRITER_BITS);
        }
    } else if (*l).state.fetch_sub(1, Ordering::SeqCst) == 1
        && (*l).wwait.load(Ordering::SeqCst) > 0
    {
        wake_bits(&(*l).state, 1, flags, WRITER_BITS);
    }
    0
}

// ---- semaphores ----

/// A semaphore (`sem_t`, 32 bytes). `waiters` counts the threads asleep or about to sleep on `value`, so that a post with nobody waiting makes no call. `flags` 1: the semaphore is
/// process-shared (`sem_init` with a non-zero `pshared`, and every named semaphore).
#[repr(C)]
pub struct Sem {
    value: AtomicU32,
    waiters: AtomicU32,
    flags: u32,
    magic: AtomicU32,
    reserved: [u64; 2],
}

const SEM_VALUE_MAX: u32 = 2_147_483_647;
/// What a named semaphore's file says once the semaphore in it is made.
const SEM_MAGIC: u32 = 0x5345_4d31;

#[no_mangle]
pub unsafe extern "C" fn sem_init(s: *mut Sem, pshared: c_int, value: c_uint) -> c_int {
    if value > SEM_VALUE_MAX {
        errno::set(EINVAL);
        return -1;
    }
    (*s).value.store(value, Ordering::Relaxed);
    (*s).waiters.store(0, Ordering::Relaxed);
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
    loop {
        let v = (*s).value.load(Ordering::SeqCst);
        if v == SEM_VALUE_MAX {
            errno::set(EOVERFLOW);
            return -1;
        }
        if (*s)
            .value
            .compare_exchange(v, v + 1, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            break;
        }
    }
    // (a waiter counts itself before it looks at the value for the last time, so one that this does not see sees the value)
    if (*s).waiters.load(Ordering::SeqCst) > 0 {
        wake_on(&(*s).value, 1, futex_flags((*s).flags));
    }
    0
}

unsafe fn sem_take(s: *mut Sem, wait: Wait) -> c_int {
    let flags = futex_flags((*s).flags);
    loop {
        let v = (*s).value.load(Ordering::SeqCst);
        if v > 0 {
            if (*s)
                .value
                .compare_exchange(v, v - 1, Ordering::Acquire, Ordering::Relaxed)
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
        (*s).waiters.fetch_add(1, Ordering::SeqCst);
        let r = wait_on(&(*s).value, 0, deadline, flags);
        (*s).waiters.fetch_sub(1, Ordering::SeqCst);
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
        if (*s).value.load(Ordering::SeqCst) == 0 {
            errno::set(EINVAL);
            return -1;
        }
    }
    sem_take(s, Wait::Until(deadline_of_ptr(abs)))
}

#[no_mangle]
pub unsafe extern "C" fn sem_getvalue(s: *mut Sem, out: *mut c_int) -> c_int {
    *out = (*s).value.load(Ordering::SeqCst) as c_int;
    0
}

// ---- named semaphores ----
//
// A named semaphore is a file under `/tmp` (`/tmp/sem.NAME`, as glibc keeps its in `/dev/shm`) of one page, mapped `MAP_SHARED`: the mapping is the file's VMO, so
// every process that opens the name maps the same page and the semaphore in it is process-shared. The creator makes the file with `O_EXCL`, sizes it and initialises the
// semaphore, and marks it ready last; an opener that finds the file waits for the mark. A process that opens one name twice gets the same address both times until
// `sem_unlink` (POSIX), which this table is for.

const NAMED_LEN: usize = 4096;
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
    path.extend_from_slice(b"/tmp/sem.");
    path.extend_from_slice(&bytes[1..]);
    path.push(0);
    Ok((path, bytes.to_vec()))
}

const O_RDWR: c_int = 2;
const O_CREAT: c_int = 0x40;
const O_EXCL: c_int = 0x80;
const PROT_RW: c_int = 3;
const MAP_SHARED: c_int = 1;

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
        let mut tries = 0;
        while crate::fd::lseek(fd, 0, 2) < NAMED_LEN as i64 && tries < 2000 {
            rt::sys::thread_yield();
            tries += 1;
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
        (*sem).magic.store(SEM_MAGIC, Ordering::Release);
    } else {
        let mut tries = 0;
        while (*sem).magic.load(Ordering::Acquire) != SEM_MAGIC && tries < 2000 {
            rt::sys::thread_yield();
            tries += 1;
        }
        if (*sem).magic.load(Ordering::Acquire) != SEM_MAGIC {
            crate::compat::munmap(at, NAMED_LEN);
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
            errno::set(e);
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
