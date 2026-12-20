//! The user libraries' synchronisation protocols over a futex: `rt::sync`'s semaphore (T287, T222), mutex and condition variable and
//! the C library's read-write lock (LSC3) run exactly this code over the kernel's futex calls, and the host runs it over a model futex
//! under loom and shuttle (`tests/usync_concurrency.rs`), an oracle for "no wake is lost" in the user half of the wait/wake path (the
//! kernel half is `futex_model.rs` and `futex_concurrency.rs`).
//!
//! # The semaphore
//!
//! The count is one word. `post` adds one and wakes one sleeper; a taker decrements the count with a compare-exchange while it is
//! above zero, and otherwise sleeps on the word while it reads 0. A wake that comes between the taker's look and its sleep is not
//! lost: the futex compares the word with 0 under its table lock and refuses to sleep (SHOULD_WAIT) when a post has changed it.
//!
//! [`wait_until`] also says how the permit was taken ([`Took`]), so a test can tell a late taker from a lost wake: a permit taken
//! only after the futex reported a timeout was there while the taker slept, which is a lost wake unless the post itself came after
//! the deadline.

use crate::sync::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// What a futex wait reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// Woken by a wake (OK): the sleeper was taken out of the table by `futex_wake`.
    Woken,
    /// The word did not hold the expected value (SHOULD_WAIT): it did not sleep.
    Differed,
    /// The deadline passed while it was still in the table (TIMED_OUT): it consumed no wake.
    TimedOut,
    /// The call was refused for a reason that says nothing about the word (the status's number is kept). A semaphore gives up, as after a
    /// timeout (rather than spin); a mutex has no such answer to look again on: it is a bug, and the process ends naming the status ([`Futex::abort`], NR10).
    Failed(i64),
}

/// The futex a protocol sleeps on: the kernel's for `rt`, a model's on the host.
pub trait Futex {
    /// Sleep on `word` while it holds `expected`, until woken or `deadline` (an absolute tick; `u64::MAX` never).
    fn wait(&self, word: &AtomicU32, expected: u32, deadline: u64) -> Wait;
    /// Wake at most `count` sleepers on `word`; how many were woken.
    fn wake(&self, word: &AtomicU32, count: u32) -> usize;
    /// Whether `deadline` has passed (`u64::MAX` never does).
    fn expired(&self, deadline: u64) -> bool;
    /// A wait answered a status no protocol expects (NR10: the futex calls refuse nothing for memory, so there is none to look again on): end the process, naming the
    /// status. The default is a panic, for the host's models.
    #[allow(clippy::panic)] // INVARIANT: only the host's models use the default; `rt` and the C library end the process their own way
    fn abort(&self, status: i64) -> ! {
        panic!("a futex wait answered the unexpected status {status}");
    }
}

/// How [`wait_until`] took its permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Took {
    /// At the first look, without sleeping.
    AtOnce,
    /// After a wait that a wake ended (the post it was woken for, or a later one).
    AfterWake,
    /// After a wait that did not sleep because the count had changed (a post between the look and the sleep).
    AfterDiffered,
    /// Only after the futex reported a timeout (or the deadline passed): the permit was there while the taker slept or gave up.
    AfterTimeout,
}

/// Add one permit and wake one sleeper.
pub fn post<F: Futex>(count: &AtomicU32, futex: &F) {
    count.fetch_add(1, Ordering::Release);
    futex.wake(count, 1);
}

/// Take a permit if there is one.
pub fn try_wait(count: &AtomicU32) -> bool {
    let mut c = count.load(Ordering::Relaxed);
    while c > 0 {
        match count.compare_exchange_weak(
            c,
            c.wrapping_sub(1),
            Ordering::Acquire,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(now) => c = now,
        }
    }
    false
}

/// Take a permit, giving up at `deadline`: how it was taken, or `None` if the deadline passed with none.
pub fn wait_until<F: Futex>(count: &AtomicU32, deadline: u64, futex: &F) -> Option<Took> {
    let mut how = Took::AtOnce;
    loop {
        if try_wait(count) {
            return Some(how);
        }
        match futex.wait(count, 0, deadline) {
            Wait::TimedOut | Wait::Failed(_) => {
                return try_wait(count).then_some(Took::AfterTimeout)
            }
            Wait::Woken => how = Took::AfterWake,
            Wait::Differed => how = Took::AfterDiffered,
        }
        // (past the deadline after a wake or a changed word: one last look, and the permit, if any, counts as taken that way)
        if futex.expired(deadline) {
            return try_wait(count).then_some(how);
        }
    }
}

