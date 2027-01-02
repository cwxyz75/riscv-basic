//! `pthread_cancel` (SGN4, T56). A request is a word of the thread's, not a signal number of the program's.
//!
//! **Deferred** (the default): acted on at a cancellation point. A function that is one begins with [`point`]; a library wait made under it ends when
//! the request is there ([`interrupts`]), the function returns up to its own end, and the guard ends the thread there: no Rust frame is skipped.
//! **Asynchronous**: the signal thread stops the thread at its return to user code and sends it to [`__os_cancel_now`] (`sigthread.rs`); a thread
//! inside the library acts as it leaves it.
//!
//! Acting runs the cleanup handlers (`pthread_cleanup_push`), then the key destructors, and ends the thread with `PTHREAD_CANCELED`.

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicUsize, Ordering};

use rt::tls::Tcb;

use crate::errno;

/// `pthread_cancel` has asked.
pub(crate) const ASKED: u32 = 1;
/// `pthread_setcancelstate(PTHREAD_CANCEL_DISABLE)`, and a thread that is acting.
pub(crate) const DISABLED: u32 = 2;
/// `PTHREAD_CANCEL_ASYNCHRONOUS`.
pub(crate) const ASYNC: u32 = 4;
/// A wait has ended for the request: the thread ends as the call does.
pub(crate) const ACTING: u32 = 8;
/// The thread is inside a cancellation point.
pub(crate) const POINT: u32 = 16;
/// The call has taken or given data: it returns what it did, and the request waits for the next point (POSIX: a cancellation that loses
/// data is none).
pub(crate) const MOVED: u32 = 32;

const CANCELED: *mut c_void = usize::MAX as *mut c_void;
const EINVAL: c_int = 22;
const ESRCH: c_int = 3;

fn word() -> &'static core::sync::atomic::AtomicU32 {
    &crate::sig::me().cancel
}

/// The thread is asked, may be cancelled, and is asynchronous.
pub(crate) fn async_due(cancel: u32) -> bool {
    cancel & (ASKED | ASYNC | DISABLED) == ASKED | ASYNC
}

/// A wait of the library's: is it to end because the thread is to be cancelled? From then on the thread is acting.
pub(crate) fn interrupts() -> bool {
    // (a wait of a handler run over a call's frames ends for no cancellation, which could not act there: the call acts as the handler
    // returns. Ended, a handler that retries would never sleep again)
    if crate::sig::me().calling.load(Ordering::SeqCst) != 0 {
        return false;
    }
    let w = word();
    let c = w.load(Ordering::SeqCst);
    if c & DISABLED != 0 {
        return false;
    }
    if c & ACTING != 0 {
        return true;
    }
    if c & ASKED != 0 && c & (POINT | ASYNC) != 0 {
        w.fetch_or(ACTING, Ordering::SeqCst);
        return true;
    }
    false
}

/// The current call has had an effect that its caller must hear of (bytes moved, a connection taken).
pub(crate) fn moved() {
    word().fetch_or(MOVED, Ordering::Relaxed);
}

/// The outermost of the library's calls, or the point, is ending and a wait of it ended for the request: the thread ends, unless the call has
/// moved data, which it then returns.
pub(crate) fn settle() {
    let w = word();
    let c = w.load(Ordering::SeqCst);
    if c & (ACTING | DISABLED) != ACTING || !outside() {
        return;
    }
    if c & MOVED != 0 {
        w.fetch_and(!ACTING, Ordering::SeqCst);
        return;
    }
    act()
}

/// Whether the calling thread is outside every library entry and lock: the only place it can end.
fn outside() -> bool {
    let me = crate::sig::me();
    me.depth.load(Ordering::SeqCst) == 0
        && me.held.load(Ordering::SeqCst) == 0
        && me.calling.load(Ordering::SeqCst) == 0
}

/// An asynchronous cancellation that waited for the thread to leave the library.
pub(crate) fn act_if_async() {
    if async_due(word().load(Ordering::SeqCst)) && outside() {
        act();
    }
}

/// End the calling thread as cancelled. Only [`outside`] the library.
pub(crate) fn act() -> ! {
    let w = word();
    w.fetch_or(DISABLED, Ordering::SeqCst);
    w.fetch_and(!(ACTING | POINT), Ordering::SeqCst);
    // SAFETY: as `pthread_exit`.
    unsafe { crate::thread::pthread_exit(CANCELED) }
}

/// A cancellation point: the function's first line, so that the guard is the last thing dropped.
#[must_use]
pub(crate) struct Point {
    outer: bool,
}

/// The caller's cancellation point stands again, after a handler that left an inner call for good may have dropped the mark.
pub(crate) fn mark_point() {
    word().fetch_or(POINT, Ordering::SeqCst);
}

