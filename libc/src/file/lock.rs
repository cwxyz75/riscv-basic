//! Who holds which stream (T52; `docs/records/notes/t52-stream-locks.md`).
//!
//! Each stream has a lock ([`StreamLock`]) over every field of its `FILE` but `prev` and `next` (`OPEN`'s). It is the outermost lock of the
//! library: nothing waits for one while holding another lock of the library's, `OPEN` may be taken under it, and no call holds two but by
//! `try` (the flush of standard output before a terminal read). Every stream call that is an entry takes it; the one-byte calls take it only
//! once there may be a second thread ([`crate::thread::threaded`]).
//!
//! A call's take is recorded on its stack ([`Hold`]), chained from the thread's block: a `siglongjmp`, a handler's changed `pc`, `pthread_exit` or `exit` that
//! leaves the call lets go of it ([`leave_holds`]). `flockfile`'s takes are not recorded: they are the program's to give back, and a thread
//! that ends holding one passes the stream on.

use super::File;
use crate::errno;
use crate::thread::StreamLock;
use core::ffi::c_int;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicBool, Ordering};

/// [`Hold::input`]: the call has set no hint.
const NOT_SET: u8 = 2;

/// One take of a stream by a stream call, on the call's stack.
pub(crate) struct Hold {
    prev: usize,
    file: *mut File,
    /// What the stream's `reading` was before the wait this call set it for.
    input: u8,
}

/// The stream, held until this goes.
pub(crate) struct Taken<'a> {
    rec: usize,
    _hold: PhantomData<&'a mut Hold>,
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        if crate::sig::me().holds.load(Ordering::Relaxed) == self.rec {
            // SAFETY: inside the call's entry, which was made before the record and ends after this.
            unsafe { pop() };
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
            input: NOT_SET,
        }
    }

    unsafe fn push(&mut self, f: *mut File) -> Taken<'_> {
        let me = crate::sig::me();
        self.file = f;
        self.input = NOT_SET;
        self.prev = me.holds.load(Ordering::Relaxed);
        let rec = self as *mut Hold as usize;
        me.holds.store(rec, Ordering::Relaxed);
        Taken {
            rec,
            _hold: PhantomData,
        }
    }

    /// Take `f` for a stream call, waiting. `EBADF`: the stream was closed; `ENOMEM` or `EDEADLK`: the lock was refused. Nothing was
    /// done to the stream.
    ///
    /// # Safety
    /// As [`lock_of`]; inside an entry that was made before `self`.
    pub(crate) unsafe fn take(&mut self, f: *mut File) -> Result<Taken<'_>, c_int> {
        // SAFETY: the caller's.
        unsafe {
            lock_of(f).lock(true)?;
            if super::closed(f) {
                release(f);
                return Err(super::EBADF);
            }
            Ok(self.push(f))
        }
    }

    /// [`take`](Self::take) only if it is free now (`EBUSY` if not).
    ///
    /// # Safety
    /// As [`take`](Self::take).
    pub(super) unsafe fn try_take(&mut self, f: *mut File) -> Result<Taken<'_>, c_int> {
        // SAFETY: the caller's.
        unsafe {
            lock_of(f).lock(false)?;
            Ok(self.push(f))
        }
    }

    /// The take of `exit`'s and `fflush(NULL)`'s walk: `None` for a stream that another thread holds while it waits for input (there is
    /// nothing to write, and the input may never come); else it is waited for.
    ///
    /// # Safety
    /// As [`take`](Self::take).
    pub(super) unsafe fn walk_take(&mut self, f: *mut File) -> Result<Option<Taken<'_>>, c_int> {
        // SAFETY: the caller's.
        unsafe {
            match lock_of(f).lock(false) {
                Ok(()) => {}
                Err(crate::thread::EBUSY) => {
                    if reading_of(f).load(Ordering::Acquire) {
                        return Ok(None);
                    }
                    lock_of(f).lock(true)?;
                }
                Err(e) => return Err(e),
            }
            Ok(Some(self.push(f)))
        }
    }
}

/// Give back one take of `f`; the last one of a closed stream gives its record to the next opening.
///
/// # Safety
/// As [`Hold::take`].
unsafe fn release(f: *mut File) {
    // SAFETY: the caller's; `dead` is looked at only by the holder.
    unsafe {
        lock_of(f).unlock(|| {
            (*f).flocked = 0;
            if (*f).dead {
                // (still held: an opening that takes the record now writes none of what the lock keeps)
                (*f).dead = false;
                super::retire(f);
            }
        });
    }
}

/// The takes of `f` that the records of this thread's calls name, and whether one of them waits for input.
unsafe fn recorded_takes(f: *mut File) -> (u32, bool) {
    let mut rec = crate::sig::me().holds.load(Ordering::Relaxed) as *const Hold;
    let (mut n, mut input) = (0, false);
    while !rec.is_null() {
        // SAFETY: the records of this thread's calls under way.
        unsafe {
            if (*rec).file == f {
                n += 1;
                input |= (*rec).input != NOT_SET;
            }
            rec = (*rec).prev as *const Hold;
        }
    }
    (n, input)
}