// ---- the mutex: 0 free, 1 held, 2 held with sleepers ----

/// Take the mutex if it is free.
pub fn try_lock(state: &AtomicU32) -> bool {
    state
        .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

/// Take the mutex, giving up at `deadline`; false if it passed.
pub fn lock_until<F: Futex>(state: &AtomicU32, deadline: u64, futex: &F) -> bool {
    try_lock(state) || lock_contended(state, deadline, futex)
}

/// Take the mutex and leave it marked "with sleepers", so that the unlock wakes one: what a thread does that knows, or cannot rule
/// out, that others sleep on the word (a condition variable's waiter, whom a broadcast may have moved there together with others).
pub fn lock_contended<F: Futex>(state: &AtomicU32, deadline: u64, futex: &F) -> bool {
    loop {
        // announce a sleeper (2), unless the lock just became free (then take it as contended)
        if state.swap(2, Ordering::Acquire) == 0 {
            return true;
        }
        // Give up only on TIMED_OUT: the kernel reports that only for a sleeper that was still in its table, which therefore
        // consumed no wake. A woken one must retry the swap even past the deadline, or a wake meant for the next owner is lost.
        match futex.wait(state, 2, deadline) {
            Wait::TimedOut => return false,
            // (woken, or the word differed: look again)
            Wait::Woken | Wait::Differed => {}
            // (no status says "look again" any more: a refusal is a bug, loud in a debug build and an abort naming the status in a release build, never a spin)
            Wait::Failed(status) => {
                debug_assert!(
                    false,
                    "a mutex wait answered the unexpected status {status}"
                );
                futex.abort(status);
            }
        }
    }
}

/// Let go of the mutex, waking one sleeper if there may be one.
pub fn unlock<F: Futex>(state: &AtomicU32, futex: &F) {
    if state.swap(0, Ordering::Release) == 2 {
        futex.wake(state, 1);
    }
}

// ---- the condition variable ----
//
// Three words: `seq`, which waiters sleep on and a notify changes; `waiters`, so that a notify with nobody waiting does nothing (no
// system call); and `bound`, the address of the mutex word the waiters hold, which `notify_all` moves them onto (`futex_requeue`)
// instead of waking them all to fight for it. A waiter counts itself while it holds the mutex, so a notifier that changed the
// condition under that mutex sees the count.
//
// `bound` is 0 until the first wait, then that mutex's address for as long as every wait names it, then `MIXED` for good: a
// condition variable that has been used with two mutexes wakes everyone. A non-`MIXED` address is therefore the mutex of every
// waiter there has been, so while one of them still sleeps the address is a live mutex. The one race, a waiter with a second
// mutex arriving while a `notify_all` still holds the first address, is closed by the order of the two sides: the waiter makes
// `bound` `MIXED` and then changes `seq` before it reads it; the notifier changes `seq` and then reads `bound`, and the move is
// refused if `seq` is no longer the value it made. So a waiter whose mutex is not `bound` is never moved onto `bound`.

/// `bound` of a condition variable that has seen two mutexes (no mutex word has this address).
const MIXED: usize = 1;

/// The futex a condition variable sleeps on.
pub trait RequeueFutex: Futex {
    /// `futex_requeue`: if `from` still holds `expected`, wake one of its sleepers and move the others to the word at address `to`,
    /// in one step. How many it woke and moved together, or `None` if it was refused. The kernel moves every sleeper it is asked to (NR10: a
    /// requeue allocates nothing), so the count is the number woken and moved.
    fn requeue(&self, from: &AtomicU32, to: usize, expected: u32) -> Option<usize>;
}

/// Wait, **with the mutex `mutex` held**: let go of it, sleep until notified (spurious wakeups are possible) or `deadline`, and take
/// it again. True if the deadline passed.
pub fn cond_wait<F: Futex>(
    seq: &AtomicU32,
    waiters: &AtomicU32,
    bound: &AtomicUsize,
    mutex: &AtomicU32,
    deadline: u64,
    futex: &F,
) -> bool {
    let at = mutex as *const AtomicU32 as usize;
    match bound.compare_exchange(0, at, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => {}
        Err(b) if b == at => {}
        Err(_) => {
            bound.store(MIXED, Ordering::SeqCst);
            seq.fetch_add(1, Ordering::SeqCst);
        }
    }
    // (after `bound`: a notifier that sees this waiter sees its mutex)
    waiters.fetch_add(1, Ordering::SeqCst);
    let expected = seq.load(Ordering::SeqCst);
    unlock(mutex, futex); // a notify from here on changes `seq`, so the sleep returns at once
    let how = futex.wait(seq, expected, deadline);
    waiters.fetch_sub(1, Ordering::SeqCst);
    // (as contended: a `notify_all` may have moved others onto the word, and this thread's unlock is what wakes the next)
    while !lock_contended(mutex, u64::MAX, futex) {}
    how == Wait::TimedOut
}

/// Wake one waiter. With nobody waiting, nothing is done.
pub fn notify_one<F: Futex>(seq: &AtomicU32, waiters: &AtomicU32, futex: &F) {
    if waiters.load(Ordering::SeqCst) == 0 {
        return;
    }
    seq.fetch_add(1, Ordering::SeqCst);
    futex.wake(seq, 1);
}

/// Wake every waiter: one is woken and the rest move to the mutex's word, each woken in turn as the one before it unlocks.
pub fn notify_all<F: RequeueFutex>(
    seq: &AtomicU32,
    waiters: &AtomicU32,
    bound: &AtomicUsize,
    futex: &F,
) {
    if waiters.load(Ordering::SeqCst) == 0 {
        return;
    }
    let new = seq.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    // (both read after the change of `seq`. `bound`: see above. The count: everyone who can be asleep on the old value counted
    // itself before it read it, so fewer woken and moved than this may mean that some are still on `seq`)
    let to = bound.load(Ordering::SeqCst);
    let waiting = waiters.load(Ordering::SeqCst) as usize;
    // (the sleepers moved are woken by unlocks of the mutex: the one woken here takes it as contended, so its unlock wakes the next)
    if to > MIXED
        && futex
            .requeue(seq, to, new)
            .is_some_and(|reached| reached >= waiting)
    {
        return;
    }
    futex.wake(seq, u32::MAX);
}

// ---- the read-write lock ----
//
// One 64-bit word. The low half is the futex word: bit 31 a writer holds the lock, bit 30 a writer waits for it, the rest the
// readers that hold it. The high half counts the sleepers, readers (bits 32 to 47) and writers (48 to 63). Readers and writers
// sleep on the one word, and each wake names the kind it wants (a bitset). Every change of the word is one atomic step, so a
// sleeper registers itself in the same step that sees it must sleep, and whoever unblocks it sees it registered.
//
// Writers are preferred unless the lock says otherwise: a reader waits while a writer holds the lock **or waits for it**. So a
// writer's unlock wakes one writer if one waits and otherwise every waiting reader, and the last reader's unlock wakes one writer.
// A writer that gives up must let in the readers it held back. A writer stays counted from its first sleep until it has the lock
// or gives up, so that no reader slips in while it is awake.

/// A writer holds the lock.
pub const RW_WRITER: u32 = 1 << 31;
/// A writer waits for the lock (set exactly while the count of waiting writers is not zero).
pub const RW_WRITER_WAITS: u32 = 1 << 30;
/// The part of the futex word that says who holds the lock: zero when nobody does.
pub const RW_HOLDERS: u32 = !RW_WRITER_WAITS;
const RW_READERS: u32 = RW_WRITER_WAITS - 1;
const RW_MAX_READERS: u32 = RW_READERS - 1;
const RW_RWAIT: u64 = 1 << 32;
const RW_WWAIT: u64 = 1 << 48;
/// The bitsets the two kinds of sleeper wait with.
pub const RW_READER_BITS: u32 = 1;
pub const RW_WRITER_BITS: u32 = 2;

/// Why a lock was not had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RwError {
    /// It is held (a try).
    Busy,
    /// The deadline passed.
    TimedOut,
    /// Too many readers.
    Again,
}

