//! Locks that sleep (S7b): a mutex, condition variable, once-flag and semaphore on the kernel's futex
//! (`futex_wait`/`futex_wake`), so a thread that cannot proceed does not spin. Process-private, like
//! the futexes themselves.
//!
//! Every blocking operation also has a `*_until(deadline)` form (an absolute tick, as everywhere in
//! the system): tests use those so a lost wakeup fails instead of hanging.

use crate::sys;
use abi::status::Status;
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

const FOREVER: u64 = u64::MAX;

fn wait(word: &AtomicU32, expected: u32, deadline: u64) -> Status {
    // (OK: woken; SHOULD_WAIT: the word differed; TIMED_OUT: the deadline passed)
    sys::futex_wait(word.as_ptr(), expected, deadline)
        .status()
        .unwrap_or(Status::BadSyscall)
}

fn wake(word: &AtomicU32, count: u32) -> usize {
    sys::futex_wake(word.as_ptr(), count).a1
}

fn expired(deadline: u64) -> bool {
    deadline != FOREVER && sys::clock_get() >= deadline
}

/// A mutual-exclusion lock (the three-state futex mutex: 0 free, 1 locked, 2 locked with sleepers).
pub struct Mutex<T> {
    state: AtomicU32,
    value: UnsafeCell<T>,
}

// SAFETY: the lock serialises every access to `value`.
unsafe impl<T: Send> Send for Mutex<T> {}
// SAFETY: as above.
unsafe impl<T: Send> Sync for Mutex<T> {}

pub struct MutexGuard<'a, T> {
    lock: &'a Mutex<T>,
}

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Mutex<T> {
        Mutex {
            state: AtomicU32::new(0),
            value: UnsafeCell::new(value),
        }
    }

    /// The value, with no lock: `&mut self` says that nothing else can reach it.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        kshared::usync::try_lock(&self.state).then(|| MutexGuard { lock: self })
    }

    /// Let go of a lock whose guard was forgotten (`mem::forget`): a lock that one call takes and another, later, gives up, such as a `fork` holds across its
    /// snapshot.
    ///
    /// # Safety
    /// The lock must be held, with no live guard, and nothing may be reading or writing the value on the strength of it.
    pub unsafe fn force_unlock(&self) {
        kshared::usync::unlock(&self.state, &KernelFutex);
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.lock_until(FOREVER)
            .expect("a forever lock never times out")
    }

    /// Lock, giving up at `deadline` (an absolute tick).
    pub fn lock_until(&self, deadline: u64) -> Option<MutexGuard<'_, T>> {
        kshared::usync::lock_until(&self.state, deadline, &KernelFutex)
            .then(|| MutexGuard { lock: self })
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        kshared::usync::unlock(&self.lock.state, &KernelFutex);
    }
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard proves the lock is held.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard proves the lock is held, exclusively.
        unsafe { &mut *self.lock.value.get() }
    }
}

/// A condition variable (the protocol is `kshared::usync`, LSC3): waiters sleep on a sequence number that `notify_*` bumps. A notify
/// with no waiter makes no system call, and `notify_all` wakes one waiter and moves the others onto the mutex's word
/// (`futex_requeue`), so that they wake one at a time as the lock is passed on. One condition variable is meant to go with one
/// mutex: one that has been used with two still works, but its `notify_all` then wakes every waiter at once.
pub struct Condvar {
    seq: AtomicU32,
    waiters: AtomicU32,
    mutex: AtomicUsize,
}

impl Condvar {
    pub const fn new() -> Condvar {
        Condvar {
            seq: AtomicU32::new(0),
            waiters: AtomicU32::new(0),
            mutex: AtomicUsize::new(0),
        }
    }

    /// Release `guard`, sleep until notified (spurious wakeups are possible), lock again.
    pub fn wait<'a, T>(&self, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        self.wait_until(guard, FOREVER).0
    }

    /// As `wait`, giving up at `deadline`; the flag says the deadline passed.
    pub fn wait_until<'a, T>(
        &self,
        guard: MutexGuard<'a, T>,
        deadline: u64,
    ) -> (MutexGuard<'a, T>, bool) {
        let lock = guard.lock;
        // the protocol lets go of the mutex and takes it again itself
        core::mem::forget(guard);
        let timed_out = kshared::usync::cond_wait(
            &self.seq,
            &self.waiters,
            &self.mutex,
            &lock.state,
            deadline,
            &KernelFutex,
        );
        (MutexGuard { lock }, timed_out)
    }

    pub fn notify_one(&self) {
        kshared::usync::notify_one(&self.seq, &self.waiters, &KernelFutex);
    }

    pub fn notify_all(&self) {
        kshared::usync::notify_all(&self.seq, &self.waiters, &self.mutex, &KernelFutex);
    }
}

