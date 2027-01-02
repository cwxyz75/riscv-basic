//! Barriers, read-write locks and semaphores on the kernel's futexes, process-private or process-shared (OF5, OD265, OD270).
//!
//! Every object has a `flags` word: 0 for the default **private** one, whose calls are the plain futex calls of this process, and `PTHREAD_PROCESS_SHARED` (1) for a shared
//! one, whose calls name the futex by the VMO and the offset of the word (`futex_flags::SHARED`), so that the processes that map the memory (a `MAP_SHARED` mapping, a file's,
//! what a `fork` child inherits) wait and wake on one word. A read-write lock waits on its one state word with a **bitset**: readers and writers sleep on the same word and
//! each wake names the kind it wants (the protocol is `kshared::usync`'s).

use crate::errno;
use crate::sync::Mutex;
use crate::thread::{deadline_of_ptr, wait_on, wake_on, Timespec, EDEADLK};
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_uint, c_void};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use kshared::usync;
use rt::abi::futex_flags::SHARED;
use rt::abi::status::Status;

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

// ---- attributes (the same for barriers and read-write locks: the one question is whether the object is shared) ----

#[repr(C)]
pub struct PsAttr {
    pub(crate) pshared: c_uint,
}

/// The bits of an attribute's word, and of the `flags` of a barrier or read-write lock made from it: process-shared, and (a read-write lock's) its kind,
/// stored as `kind ^ PREFER_WRITER_NONRECURSIVE` so that zero, which the static initialiser gives, is the writer-preferring default.
const ATTR_SHARED: c_uint = 1;
const ATTR_KIND_SHIFT: u32 = 1;
const ATTR_KIND: c_uint = 3 << ATTR_KIND_SHIFT;
const PREFER_WRITER_NONRECURSIVE: c_int = 2;

fn attr_set(a: *mut PsAttr, shared: c_int) -> c_int {
    match shared {
        0 | 1 => {
            // SAFETY: the caller's attribute object.
            unsafe { (*a).pshared = ((*a).pshared & !ATTR_SHARED) | shared as c_uint };
            0
        }
        _ => EINVAL,
    }
}

