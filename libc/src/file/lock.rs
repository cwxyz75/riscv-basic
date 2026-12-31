//! Who holds which stream (T52; `docs/records/notes/t52-stream-locks.md`).
//!
//! Each stream has a lock ([`StreamLock`]) over every field of its `FILE` but `prev` and `next` (`OPEN`'s).
//!
//! **Order:** a stream's lock, then `OPEN`, then nothing. A stream's lock is the outermost lock of the library: nothing waits for one while
//! holding another lock of the library's (`OPEN` among them), and no call waits for a second stream but by the program's own `flockfile`
//! (the flush of standard output before a terminal read is a `try`). `OPEN` is taken under a stream's lock to link and unlink a stream, to retire a record and to wake a walk; a walk looks
//! the list up under `OPEN` and lets it go before it takes a stream.
//!
//! A program with one thread takes no lock in a stream call: the call only records the stream on its stack ([`Hold`]), and
//! [`materialize`], at the first `pthread_create`, takes the locks of the calls then under way. `flockfile` always takes the lock.
//!
//! The records are chained from the thread's block, so that a `siglongjmp`, a handler's changed `pc`, `pthread_exit` or `exit` that leaves
//! a call gives up what the call holds ([`leave_holds`]). Three things are recorded: a call's take of a stream, the mark that the holder
//! waits for input, and a walk queued for a busy stream. `flockfile`'s takes are not recorded: they are the program's to give back, and a
//! thread that ends holding one passes the stream on.
//!
//! **The walk and a reader.** `exit` and `fflush(NULL)` wait until a stream is free *or* its holder waits for input. The walk queues a
//! record on a list under `OPEN` and waits on the stream's PI lock (the holder runs at its priority); a holder that marks itself waiting for
//! input and finds walks queued wakes them ([`tell`]). Each side stores, then loads, both `SeqCst`: the walk sees the mark or the holder
//! sees the walk.

use super::File;
use crate::errno;
use crate::thread::StreamLock;
use core::ffi::c_int;
use core::marker::PhantomData;
use core::sync::atomic::{compiler_fence, AtomicBool, AtomicUsize, Ordering};
use rt::sys;

/// [`Hold::kind`]: a call's take of the stream that holds its lock, one made while the process had one thread (no lock), the holder's mark
/// that it waits for input, and a walk queued for the stream ([`Queued`]).
const LOCKED: u8 = 0;
const UNLOCKED: u8 = 1;
const INPUT: u8 = 2;
const QUEUED: u8 = 3;

/// One record of a call under way, on its stack.
#[repr(C)]
pub(crate) struct Hold {
    prev: usize,
    file: *mut File,
    /// The handlers running as it was made (`sig::level`).
    level: u32,
    kind: u8,
    /// A take: it lifted the holder's mark, which it puts back. An input mark: what the stream's `reading` was before.
    was: bool,
    /// An input mark: the stream's `lifted` before it, which counts for the wait around this one.
    lifted: u32,
}

/// A walk's place among those queued for busy streams.
#[repr(C)]
pub(super) struct Queued {
    hold: Hold,
    /// The next of [`super::OpenList::walkers`].
    next: *mut Queued,
    thread: *const rt::tls::SignalState,
    /// A holder has interrupted this thread for this record.
    woken: bool,
}

/// How many walks are queued: a holder looks at the list only if one is.
static WALKS: AtomicUsize = AtomicUsize::new(0);

/// The stream, recorded until this goes.
pub(crate) struct Taken<'a> {
    rec: usize,
    _hold: PhantomData<&'a mut Hold>,
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        if crate::sig::me().holds.load(Ordering::Relaxed) == self.rec {
            let rec = self.rec as *mut Hold;
            // SAFETY: this call's record, the newest; inside the call's entry, which was made before the record and ends after this.
            unsafe {
                // (what a handler's call wrote to a stream its thread was reading is written before the wait goes on)
                // (as is what a handler left buffered when a read inside the wait ends and the wait around it goes on)
                let tried = (*rec).was && matches!((*rec).kind, LOCKED | UNLOCKED | INPUT);
                if tried {
                    write_out((*rec).file);
                }
                pop(tried);
            }
        }
    }
}

/// # Safety
/// `f` is held by the calling thread.
#[inline(never)]
unsafe fn write_out(f: *mut File) {
    // SAFETY: the caller's.
    unsafe {
        if (*f).wlen != 0 {
            super::drain(f);
        }
    }
}