/// The futex a read-write lock sleeps on: the low half of `word`.
pub trait RwFutex {
    /// Sleep, as a sleeper of the kinds in `bits`, while the low half of `word` is `expected`.
    fn rw_wait(&self, word: &AtomicU64, expected: u32, deadline: u64, bits: u32) -> Wait;
    /// Wake at most `count` sleepers of the kinds in `bits`. The address alone is used: the lock may be gone already.
    fn rw_wake(&self, word: *const AtomicU64, count: u32, bits: u32);
}

fn rw_readers_waiting(w: u64) -> u32 {
    (w >> 32) as u32 & 0xffff
}

fn rw_writers_waiting(w: u64) -> u32 {
    (w >> 48) as u32
}

/// `w` with its "a writer waits" bit made to agree with its count of waiting writers.
fn rw_mark(w: u64) -> u64 {
    let bit = u64::from(RW_WRITER_WAITS);
    if rw_writers_waiting(w) != 0 {
        w | bit
    } else {
        w & !bit
    }
}

/// Take a read lock. `deadline`: `None` not to wait at all.
pub fn rw_read<F: RwFutex>(
    word: &AtomicU64,
    prefer_readers: bool,
    deadline: Option<u64>,
    futex: &F,
) -> Result<(), RwError> {
    let blockers = if prefer_readers {
        RW_WRITER
    } else {
        RW_WRITER | RW_WRITER_WAITS
    };
    let mut counted = false;
    loop {
        let w = word.load(Ordering::SeqCst);
        let low = w as u32;
        if low & blockers == 0 {
            if low & RW_READERS >= RW_MAX_READERS {
                if counted {
                    word.fetch_sub(RW_RWAIT, Ordering::SeqCst);
                }
                return Err(RwError::Again);
            }
            let new = w
                .wrapping_add(1)
                .wrapping_sub(if counted { RW_RWAIT } else { 0 });
            if word
                .compare_exchange(w, new, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Ok(());
            }
            continue;
        }
        let Some(deadline) = deadline else {
            return Err(RwError::Busy);
        };
        if !counted {
            counted = word
                .compare_exchange(
                    w,
                    w.wrapping_add(RW_RWAIT),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok();
            continue;
        }
        if futex.rw_wait(word, low, deadline, RW_READER_BITS) == Wait::TimedOut {
            let old = word.fetch_sub(RW_RWAIT, Ordering::SeqCst);
            // (preferring readers, a writer's unlock woke the readers in place of a writer: the last of them to give up passes
            // the wake on)
            if prefer_readers
                && old as u32 & RW_HOLDERS == 0
                && rw_writers_waiting(old) != 0
                && rw_readers_waiting(old) == 1
            {
                futex.rw_wake(word, 1, RW_WRITER_BITS);
            }
            return Err(RwError::TimedOut);
        }
    }
}

/// Take the write lock. `deadline`: `None` not to wait at all.
pub fn rw_write<F: RwFutex>(
    word: &AtomicU64,
    deadline: Option<u64>,
    futex: &F,
) -> Result<(), RwError> {
    let mut counted = false;
    loop {
        let w = word.load(Ordering::SeqCst);
        let low = w as u32;
        if low & RW_HOLDERS == 0 {
            let mut new = w | u64::from(RW_WRITER);
            if counted {
                new = rw_mark(new.wrapping_sub(RW_WWAIT));
            }
            if word
                .compare_exchange(w, new, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Ok(());
            }
            continue;
        }
        let Some(deadline) = deadline else {
            return Err(RwError::Busy);
        };
        if !counted {
            let new = rw_mark(w.wrapping_add(RW_WWAIT));
            counted = word
                .compare_exchange(w, new, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok();
            continue;
        }
        if futex.rw_wait(word, low, deadline, RW_WRITER_BITS) == Wait::TimedOut {
            let mut w = word.load(Ordering::SeqCst);
            let new = loop {
                let new = rw_mark(w.wrapping_sub(RW_WWAIT));
                match word.compare_exchange(w, new, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(_) => break new,
                    Err(now) => w = now,
                }
            };
            // the last waiting writer is gone: the readers it held back may go in (if a writer holds the lock, its unlock
            // wakes them)
            if rw_writers_waiting(new) == 0
                && new as u32 & RW_WRITER == 0
                && rw_readers_waiting(new) != 0
            {
                futex.rw_wake(word, u32::MAX, RW_READER_BITS);
            }
            return Err(RwError::TimedOut);
        }
    }
}

/// Let go of a read lock or the write lock, whichever the caller holds (the lock does not know the thread); false if nobody holds
/// it. One atomic step, and the lock is not touched after it.
pub fn rw_unlock<F: RwFutex>(word: &AtomicU64, prefer_readers: bool, futex: &F) -> bool {
    let w = word.load(Ordering::SeqCst);
    if w as u32 & RW_HOLDERS == 0 {
        return false;
    }
    let at: *const AtomicU64 = word;
    if w as u32 & RW_WRITER != 0 {
        let old = word.fetch_sub(u64::from(RW_WRITER), Ordering::SeqCst);
        let (readers, writers) = (rw_readers_waiting(old) != 0, rw_writers_waiting(old) != 0);
        if writers && !(prefer_readers && readers) {
            futex.rw_wake(at, 1, RW_WRITER_BITS);
        } else if readers {
            futex.rw_wake(at, u32::MAX, RW_READER_BITS);
        }
    } else {
        let old = word.fetch_sub(1, Ordering::SeqCst);
        if old as u32 & RW_HOLDERS == 1 && rw_writers_waiting(old) != 0 {
            futex.rw_wake(at, 1, RW_WRITER_BITS);
        }
    }
    true
}