macro_rules! attr_calls {
    ($init:ident, $destroy:ident, $set:ident, $get:ident) => {
        #[no_mangle]
        pub unsafe extern "C" fn $init(a: *mut PsAttr) -> c_int {
            (*a).pshared = 0; // (private; of a read-write lock also: the default kind)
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
            *shared = ((*a).pshared & ATTR_SHARED) as c_int;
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

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlockattr_setkind_np(a: *mut PsAttr, kind: c_int) -> c_int {
    if !(0..=PREFER_WRITER_NONRECURSIVE).contains(&kind) {
        return EINVAL;
    }
    let stored = (kind ^ PREFER_WRITER_NONRECURSIVE) as c_uint;
    (*a).pshared = ((*a).pshared & !ATTR_KIND) | (stored << ATTR_KIND_SHIFT);
    0
}
#[no_mangle]
pub unsafe extern "C" fn pthread_rwlockattr_getkind_np(
    a: *const PsAttr,
    kind: *mut c_int,
) -> c_int {
    *kind = (((*a).pshared & ATTR_KIND) >> ATTR_KIND_SHIFT) as c_int ^ PREFER_WRITER_NONRECURSIVE;
    0
}

// ---- barriers ----

/// A barrier (`pthread_barrier_t`, 32 bytes). `in_use` counts the threads inside `pthread_barrier_wait` (bit 31: a destroy is waiting for them to leave), so that a barrier
/// may be destroyed, and its memory reused, as soon as every thread has returned from the wait. `lock` is a small mutex over `arrived`; `gen` changes when the last thread arrives,
/// and the others sleep until it does.
#[repr(C)]
pub struct Barrier {
    pub(crate) in_use: AtomicU32,
    pub(crate) lock: AtomicU32,
    pub(crate) arrived: u32,
    pub(crate) count: u32,
    pub(crate) gen: AtomicU32,
    pub(crate) flags: u32,
    pub(crate) reserved: u64,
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
    (*b).flags = if attr.is_null() {
        0
    } else {
        (*attr).pshared & ATTR_SHARED
    };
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
            crate::thread::expect_wait(wait_on(&(*b).gen, g, u64::MAX, flags));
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
        if let Err(e) = crate::thread::wait_result(wait_on(&(*b).in_use, v, u64::MAX, flags)) {
            return e;
        }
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
        crate::thread::expect_wait(wait_on(w, 2, u64::MAX, flags));
    }
}

fn unlock(w: &AtomicU32, flags: u64) {
    if w.swap(0, Ordering::Release) == 2 {
        wake_on(w, 1, flags);
    }
}

// ---- read-write locks ----

/// A read-write lock (`pthread_rwlock_t`, 16 bytes): one 64-bit word and the flags. The protocol and the word's layout are `kshared::usync`'s (LSC3, OD375),
/// which the host model-checks. Writers are preferred (a reader waits while a writer holds the lock or waits for it) unless the lock's attribute said
/// `PTHREAD_RWLOCK_PREFER_READER_NP`. `flags` is the attribute's word: bit 0 process-shared, bits 1 and 2 the kind (zero, as the static initialiser leaves it,
/// is writer preference).
#[repr(C)]
pub struct RwLock {
    pub(crate) word: AtomicU64,
    pub(crate) flags: u32,
    /// The kernel's id of the thread that has the write lock (0: none has it), so that the holder's next lock call is `EDEADLK`, as glibc's. A thread
    /// writes its own id here after it has the lock, and the unlock that releases a write lock clears it first (whoever calls it), so a thread that
    /// reads its own id holds the lock. The low 32 bits of the id: ids are never used again, and two alike are 2^32 threads apart.
    pub(crate) writer: AtomicU32,
}

// (the futex word is the low half of `word`)
const _: () = assert!(cfg!(target_endian = "little"));

fn prefers_readers(flags: u32) -> bool {
    ((flags & ATTR_KIND) >> ATTR_KIND_SHIFT) as c_int ^ PREFER_WRITER_NONRECURSIVE == 0
}

/// The futex calls of a lock with these flags, on the low half of its word.
struct RwFutex(u64);

impl usync::RwFutex for RwFutex {
    fn rw_wait(&self, word: &AtomicU64, expected: u32, deadline: u64, bits: u32) -> usync::Wait {
        // SAFETY: the low half of an 8-byte aligned word, on a little-endian machine.
        let low = unsafe { &*(word.as_ptr() as *const AtomicU32) };
        // (woken, the word differed, interrupted or a pager's page came: the protocol looks at the word again; any other answer is a bug)
        match crate::thread::expect_wait(wait_bits(low, expected, deadline, self.0, bits)) {
            Status::TimedOut => usync::Wait::TimedOut,
            _ => usync::Wait::Woken,
        }
    }
    fn rw_wake(&self, word: *const AtomicU64, count: u32, bits: u32) {
        // (the address only, never a reference: the lock may be gone already; the kernel does not read the word to wake)
        crate::thread::wake_at(word as *const u32, count, self.0, bits);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_init(l: *mut RwLock, attr: *const PsAttr) -> c_int {
    (*l).word.store(0, Ordering::Relaxed);
    (*l).flags = if attr.is_null() { 0 } else { (*attr).pshared };
    (*l).writer.store(0, Ordering::Relaxed);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_destroy(l: *mut RwLock) -> c_int {
    if (*l).word.load(Ordering::SeqCst) as u32 & usync::RW_HOLDERS != 0 {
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

/// What `kshared::usync` says of a lock not had, as the pthread calls say it.
fn rw_result(r: Result<(), usync::RwError>) -> c_int {
    match r {
        Ok(()) => 0,
        Err(usync::RwError::Busy) => EBUSY,
        Err(usync::RwError::TimedOut) => ETIMEDOUT,
        Err(usync::RwError::Again) => EAGAIN,
    }
}

fn rw_deadline(wait: Wait) -> Option<u64> {
    match wait {
        Wait::Never => None,
        Wait::Forever => Some(u64::MAX),
        Wait::Until(ms) => Some(ms),
    }
}

/// Whether the calling thread holds the write lock.
unsafe fn holds_write(l: *mut RwLock) -> bool {
    let me = crate::thread::my_tid() as u32;
    me != 0 && (*l).writer.load(Ordering::Relaxed) == me
}

unsafe fn rd_lock(l: *mut RwLock, wait: Wait) -> c_int {
    if wait != Wait::Never && holds_write(l) {
        return EDEADLK;
    }
    let flags = (*l).flags;
    rw_result(usync::rw_read(
        &(*l).word,
        prefers_readers(flags),
        rw_deadline(wait),
        &RwFutex(futex_flags(flags)),
    ))
}

unsafe fn wr_lock(l: *mut RwLock, wait: Wait) -> c_int {
    if wait != Wait::Never && holds_write(l) {
        return EDEADLK;
    }
    let flags = (*l).flags;
    let rc = rw_result(usync::rw_write(
        &(*l).word,
        rw_deadline(wait),
        &RwFutex(futex_flags(flags)),
    ));
    if rc == 0 {
        (*l).writer
            .store(crate::thread::my_tid() as u32, Ordering::Relaxed);
    }
    rc
}

unsafe fn valid_nanoseconds(abs: *const Timespec) -> bool {
    (0..1_000_000_000).contains(&(*abs).tv_nsec)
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
    if !valid_nanoseconds(abs) {
        return EINVAL; // (as glibc: before anything else)
    }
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
    if !valid_nanoseconds(abs) {
        return EINVAL;
    }
    wr_lock(l, Wait::Until(deadline_of_ptr(abs)))
}

/// Let go of a read lock or the write lock, whichever the caller holds (the lock does not know the thread). One atomic step; the wakes use the address alone.
#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_unlock(l: *mut RwLock) -> c_int {
    let flags = (*l).flags;
    // (before the release, so that the next writer's id is stored after this; by the word and not the caller, so that an unlock by a thread that
    // does not hold it, which POSIX leaves undefined, leaves no holder's id on a free lock)
    if (*l).word.load(Ordering::Relaxed) as u32 & usync::RW_WRITER != 0 {
        (*l).writer.store(0, Ordering::Relaxed);
    }
    if usync::rw_unlock(
        &(*l).word,
        prefers_readers(flags),
        &RwFutex(futex_flags(flags)),
    ) {
        0
    } else {
        EINVAL // (not held)
    }
}

// ---- semaphores ----

/// A semaphore (`sem_t`, 32 bytes). `word`: the low half is the value (and the futex word), the high half counts the threads asleep or about to sleep on it, so that a post is
/// one atomic step whose result says whether to wake (and touches nothing after it: the semaphore may be destroyed as soon as the last waiter has taken its count) and a post with
/// nobody waiting makes no call. `flags` 1: the semaphore is process-shared (`sem_init` with a non-zero `pshared`, and every named semaphore).
#[repr(C)]
pub struct Sem {
    pub(crate) word: AtomicU64,
    pub(crate) flags: u32,
    pub(crate) magic: AtomicU32,
    pub(crate) reserved: [u64; 2],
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
                // (taken: a cancellation that came meanwhile waits for the next point)
                crate::cancel::moved();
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
        if crate::sig::cannot_hear() {
            errno::set(12);
            return -1;
        }
        (*s).word.fetch_add(SEM_WAITER, Ordering::SeqCst);
        crate::sig::clear_ran();
        let r = wait_on((*s).futex(), 0, deadline, flags);
        (*s).word.fetch_sub(SEM_WAITER, Ordering::SeqCst);
        if crate::cancel::interrupts() {
            // (a post's wake may have been this thread's, which takes nothing: it is passed on)
            let w = (*s).word.load(Ordering::SeqCst);
            if w as u32 != 0 && w >= SEM_WAITER {
                wake_on((*s).futex(), 1, flags);
            }
            errno::set(4);
            return -1; // (the thread ends as `sem_wait` returns)
        }
        match crate::thread::wait_result(r) {
            Ok(Status::TimedOut) => {
                errno::set(ETIMEDOUT);
                return -1;
            }
            // (`sem_wait` is EINTR after any handler, `SA_RESTART` or not: USER-VIEW-SPEC "EINTR")
            Ok(Status::Interrupted) if !crate::sig::ran_no_handler() => {
                errno::set(4);
                return -1;
            }
            Ok(_) => {}
            Err(e) => {
                errno::set(e);
                return -1;
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn sem_wait(s: *mut Sem) -> c_int {
    let _point = crate::cancel::point();
    sem_take(s, Wait::Forever)
}

#[no_mangle]
pub unsafe extern "C" fn sem_trywait(s: *mut Sem) -> c_int {
    sem_take(s, Wait::Never)
}

#[no_mangle]
pub unsafe extern "C" fn sem_timedwait(s: *mut Sem, abs: *const Timespec) -> c_int {
    let _point = crate::cancel::point();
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
// semaphore, and marks it ready last, all under a name of its own, and renames it onto the semaphore's name without replacing (NR13): a file under the name is
// always whole, so an opener never waits for one. A process that opens one name twice gets the same address both times until
// `sem_unlink` (POSIX), which this table is for.

const NAMED_LEN: usize = 4096;
/// Where in a semaphore (and so in its file) the nonce is that tells one made under a name from another made later under it.
const NONCE_AT: i64 = 16;

/// A number no two semaphores made by the same name share in practice (the clock, the thread, a count).
fn nonce() -> u64 {
    static COUNT: AtomicU64 = AtomicU64::new(1);
    rt::sys::clock_ns()
        ^ (crate::thread::my_tid() << 40)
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

/// `/tmp/sem.NAME` for a semaphore `name` (`/NAME` or `NAME`: at least one character, no slash but leading ones), NUL terminated; the errno if the name is no good.
fn named_path(name: *const c_char) -> Result<(Vec<u8>, Vec<u8>), c_int> {
    named_path_in(name, b"/tmp/sem.")
}

/// `prefix` and the name without its leading slashes, NUL terminated (`named_path`'s rule, for another family of names).
fn named_path_in(name: *const c_char, prefix: &[u8]) -> Result<(Vec<u8>, Vec<u8>), c_int> {
    if name.is_null() {
        return Err(EINVAL);
    }
    // SAFETY: the caller's NUL-terminated string.
    let bytes = unsafe { core::ffi::CStr::from_ptr(name) }.to_bytes();
    // (as glibc: the slashes a name begins with are not part of it, and a name with none is the same object)
    let start = bytes.iter().position(|&c| c != b'/').unwrap_or(bytes.len());
    let rest = &bytes[start..];
    if rest.is_empty() || rest.contains(&b'/') {
        return Err(EINVAL);
    }
    if rest.len() > NAME_MAX - 4 {
        return Err(ENAMETOOLONG);
    }
    let mut path = Vec::new();
    if path.try_reserve(bytes.len() + 16).is_err() {
        return Err(ENOMEM);
    }
    path.extend_from_slice(prefix);
    path.extend_from_slice(rest);
    path.push(0);
    Ok((path, rest.to_vec()))
}

const O_RDWR: c_int = 2;
const O_CREAT: c_int = 0x40;
const O_EXCL: c_int = 0x80;
const PROT_RW: c_int = 3;
const MAP_SHARED: c_int = 1;

const O_TRUNC: c_int = 0x200;

/// `shm_open(name, oflag, mode)`: a POSIX shared memory object is a file `/tmp/shm.NAME` (as a semaphore is `/tmp/sem.NAME`) (the descriptor is close-on-exec, as POSIX says); it is the file's pages
/// that `mmap(MAP_SHARED)` of the descriptor shares, between processes that open the same name. `oflag` is `O_RDONLY` or `O_RDWR` with `O_CREAT`, `O_EXCL` and `O_TRUNC`
/// (`EINVAL` for any other bit); the name is `/NAME` as for `sem_open`.
#[no_mangle]
pub unsafe extern "C" fn shm_open(name: *const c_char, oflag: c_int, mode: c_uint) -> c_int {
    let _entry = crate::sig::enter();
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
    crate::fd::open(
        path.as_ptr() as *const c_char,
        oflag | crate::fd::O_CLOEXEC,
        mode as c_int,
    )
}

/// `shm_unlink(name)`: remove the name; mappings and descriptors already made keep the object. `ENOENT` for a name nobody made.
#[no_mangle]
pub unsafe extern "C" fn shm_unlink(name: *const c_char) -> c_int {
    let _entry = crate::sig::enter();
    match named_path_in(name, b"/tmp/shm.") {
        Ok((path, _)) => crate::fd::unlink(path.as_ptr() as *const c_char),
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

/// Make a semaphore whole under a name of its own and publish it: `Ok(Some(mapping))` when the name was free and is now this semaphore's; `Ok(None)` when it was
/// taken meanwhile (EXISTS: the temporary file is gone and the winner's file is the one to open); the errno otherwise, with nothing left behind.
unsafe fn publish(path: &[u8], value: c_uint) -> Result<Option<*mut c_void>, c_int> {
    static MADE: AtomicU64 = AtomicU64::new(0);
    // the temporary is `/tmp/.semnew.<pid>.<n>`: a name no `sem_open` name maps to (those are `/tmp/sem.NAME`), so no opener meets a half-made one, and its
    // length does not depend on the semaphore's name. (A creator that dies between the create and the rename leaves its temporary in `/tmp`, which is memory.)
    let mut tmp = Vec::new();
    if tmp.try_reserve(48).is_err() {
        return Err(ENOMEM);
    }
    let n = MADE.fetch_add(1, Ordering::Relaxed);
    let _ = core::fmt::Write::write_fmt(
        &mut ByteSink(&mut tmp),
        format_args!("/tmp/.semnew.{}.{}", crate::sig::getpid(), n),
    );
    let whole = tmp.clone();
    tmp.push(0);
    let fd = crate::fd::open(
        tmp.as_ptr() as *const c_char,
        O_RDWR | O_CREAT | O_EXCL,
        0o600,
    );
    if fd < 0 {
        return Err(errno::get());
    }
    let undo = |e: c_int| -> c_int {
        crate::fd::unlink(tmp.as_ptr() as *const c_char);
        e
    };
    if crate::fd::ftruncate(fd, NAMED_LEN as i64) != 0 {
        let e = errno::get();
        crate::fd::close(fd);
        return Err(undo(e));
    }
    let at = crate::compat::mmap(core::ptr::null_mut(), NAMED_LEN, PROT_RW, MAP_SHARED, fd, 0);
    let e = errno::get();
    crate::fd::close(fd);
    if at as usize == usize::MAX {
        return Err(undo(e));
    }
    let sem = at as *mut Sem;
    sem_init(sem, 1, value);
    (*sem).reserved[0] = nonce();
    (*sem).magic.store(SEM_MAGIC, Ordering::Release);
    let from = &whole;
    let to = &path[..path.len() - 1];
    if crate::fd::rename_noreplace_b(from, to) == 0 {
        return Ok(Some(at));
    }
    let e = errno::get();
    crate::compat::munmap(at, NAMED_LEN);
    undo(e);
    if e == EEXIST {
        Ok(None)
    } else {
        Err(e)
    }
}

struct ByteSink<'a>(&'a mut Vec<u8>);
impl core::fmt::Write for ByteSink<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.0.try_reserve(s.len()).map_err(|_| core::fmt::Error)?;
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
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
    let _entry = crate::sig::enter();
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
    // A semaphore is published whole (NR13): the creator makes `/tmp/.semnew.<pid>.<n>`, sizes it, maps it and initialises the semaphore (the mark last), and then
    // renames it onto `/tmp/sem.NAME` without replacing, so a file under the name is always complete and an opener never waits for one. Each round of the loop
    // follows another process's progress (a create that won, an unlink): there is no yield, no clock and no count.
    let mut made = false;
    let at = loop {
        let fd = crate::fd::open(path.as_ptr() as *const c_char, O_RDWR, 0);
        if fd >= 0 {
            if excl {
                crate::fd::close(fd);
                errno::set(EEXIST);
                return failed;
            }
            // (a file a program made under the name without `sem_open` may be short: the mapping would run past its end)
            if crate::fd::lseek(fd, 0, 2) < NAMED_LEN as i64 {
                crate::fd::close(fd);
                errno::set(EINVAL);
                return failed;
            }
            let at =
                crate::compat::mmap(core::ptr::null_mut(), NAMED_LEN, PROT_RW, MAP_SHARED, fd, 0);
            let e = errno::get();
            crate::fd::close(fd);
            if at as usize == usize::MAX {
                errno::set(e);
                return failed;
            }
            // (a file that is not a semaphore: a program made it under this name without `sem_open`)
            if (*(at as *const Sem)).magic.load(Ordering::Acquire) != SEM_MAGIC {
                crate::compat::munmap(at, NAMED_LEN);
                errno::set(EINVAL);
                return failed;
            }
            break at;
        }
        if !create || errno::get() != ENOENT {
            return failed; // (errno is the file system's: ENOENT for a name nobody made)
        }
        match publish(&path, value) {
            Ok(Some(at)) => {
                made = true;
                break at;
            }
            Ok(None) => {} // (another creator won: open its file, which is complete)
            Err(e) => {
                errno::set(e);
                return failed;
            }
        }
    };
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
    at as *mut Sem
}

/// Close one open of a named semaphore: the last close in the process unmaps it. `-1` (`EINVAL`) for a pointer `sem_open` did not return.
#[no_mangle]
pub unsafe extern "C" fn sem_close(s: *mut Sem) -> c_int {
    let _entry = crate::sig::enter();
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
    let _entry = crate::sig::enter();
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