/// # Safety
/// `f` is a static stream or a record [`super::adopt`] made (none is ever freed).
#[inline]
pub(super) unsafe fn lock_of<'a>(f: *mut File) -> &'a StreamLock {
    // SAFETY: the caller's; the lock is shared by all.
    unsafe { &*core::ptr::addr_of!((*f).lock) }
}

unsafe fn reading_of<'a>(f: *mut File) -> &'a AtomicBool {
    // SAFETY: as `lock_of`.
    unsafe { &*core::ptr::addr_of!((*f).reading) }
}

impl Hold {
    pub(crate) const fn new() -> Hold {
        Hold {
            prev: 0,
            file: core::ptr::null_mut(),
            level: 0,
            kind: LOCKED,
            was: false,
            lifted: 0,
        }
    }

    unsafe fn push(&mut self, f: *mut File, kind: u8) -> Taken<'_> {
        let me = crate::sig::me();
        self.file = f;
        self.level = crate::sig::level(me);
        self.kind = kind;
        // (a take over the holder's own input wait, by a handler: the stream is not only waited on while the call has it)
        // SAFETY: the caller holds the stream.
        self.was =
            matches!(kind, LOCKED | UNLOCKED) && unsafe { reading_of(f).load(Ordering::Relaxed) };
        if self.was {
            // SAFETY: as above.
            unsafe { reading_of(f).store(false, Ordering::SeqCst) };
        }
        self.prev = me.holds.load(Ordering::Relaxed);
        let rec = self as *mut Hold as usize;
        compiler_fence(Ordering::SeqCst);
        me.holds.store(rec, Ordering::Relaxed);
        Taken {
            rec,
            _hold: PhantomData,
        }
    }

    /// Take `f` for a stream call, waiting; with one thread, only record it. `EBADF`: the stream was closed; `ENOMEM` or `EDEADLK`: the
    /// lock was refused. Nothing was done to the stream.
    ///
    /// # Safety
    /// As [`lock_of`]; inside an entry that was made before `self`.
    pub(crate) unsafe fn take(&mut self, f: *mut File) -> Result<Taken<'_>, c_int> {
        // SAFETY: the caller's.
        unsafe {
            // (no handler runs between this look and the push: the entry. A thread made later finds the record: `materialize`)
            if !crate::thread::threaded() {
                if super::closed(f) {
                    return Err(super::EBADF);
                }
                return Ok(self.push(f, UNLOCKED));
            }
            lock_of(f).lock(true)?;
            if super::closed(f) {
                release(f);
                return Err(super::EBADF);
            }
            Ok(self.push(f, LOCKED))
        }
    }

    /// [`take`](Self::take) only if it is free now (`EBUSY` if not).
    ///
    /// # Safety
    /// As [`take`](Self::take).
    pub(super) unsafe fn try_take(&mut self, f: *mut File) -> Result<Taken<'_>, c_int> {
        // SAFETY: the caller's.
        unsafe {
            if !crate::thread::threaded() {
                return Ok(self.push(f, UNLOCKED));
            }
            lock_of(f).lock(false)?;
            Ok(self.push(f, LOCKED))
        }
    }

    /// The take of `exit`'s and `fflush(NULL)`'s walk: `None` for a stream whose holder waits for input (there is nothing to write, and
    /// the input may never come); else it is waited for.
    ///
    /// # Safety
    /// As [`take`](Self::take).
    pub(super) unsafe fn walk_take(&mut self, f: *mut File) -> Result<Option<Taken<'_>>, c_int> {
        // SAFETY: the caller's.
        unsafe {
            if !crate::thread::threaded() {
                return Ok(Some(self.push(f, UNLOCKED)));
            }
            match lock_of(f).lock(false) {
                Ok(()) => {}
                Err(crate::thread::EBUSY) => {
                    if reading_of(f).load(Ordering::SeqCst) {
                        return Ok(None);
                    }
                    crate::testhooks::at_walk_queue(false);
                    if !queue_for(f)? {
                        return Ok(None);
                    }
                }
                Err(e) => return Err(e),
            }
            Ok(Some(self.push(f, LOCKED)))
        }
    }

    /// An `*_unlocked` write by the thread over its own input wait on `f` (a handler's) lifts the mark as a take does, and what it wrote
    /// is written out before the mark is set again. `None`: there is no such wait.
    ///
    /// # Safety
    /// As [`take`](Self::take).
    pub(super) unsafe fn over_wait(&mut self, f: *mut File) -> Option<Taken<'_>> {
        // SAFETY: the caller's.
        unsafe {
            if !reading_of(f).load(Ordering::Relaxed)
                || (crate::thread::threaded() && !lock_of(f).mine(crate::thread::my_tid()))
            {
                return None;
            }
            Some(self.push(f, UNLOCKED))
        }
    }

    /// The holder of `f` is about to wait for input: a walk may pass the stream, and those queued for it are woken. `None` for a thread
    /// that does not hold the stream (an `*_unlocked` call without `flockfile`).
    ///
    /// # Safety
    /// As [`take`](Self::take).
    pub(super) unsafe fn input_wait(&mut self, f: *mut File) -> Option<Taken<'_>> {
        // SAFETY: the caller's.
        unsafe {
            if crate::thread::threaded() && !lock_of(f).mine(crate::thread::my_tid()) {
                return None;
            }
            let taken = self.push(f, INPUT);
            let rec = taken.rec as *mut Hold;
            (*rec).was = reading_of(f).load(Ordering::Relaxed);
            // (a handler's `flockfile` over this wait lifts and restores this wait's mark; the count of one around it is kept)
            (*rec).lifted = (*f).lifted;
            (*f).lifted = 0;
            mark(f);
            Some(taken)
        }
    }
}