pub(crate) fn point() -> Point {
    let c = word().load(Ordering::SeqCst);
    if outside() {
        if c & (ASKED | DISABLED) == ASKED {
            act();
        }
        word().fetch_and(!MOVED, Ordering::Relaxed);
    }
    let was = word().fetch_or(POINT, Ordering::SeqCst);
    Point {
        outer: was & POINT != 0,
    }
}

impl Drop for Point {
    fn drop(&mut self) {
        if self.outer {
            return;
        }
        word().fetch_and(!POINT, Ordering::SeqCst);
        settle();
    }
}

/// The asynchronous cancellation's landing: the signal thread points a stopped thread here, on its own stack.
pub(crate) extern "C" fn __os_cancel_now() -> ! {
    act()
}

// ---- cleanup handlers ----

/// What `pthread_cleanup_push` puts on the thread's stack (`pthread.h`'s `struct __os_cleanup`).
#[repr(C)]
pub struct Cleanup {
    pub(crate) next: usize,
    pub(crate) routine: extern "C" fn(*mut c_void),
    pub(crate) arg: *mut c_void,
}

fn head() -> &'static AtomicUsize {
    &crate::sig::me().cleanup
}

/// # Safety
/// `record` is writable and stays until its `__os_cleanup_pop` (the macros pair them in one block).
#[no_mangle]
pub unsafe extern "C" fn __os_cleanup_push(
    record: *mut Cleanup,
    routine: extern "C" fn(*mut c_void),
    arg: *mut c_void,
) {
    // SAFETY: the caller's.
    unsafe {
        record.write(Cleanup {
            next: head().load(Ordering::Relaxed),
            routine,
            arg,
        });
    }
    head().store(record as usize, Ordering::SeqCst);
}

/// # Safety
/// `record` is the one the matching push was given.
#[no_mangle]
pub unsafe extern "C" fn __os_cleanup_pop(record: *mut Cleanup, execute: c_int) {
    // SAFETY: the caller's.
    let r = unsafe { record.read() };
    head().store(r.next, Ordering::SeqCst);
    if execute != 0 {
        (r.routine)(r.arg);
    }
}

/// Run what the thread pushed and has not popped, the newest first (`pthread_exit`, and so a cancellation).
pub(crate) fn run_cleanups() {
    loop {
        let at = head().load(Ordering::SeqCst) as *const Cleanup;
        if at.is_null() {
            return;
        }
        // SAFETY: a record of the thread's stack, which is still below every frame of the library's.
        let r = unsafe { at.read() };
        head().store(r.next, Ordering::SeqCst);
        (r.routine)(r.arg);
    }
}

// ---- the C interface ----

#[no_mangle]
pub unsafe extern "C" fn pthread_cancel(th: usize) -> c_int {
    let _entry = crate::sig::enter();
    let t = th as *mut Tcb;
    if t.is_null() {
        return ESRCH;
    }
    // SAFETY: a `pthread_t` of a thread that has not been joined.
    let target = unsafe { &*core::ptr::addr_of!((*t).signal) };
    let held = crate::sig::table();
    if target.gone.load(Ordering::SeqCst) == 0 {
        let was = target.cancel.fetch_or(ASKED, Ordering::SeqCst);
        if was & DISABLED == 0 && !core::ptr::eq(target, crate::sig::me()) {
            target.poke.swap(1, Ordering::SeqCst);
            crate::sigsend::kick(target, was & ASYNC != 0);
        }
    }
    drop(held);
    0
}

#[no_mangle]
pub extern "C" fn pthread_testcancel() {
    let _point = point();
}

#[no_mangle]
pub unsafe extern "C" fn pthread_setcancelstate(state: c_int, old: *mut c_int) -> c_int {
    let _entry = crate::sig::enter();
    let was = match state {
        0 => word().fetch_and(!DISABLED, Ordering::SeqCst),
        1 => word().fetch_or(DISABLED, Ordering::SeqCst),
        _ => return EINVAL,
    };
    if !old.is_null() {
        // SAFETY: the caller's.
        unsafe { *old = c_int::from(was & DISABLED != 0) };
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_setcanceltype(ty: c_int, old: *mut c_int) -> c_int {
    let _entry = crate::sig::enter();
    let was = match ty {
        0 => word().fetch_and(!ASYNC, Ordering::SeqCst),
        1 => {
            // (the thread that cancels a spinning one; refused, the cancellation waits for the next call)
            let e = errno::get();
            let _ = crate::sigthread::need(false);
            errno::set(e);
            word().fetch_or(ASYNC, Ordering::SeqCst)
        }
        _ => return EINVAL,
    };
    if !old.is_null() {
        // SAFETY: the caller's.
        unsafe { *old = c_int::from(was & ASYNC != 0) };
    }
    0
}