/// Whether this thread holds `f` more often than anything left says.
///
/// # Safety
/// As [`lock_of`].
pub(super) unsafe fn held_over(f: *mut File) -> bool {
    // SAFETY: the caller's; `flocked` is the holder's, which is this thread when the count is not 0.
    unsafe {
        let takes = lock_of(f).takes();
        takes != 0 && takes > (*f).flocked.saturating_add(recorded_takes(f).0)
    }
}

/// Give back one take of `f` that nothing names.
///
/// # Safety
/// [`held_over`] said so; inside an entry.
pub(super) unsafe fn give_back(f: *mut File) {
    // SAFETY: the caller's.
    unsafe {
        // (the wait for input that the hint was for went with the record)
        if !recorded_takes(f).1 {
            reading_of(f).store(false, Ordering::Release);
        }
        release(f);
    }
}

/// Let go of the newest record's stream.
unsafe fn pop() {
    let me = crate::sig::me();
    let rec = me.holds.load(Ordering::Relaxed) as *mut Hold;
    if rec.is_null() {
        return;
    }
    // SAFETY: the record of a call under way, or of one being left, whose frame is still there.
    unsafe {
        // (unlinked first: a handler run by the release may jump, and finds it gone)
        me.holds.store((*rec).prev, Ordering::Relaxed);
        let f = (*rec).file;
        if (*rec).input != NOT_SET {
            reading_of(f).store((*rec).input != 0, Ordering::Release);
        }
        release(f);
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

/// Let go of the streams held by the records newer than `to` (0: of all): the calls that a `siglongjmp`, a handler's changed `pc`,
/// `pthread_exit` or `exit` leaves for good. Called from `words::put`, `pthread_exit` and `exit`.
pub(crate) fn leave_holds(to: usize) {
    let me = crate::sig::me();
    let due = || {
        let rec = me.holds.load(Ordering::Relaxed);
        rec != 0 && rec != to
    };
    if !due() {
        return;
    }
    // (no handler runs between the releases: a release never delivers, and at this depth nothing else does)
    me.depth.fetch_add(1, Ordering::Relaxed);
    while due() {
        // SAFETY: the depth is raised.
        unsafe { pop() };
    }
    me.depth.fetch_sub(1, Ordering::SeqCst);
}

/// The call that holds `f` is about to wait for input: the walk may skip the stream. What [`waited`] puts back; `None` for a call that
/// holds nothing (`*_unlocked`), and for one inside such a wait of the same record (a handler's unlocked read over it): the outer wait's
/// hint stands, and what is saved is its own.
pub(super) unsafe fn waiting(f: *mut File) -> Option<bool> {
    let rec = crate::sig::me().holds.load(Ordering::Relaxed) as *mut Hold;
    // SAFETY: the newest record of this thread.
    unsafe {
        if rec.is_null() || (*rec).file != f || (*rec).input != NOT_SET {
            return None;
        }
        let was = reading_of(f).swap(true, Ordering::Release);
        (*rec).input = u8::from(was);
        Some(was)
    }
}

pub(super) unsafe fn waited(f: *mut File, was: bool) {
    let rec = crate::sig::me().holds.load(Ordering::Relaxed) as *mut Hold;
    // SAFETY: as [`waiting`], which found the record; a handler's calls have taken theirs off again.
    unsafe {
        reading_of(f).store(was, Ordering::Release);
        (*rec).input = NOT_SET;
    }
}

/// `flockfile` returns nothing, so a refused lock cannot be told: the process ends, saying which.
#[no_mangle]
pub unsafe extern "C" fn flockfile(f: *mut File) {
    let _entry = crate::sig::enter();
    // SAFETY: the program's stream.
    if let Err(e) = unsafe { lock_of(f).lock(true) } {
        rt::println!("##ABORT flockfile: the stream's lock was refused (errno {e})");
        rt::sys::exit(134);
    }
    // SAFETY: held by this thread.
    unsafe { (*f).flocked = (*f).flocked.saturating_add(1) };
}

#[no_mangle]
pub unsafe extern "C" fn ftrylockfile(f: *mut File) -> c_int {
    let _entry = crate::sig::enter();
    // SAFETY: the program's stream.
    match unsafe { lock_of(f).lock(false) } {
        Ok(()) => {
            // SAFETY: held by this thread.
            unsafe { (*f).flocked = (*f).flocked.saturating_add(1) };
            0
        }
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn funlockfile(f: *mut File) {
    let _entry = crate::sig::enter();
    // SAFETY: the program's stream, whose `flocked` is the holder's.
    unsafe {
        if lock_of(f).takes() != 0 {
            (*f).flocked = (*f).flocked.saturating_sub(1);
        }
        release(f);
    }
}