/// The holder of `f` waits for input, from now.
#[inline(never)]
unsafe fn mark(f: *mut File) {
    // SAFETY: the caller holds the stream.
    unsafe { reading_of(f).store(true, Ordering::SeqCst) };
    tell(f);
}

/// Wake the walks queued for `f`, if any: they look at the mark again.
fn tell(f: *mut File) {
    if WALKS.load(Ordering::SeqCst) == 0 {
        return;
    }
    let list = super::OPEN.lock();
    let mut q = list.walkers;
    while !q.is_null() {
        // SAFETY: a queued record stays on its walk's stack, and its thread alive, until it is unlinked under this lock.
        unsafe {
            if (*q).hold.file == f {
                let t = &*(*q).thread;
                let handle = t.handle.load(Ordering::SeqCst);
                // (0 would name this thread: a `fork` child's record, queued by a walk the fork interrupted)
                if handle != 0 {
                    (*q).woken = true;
                    // (the word, then the interrupt: a sleep that has not begun is not begun, one under way ends)
                    t.poke.swap(1, Ordering::SeqCst);
                    sys::thread_interrupt(handle);
                }
            }
            q = (*q).next;
        }
    }
}

/// The walk's way to a busy stream `f`: queued, until the stream is this thread's (true) or its holder waits for input (false).
///
/// # Safety
/// As [`Hold::take`].
unsafe fn queue_for(f: *mut File) -> Result<bool, c_int> {
    let me = crate::sig::me();
    // (a holder could not wake a thread it has no handle for; the first thread's may not have been had when it was first asked)
    if me.handle.load(Ordering::SeqCst) == 0 {
        crate::sigsend::first_thread();
    }
    if me.handle.load(Ordering::SeqCst) == 0 {
        return Err(crate::errno::ENOMEM);
    }
    let mut q = Queued {
        hold: Hold::new(),
        next: core::ptr::null_mut(),
        thread: me,
        woken: false,
    };
    let at = core::ptr::addr_of_mut!(q);
    // SAFETY: `q` lives until it is popped below, or by `leave_holds` as this frame is left.
    unsafe {
        let mut list = super::OPEN.lock();
        (*at).next = list.walkers;
        list.walkers = at;
        WALKS.fetch_add(1, Ordering::SeqCst);
        (*at).hold.file = f;
        (*at).hold.level = crate::sig::level(me);
        (*at).hold.kind = QUEUED;
        (*at).hold.prev = me.holds.load(Ordering::Relaxed);
        me.holds.store(at as usize, Ordering::Relaxed);
        drop(list);
        crate::testhooks::at_walk_queue(true);
        let r = lock_of(f).lock_unless(|| reading_of(f).load(Ordering::SeqCst));
        pop(false);
        r
    }
}

/// Take the record `q` off the walks' list, and with it the interrupt a holder may have left pending for this thread: the next wait, about
/// something else, must not end for it. Nothing is lost with it: a signal is in the pending set, which the look below reads.
#[inline(never)]
unsafe fn unqueue(q: *mut Queued) {
    let mut list = super::OPEN.lock();
    // SAFETY: linked, under the lock.
    unsafe {
        let mut at = core::ptr::addr_of_mut!(list.walkers);
        while !(*at).is_null() {
            if *at == q {
                *at = (*q).next;
                WALKS.fetch_sub(1, Ordering::SeqCst);
                break;
            }
            at = core::ptr::addr_of_mut!((**at).next);
        }
    }
    drop(list);
    // (no holder reaches it now: `woken` is final)
    // SAFETY: the caller's record.
    if unsafe { (*q).woken } {
        crate::testhooks::at_drain();
        let never = core::sync::atomic::AtomicU32::new(0);
        // (a wait that would sleep takes a pending interrupt; its time, 1 ms after boot, has passed, so it does not sleep. A poll, deadline
        // 0, takes none)
        sys::futex_wait(never.as_ptr(), 0, 1);
        crate::sig::owed();
    }
}