impl Default for Condvar {
    fn default() -> Self {
        Condvar::new()
    }
}

/// A wait that no protocol expects an answer like: a bug, loud in a debug build and an abort naming the status in a release build, never a spin (NR10).
fn once_unexpected(status: Status) -> ! {
    debug_assert!(
        false,
        "a futex wait answered the unexpected status {status:?}"
    );
    crate::println!(
        "##ABORT a futex wait answered the unexpected status {:?}",
        status
    );
    sys::exit(134)
}

/// Run something once: 0 new, 1 running, 2 done.
pub struct Once {
    state: AtomicU32,
}

impl Once {
    pub const fn new() -> Once {
        Once {
            state: AtomicU32::new(0),
        }
    }

    /// Run `f` if nobody has; every caller returns only after it has finished.
    pub fn call_once(&self, f: impl FnOnce()) {
        loop {
            match self
                .state
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Acquire)
            {
                Ok(_) => {
                    f();
                    self.state.store(2, Ordering::Release);
                    wake(&self.state, u32::MAX);
                    return;
                }
                Err(2) => return,
                Err(_) => match wait(&self.state, 1, FOREVER) {
                    // (woken, or the word changed: look again)
                    Status::Ok | Status::ShouldWait | Status::Interrupted => {}
                    other => once_unexpected(other),
                },
            }
        }
    }

    pub fn is_done(&self) -> bool {
        self.state.load(Ordering::Acquire) == 2
    }
}

impl Default for Once {
    fn default() -> Self {
        Once::new()
    }
}

/// A counting semaphore: the protocol is `kshared::usync` (T287), run here over the kernel's futex; the host checks the same code under
/// loom and shuttle over a model futex (`kcore/tests/usync_concurrency.rs`).
pub struct Semaphore {
    count: AtomicU32,
}

/// The kernel's futex, for `kshared::usync`.
struct KernelFutex;

impl kshared::usync::Futex for KernelFutex {
    fn wait(&self, word: &AtomicU32, expected: u32, deadline: u64) -> kshared::usync::Wait {
        match wait(word, expected, deadline) {
            // (SHOULD_WAIT: the word differed: the caller looks at it again)
            Status::ShouldWait => kshared::usync::Wait::Differed,
            // (OK: woken; INTERRUPTED: `thread_interrupt` ended the wait, look again)
            Status::Ok | Status::Interrupted => kshared::usync::Wait::Woken,
            // (any other status says nothing about the word: a semaphore gives up rather than spin, a mutex aborts naming it: no futex call refuses for memory, NR10)
            Status::TimedOut => kshared::usync::Wait::TimedOut,
            other => kshared::usync::Wait::Failed(other as i64),
        }
    }
    fn abort(&self, status: i64) -> ! {
        crate::println!(
            "##ABORT a futex wait answered the unexpected status {}",
            status
        );
        sys::exit(134)
    }
    fn wake(&self, word: &AtomicU32, count: u32) -> usize {
        wake(word, count)
    }
    fn expired(&self, deadline: u64) -> bool {
        expired(deadline)
    }
}

impl kshared::usync::RequeueFutex for KernelFutex {
    fn requeue(&self, from: &AtomicU32, to: usize, expected: u32) -> Option<usize> {
        // (the kernel does not read the second word: it is a key)
        let r = sys::futex_requeue(from.as_ptr(), to as *const u32, 1, u32::MAX, expected, 0);
        (r.status == 0).then(|| r.a1 + r.a2)
    }
}

pub use kshared::usync::Took;

impl Semaphore {
    pub const fn new(count: u32) -> Semaphore {
        Semaphore {
            count: AtomicU32::new(count),
        }
    }

    pub fn post(&self) {
        kshared::usync::post(&self.count, &KernelFutex);
    }

    pub fn try_wait(&self) -> bool {
        kshared::usync::try_wait(&self.count)
    }

    /// Take one, giving up at `deadline`; false if it passed.
    pub fn wait_until(&self, deadline: u64) -> bool {
        self.wait_until_how(deadline).is_some()
    }

    /// As `wait_until`, saying how the permit was taken (`Took::AfterTimeout`: only after the futex reported a timeout, which for a
    /// permit posted before the deadline is a lost wake; T222's test reads it).
    pub fn wait_until_how(&self, deadline: u64) -> Option<Took> {
        kshared::usync::wait_until(&self.count, deadline, &KernelFutex)
    }

    pub fn wait(&self) {
        self.wait_until(FOREVER);
    }

    /// The permits there now (for a test's failure message: a count above zero with a taker still asleep is a lost wake).
    pub fn available(&self) -> u32 {
        self.count.load(Ordering::Relaxed)
    }
}