/// The process is about to have a second thread (the caller is its only one): the calls under way, which took no lock, take theirs.
pub(crate) fn materialize() {
    let mut rec = crate::sig::me().holds.load(Ordering::Relaxed) as *mut Hold;
    while !rec.is_null() {
        // SAFETY: the records of this thread's calls under way.
        unsafe {
            if (*rec).kind == UNLOCKED {
                // (free, `flockfile`'s already, or left by a thread that ended holding it: nobody to wait for)
                if lock_of((*rec).file).lock(true).is_ok() {
                    (*rec).kind = LOCKED;
                }
            }
            rec = (*rec).prev as *mut Hold;
        }
    }
}

/// `flockfile` and `ftrylockfile` have taken `f`: a handler's, over its thread's input wait, lifts the mark until the last is given back.
unsafe fn lift_for_program(f: *mut File) {
    // SAFETY: the caller holds the stream.
    unsafe {
        if (*f).lifted != 0 || reading_of(f).load(Ordering::Relaxed) {
            (*f).lifted += 1;
            reading_of(f).store(false, Ordering::SeqCst);
        }
    }
}

/// Give back one take of `f`'s lock; the last one of a closed stream gives its record to the next opening.
///
/// # Safety
/// As [`Hold::take`].
unsafe fn release(f: *mut File) {
    // SAFETY: the caller's; `dead` is looked at only by the holder.
    unsafe {
        lock_of(f).unlock(|| {
            // (a call recorded with no lock may still be under the ones that had it: a `fork` child's)
            if (*f).dead && !recorded(f) {
                // (still held: an opening that takes the record now writes none of what the lock keeps)
                (*f).dead = false;
                super::retire(f);
            }
        });
    }
}

/// Whether a take with no lock of the calling thread's records `f`.
fn recorded(f: *mut File) -> bool {
    let mut rec = crate::sig::me().holds.load(Ordering::Relaxed) as *const Hold;
    while !rec.is_null() {
        // SAFETY: the records of this thread's calls under way.
        unsafe {
            if (*rec).file == f && (*rec).kind == UNLOCKED {
                return true;
            }
            rec = (*rec).prev as *const Hold;
        }
    }
    false
}

/// An input wait is over: the stream is marked as it was before (a walk queued meanwhile is told), by `pop`'s rule for `written`.
#[inline(never)]
unsafe fn end_input(was: bool, lifted: u32, written: bool, f: *mut File) {
    // SAFETY: the caller holds the stream.
    unsafe {
        (*f).lifted = lifted;
        if was && (written || (*f).wlen == 0) {
            mark(f);
        } else {
            reading_of(f).store(false, Ordering::SeqCst);
        }
    }
}

/// A `funlockfile` over an input wait whose mark it did not lift: the take it gives back is one a handler made over the wait around this
/// one, which is then owed its mark as this one ends. (A balanced `flockfile` pair made under a call that lifted the mark comes here
/// too and may give the count back early: the stream is then marked while `flockfile` holds it, its holder only waiting, and every
/// write to a marked stream is written out, so nothing is lost.)
unsafe fn give_back_around(f: *mut File) {
    let mut rec = crate::sig::me().holds.load(Ordering::Relaxed) as *mut Hold;
    while !rec.is_null() {
        // SAFETY: the records of this thread's calls under way.
        unsafe {
            if (*rec).file == f && (*rec).kind == INPUT && (*rec).lifted != 0 {
                (*rec).lifted -= 1;
                if (*rec).lifted == 0 {
                    (*rec).was = true;
                }
                return;
            }
            rec = (*rec).prev as *mut Hold;
        }
    }
}

/// Take off the newest record, and give up what it holds. A take that lifted the holder's mark puts it back: always if its output was
/// `written` (tried: a write that fails must not keep a walk waiting), else only with none left, so that no walk passes what a call left
/// by a jump had buffered. Then a walk waits for the next call on the stream, though the holder only waits for input: it takes a jump out
/// of a handler that interrupted a stream call, after which POSIX says nothing of the stream.
unsafe fn pop(written: bool) {
    let me = crate::sig::me();
    let rec = me.holds.load(Ordering::Relaxed) as *mut Hold;
    if rec.is_null() {
        return;
    }
    // SAFETY: the record of a call under way, or of one being left, whose frame is still there.
    unsafe {
        // (unlinked first: a handler run by what follows may jump, and finds it gone)
        me.holds.store((*rec).prev, Ordering::Relaxed);
        let f = (*rec).file;
        match (*rec).kind {
            QUEUED => unqueue(rec.cast()),
            INPUT => end_input((*rec).was, (*rec).lifted, written, f),
            kind => {
                if (*rec).was && (written || (*f).wlen == 0) {
                    mark(f);
                }
                if kind == LOCKED {
                    release(f);
                } else if (*f).dead && !recorded(f) && !lock_of(f).mine(crate::thread::my_tid()) {
                    (*f).dead = false;
                    super::retire(f);
                }
            }
        }
    }
}

/// In a `fork` child: [`super::fork_child`] for the streams the calls under way hold.
pub(super) fn after_fork_held(old: u64, new: u64) {
    let mut rec = crate::sig::me().holds.load(Ordering::Relaxed) as *const Hold;
    while !rec.is_null() {
        // SAFETY: the records of this thread's calls under way; a stream's record is never freed.
        unsafe {
            lock_of((*rec).file).after_fork(old, new);
            rec = (*rec).prev as *const Hold;
        }
    }
}

/// Let go of the streams of the calls made at `level` handlers or deeper (`sig::level`; 0: of all): the calls that a `siglongjmp`, a
/// handler's changed `pc`, `pthread_exit` or `exit` leaves for good. This is the one place where a call that is left gives its holds up.
pub(crate) fn leave_holds(level: u32) {
    let me = crate::sig::me();
    let due = || {
        let rec = me.holds.load(Ordering::Relaxed) as *const Hold;
        // SAFETY: the newest record, of a call under way or being left.
        !rec.is_null() && unsafe { (*rec).level } >= level
    };
    if !due() {
        return;
    }
    // (no handler runs between the releases: a release never delivers, and at this depth nothing else does)
    me.depth.fetch_add(1, Ordering::Relaxed);
    while due() {
        // SAFETY: the depth is raised.
        unsafe { pop(false) };
    }
    me.depth.fetch_sub(1, Ordering::SeqCst);
}

/// `flockfile` returns nothing, so a refused lock cannot be told: the process ends, saying which.
#[no_mangle]
pub unsafe extern "C" fn flockfile(f: *mut File) {
    let _entry = crate::sig::enter();
    // SAFETY: the program's stream.
    if let Err(e) = unsafe { lock_of(f).lock(true).map(|()| lift_for_program(f)) } {
        rt::println!("##ABORT flockfile: the stream's lock was refused (errno {e})");
        rt::sys::exit(134);
    }
}

#[no_mangle]
pub unsafe extern "C" fn ftrylockfile(f: *mut File) -> c_int {
    let _entry = crate::sig::enter();
    // SAFETY: the program's stream.
    match unsafe { lock_of(f).lock(false) } {
        // SAFETY: held now.
        Ok(()) => {
            unsafe { lift_for_program(f) };
            0
        }
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

/// Test hook: the id the stream's lock word names (0: free). A word left naming a thread of another process is taken from it as from a
/// dead owner, so no call shows it.
#[no_mangle]
unsafe extern "C" fn __os_stream_owner(f: *mut File) -> u64 {
    // SAFETY: the program's stream.
    unsafe { lock_of(f).owner() }
}

#[no_mangle]
pub unsafe extern "C" fn funlockfile(f: *mut File) {
    let _entry = crate::sig::enter();
    // SAFETY: the program's stream; `lifted` is the holder's.
    unsafe {
        if lock_of(f).mine(crate::thread::my_tid()) {
            match (*f).lifted {
                0 => give_back_around(f),
                // (written out while the mark is still lifted: a handler may jump out of the write, and the stream is still held)
                1 => {
                    write_out(f);
                    // (looked at again: a handler in the write may have taken the stream and kept it, or given this take back itself)
                    if (*f).lifted != 0 {
                        (*f).lifted -= 1;
                        if (*f).lifted == 0 {
                            mark(f);
                        }
                    }
                }
                _ => (*f).lifted -= 1,
            }
        }
        release(f);
    }
}
