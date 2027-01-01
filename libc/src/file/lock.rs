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
//! The calls under way are entries in the thread's block (`waitcore::table`), so that a `siglongjmp`, a handler's changed `pc`,
//! `pthread_exit` or `exit` that leaves a call gives up what the call holds ([`leave_holds`]). Three things are recorded: a call's
//! take of a stream, the mark that the holder waits for input, and a walk queued for a busy stream. `flockfile`'s takes are not
//! recorded: they are the program's to give back. A thread that ends passes on every stream it owns ([`release_if_owned`]). An
//! entry that a jump the library cannot see left, and that is found dead by where it stood, releases nothing: the stream stays
//! the thread's until it ends.
//!
//! **The walk and a reader.** `exit` and `fflush(NULL)` wait until a stream is free *or* its holder waits for input. The walk queues a
//! record on a list under `OPEN` and waits on the stream's PI lock (the holder runs at its priority); a holder that marks itself waiting for
//! input and finds walks queued wakes them ([`tell`]). Each side stores, then loads, both `SeqCst`: the walk sees the mark or the holder
//! sees the walk.

use super::File;
use crate::errno;
use crate::thread::StreamLock;
use crate::words;
use core::ffi::c_int;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use rt::sys;
use rt::tls::SignalState;
use waitcore::table::{self, Key};

/// [`Hold::kind`]: a call's take of the stream that holds its lock, one made while the process had one thread (no lock), the holder's mark
/// that it waits for input, and a walk queued for the stream.
const LOCKED: u8 = 0;
const UNLOCKED: u8 = 1;
const INPUT: u8 = 2;
const QUEUED: u8 = 3;

/// A call's own note of what it holds, in its frame: the frame's address names the call, and `id` its entry in the thread's
/// table (0: there was no room, so no exit but the call's own return gives it up).
pub(crate) struct Hold {
    id: u64,
    info: table::Hold,
}

/// How many walks are queued: a holder looks at the list only if one is.
static WALKS: AtomicUsize = AtomicUsize::new(0);

/// The stream, recorded until this goes.
pub(crate) struct Taken<'a> {
    rec: &'a mut Hold,
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        let id = self.rec.id;
        // (the thread's state, found once: this path is run for every call)
        let me = crate::sig::me();
        // (no entry: the call was left, and what it held was given up; a call that returns still has its own)
        let Some(info) = said(me, id, self.rec.info) else {
            return;
        };
        let f = info.file as *mut File;
        // SAFETY: this call's; inside its entry, which was made before the record and ends after this.
        unsafe {
            // (what a handler's call wrote to a stream its thread was reading is written before the wait goes on)
            // (as is what a handler left buffered when a read inside the wait ends and the wait around it goes on)
            let tried = info.was && matches!(info.kind, LOCKED | UNLOCKED | INPUT);
            let info = if tried {
                write_out(f);
                // (looked at again: a second thread made meanwhile has had the lock taken)
                said(me, id, info)
            } else {
                Some(info)
            };
            if let Some(info) = info {
                pop(me, id, info, tried);
            }
        }
    }
}

/// The calling thread's table of holds.
///
/// # Safety
/// As [`words::tables`].
// (the tables are in a cell: the exclusive reference is `words::tables`'s contract)
#[allow(clippy::mut_from_ref)]
unsafe fn holds(me: &SignalState) -> &mut table::Table<table::Hold> {
    // SAFETY: the caller's.
    unsafe { &mut words::tables(me).holds }
}

/// What the entry `id` says, `own` if it was never made. `None`: it is gone.
fn said(me: &SignalState, id: u64, own: table::Hold) -> Option<table::Hold> {
    if id == 0 {
        Some(own)
    } else {
        // SAFETY: inside the call's entry.
        unsafe { holds(me) }.get(id)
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

/// Enter what the call whose frame is at `at` holds. 0: no room.
///
/// # Safety
/// Inside an entry.
unsafe fn enter_hold(me: &SignalState, at: u64, info: table::Hold) -> u64 {
    // (with no stream entered, as for a call that is no handler's, there is nothing to look at)
    // SAFETY: the caller's.
    let mut entries = unsafe { holds(me) };
    if !entries.is_empty() {
        words::prune_for_hold(me, crate::sig::stack_pointer() as u64, at);
        // (the look wrote the table: the reference is had again)
        // SAFETY: as above.
        entries = unsafe { holds(me) };
    }
    let id = words::serial(me);
    if entries.push(id, Key { at, pinned: false }, info) {
        id
    } else {
        0
    }
}

/// Whether a take may be made with no lock: the process has one thread, and there is room to record it, for a thread made later
/// ([`materialize`]).
///
/// # Safety
/// Inside an entry.
unsafe fn lockless() -> bool {
    // SAFETY: the caller's.
    // (the thread's state is looked for only where it is asked of: a threaded program's call takes the lock)
    !crate::thread::threaded() && !unsafe { holds(crate::sig::me()) }.is_full()
}

impl Hold {
    pub(crate) const fn new() -> Hold {
        Hold {
            id: 0,
            info: table::Hold {
                file: 0,
                kind: LOCKED,
                was: false,
                lifted: 0,
            },
        }
    }

    unsafe fn push(&mut self, f: *mut File, kind: u8, was: bool, lifted: u32) -> Taken<'_> {
        self.info = table::Hold {
            file: f as usize,
            kind,
            was,
            lifted,
        };
        // SAFETY: the caller's entry.
        self.id = unsafe {
            enter_hold(
                crate::sig::me(),
                core::ptr::from_mut(self) as u64,
                self.info,
            )
        };
        Taken { rec: self }
    }

    /// A take: a take over the holder's own input wait, by a handler, lifts the mark, the stream not being only waited on while the
    /// call has it.
    ///
    /// # Safety
    /// The caller holds the stream.
    unsafe fn taken(&mut self, f: *mut File, kind: u8) -> Taken<'_> {
        // SAFETY: the caller's.
        unsafe {
            let was = reading_of(f).load(Ordering::Relaxed);
            if was {
                reading_of(f).store(false, Ordering::SeqCst);
            }
            self.push(f, kind, was, 0)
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
            if lockless() {
                if super::closed(f) {
                    return Err(super::EBADF);
                }
                return Ok(self.taken(f, UNLOCKED));
            }
            lock_of(f).lock(true)?;
            if super::closed(f) {
                release(f);
                return Err(super::EBADF);
            }
            Ok(self.taken(f, LOCKED))
        }
    }

    /// [`take`](Self::take) only if it is free now (`EBUSY` if not).
    ///
    /// # Safety
    /// As [`take`](Self::take).
    pub(super) unsafe fn try_take(&mut self, f: *mut File) -> Result<Taken<'_>, c_int> {
        // SAFETY: the caller's.
        unsafe {
            if lockless() {
                return Ok(self.taken(f, UNLOCKED));
            }
            lock_of(f).lock(false)?;
            Ok(self.taken(f, LOCKED))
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
            if lockless() {
                return Ok(Some(self.taken(f, UNLOCKED)));
            }
            match lock_of(f).lock(false) {
                Ok(()) => {}
                Err(crate::thread::EBUSY) => {
                    if passes(f) {
                        return Ok(None);
                    }
                    crate::testhooks::at_walk_queue(false);
                    if !queue_for(f)? {
                        return Ok(None);
                    }
                }
                Err(e) => return Err(e),
            }
            Ok(Some(self.taken(f, LOCKED)))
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
            Some(self.taken(f, UNLOCKED))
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
            let was = reading_of(f).load(Ordering::Relaxed);
            // (a handler's `flockfile` over this wait lifts and restores this wait's mark; the count of one around it is kept)
            let taken = self.push(f, INPUT, was, (*f).lifted);
            (*f).lifted = 0;
            mark(f);
            Some(taken)
        }
    }
}

/// Whether the walk passes `f` as it is: its holder waits for input, and nothing is buffered that would be dropped.
///
/// # Safety
/// As [`lock_of`].
unsafe fn passes(f: *mut File) -> bool {
    // SAFETY: the caller's; the other fields are another thread's to write, and are only looked at.
    unsafe {
        table::walk_passes(
            reading_of(f).load(Ordering::SeqCst),
            core::ptr::read_volatile(core::ptr::addr_of!((*f).wlen)) != 0,
            core::ptr::read_volatile(core::ptr::addr_of!((*f).flags)) & super::F_ERR != 0,
        )
    }
}

/// The holder of `f` waits for input, from now.
#[inline(never)]
unsafe fn mark(f: *mut File) {
    // SAFETY: the caller holds the stream.
    unsafe { reading_of(f).store(true, Ordering::SeqCst) };
    tell();
}

/// Wake the queued walks, if any: each looks at its stream's mark again. A walk's place in the list is its thread's ([`rt::tls::Walker`]),
/// not on the walk's stack, which a jump nobody saw may leave and write over.
fn tell() {
    if WALKS.load(Ordering::SeqCst) == 0 {
        return;
    }
    let list = super::OPEN.lock();
    let mut q = list.walkers;
    while !q.is_null() {
        // SAFETY: a queued thread stays alive until it is unlinked under this lock.
        unsafe {
            let t = &*q;
            let handle = t.handle.load(Ordering::SeqCst);
            // (0 would name this thread: one not yet asked for)
            if handle != 0 {
                t.walker.woken.store(true, Ordering::Relaxed);
                // (the word, then the interrupt: a sleep that has not begun is not begun, one under way ends)
                t.poke.swap(1, Ordering::SeqCst);
                sys::thread_interrupt(handle);
            }
            q = t.walker.next.load(Ordering::Relaxed) as *const rt::tls::SignalState;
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
    let mut rec = Hold::new();
    // SAFETY: inside the walk's entry; `rec` is this frame's.
    unsafe {
        // (not the walk of a handler over a walk of this thread's, which is queued already)
        let entries = holds(crate::sig::me());
        let mut i = 0;
        let mut was = true;
        while let Some((_, _, h)) = entries.entry(i) {
            was &= h.kind != QUEUED;
            i += 1;
        }
        let mut list = super::OPEN.lock();
        if !me.walker.linked.load(Ordering::Relaxed) {
            me.walker
                .next
                .store(list.walkers as usize, Ordering::Relaxed);
            me.walker.linked.store(true, Ordering::Relaxed);
            list.walkers = me;
            WALKS.fetch_add(1, Ordering::SeqCst);
        }
        drop(list);
        let taken = rec.push(f, QUEUED, was, 0);
        crate::testhooks::at_walk_queue(true);
        let r = lock_of(f).lock_unless(|| passes(f));
        drop(taken);
        r
    }
}

/// Take the calling thread off the walks' list, and with it the interrupt a holder may have left pending for it: the next wait, about
/// something else, must not end for it. Nothing is lost with it: a signal is in the pending set, which the look below reads.
///
/// # Safety
/// Inside an entry, with `OPEN` let go.
#[inline(never)]
unsafe fn unqueue() {
    let me = crate::sig::me();
    let mine = core::ptr::from_ref(me);
    let mut list = super::OPEN.lock();
    if list.walkers == mine {
        list.walkers = me.walker.next.load(Ordering::Relaxed) as *const _;
        WALKS.fetch_sub(1, Ordering::SeqCst);
    } else {
        let mut at = list.walkers;
        while !at.is_null() {
            // SAFETY: linked, under the lock.
            let t = unsafe { &*at };
            let next = t.walker.next.load(Ordering::Relaxed) as *const rt::tls::SignalState;
            if next == mine {
                t.walker
                    .next
                    .store(me.walker.next.load(Ordering::Relaxed), Ordering::Relaxed);
                WALKS.fetch_sub(1, Ordering::SeqCst);
                break;
            }
            at = next;
        }
    }
    me.walker.linked.store(false, Ordering::Relaxed);
    drop(list);
    // (no holder reaches it now: `woken` is final)
    if me.walker.woken.swap(false, Ordering::Relaxed) {
        crate::testhooks::at_drain();
        let never = core::sync::atomic::AtomicU32::new(0);
        // (a wait that would sleep takes a pending interrupt; its time, 1 ms after boot, has passed, so it does not sleep. A poll, deadline
        // 0, takes none)
        sys::futex_wait(never.as_ptr(), 0, 1);
        crate::sig::owed();
    }
}

/// In a `fork` child: the list of queued walks is the parent's threads'; only the calling thread's place, if it has one, is the child's.
pub(super) fn after_fork_walkers(list: &mut super::OpenList) {
    let me = crate::sig::me();
    let linked = me.walker.linked.load(Ordering::Relaxed);
    me.walker.next.store(0, Ordering::Relaxed);
    list.walkers = if linked { me } else { core::ptr::null() };
    WALKS.store(usize::from(linked), Ordering::SeqCst);
}

/// The process is about to have a second thread (the caller is its only one): the calls under way, which took no lock, take theirs.
pub(crate) fn materialize() {
    let mut i = 0;
    // SAFETY: inside `pthread_create`'s entry; the records of this thread's calls under way.
    unsafe {
        while let Some((id, _, h)) = holds(crate::sig::me()).entry(i) {
            // (free, `flockfile`'s already, or left by a thread that ended holding it: nobody to wait for)
            if h.kind == UNLOCKED && lock_of(h.file as *mut File).lock(true).is_ok() {
                if let Some(h) = holds(crate::sig::me()).entry_mut(id) {
                    h.kind = LOCKED;
                }
            }
            i += 1;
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
            (*f).flocked = 0;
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
    // SAFETY: inside an entry.
    let entries = unsafe { holds(crate::sig::me()) };
    let mut i = 0;
    while let Some((_, _, h)) = entries.entry(i) {
        if h.file == f as usize && h.kind == UNLOCKED {
            return true;
        }
        i += 1;
    }
    false
}

/// Whether the calling thread owns `f`'s lock.
///
/// # Safety
/// As [`lock_of`].
pub(super) unsafe fn owned(f: *mut File) -> bool {
    // SAFETY: the caller's.
    unsafe { lock_of(f).mine(crate::thread::my_tid()) }
}

/// The calling thread ends: let go of `f`, however often it holds it, with its input mark.
///
/// # Safety
/// As [`lock_of`]; inside an entry, with `OPEN` let go.
pub(super) unsafe fn release_if_owned(f: *mut File) {
    // SAFETY: the caller's; the fields are the holder's.
    unsafe {
        while owned(f) {
            (*f).flocked = 0;
            (*f).lifted = 0;
            reading_of(f).store(false, Ordering::SeqCst);
            release(f);
        }
    }
}

/// The calling thread is ending: it is queued as a walk no more, whatever its entries say.
pub(crate) fn leave_queue() {
    if crate::sig::me().walker.linked.load(Ordering::Relaxed) {
        // SAFETY: inside an entry, with `OPEN` let go.
        unsafe { unqueue() };
    }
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
    // SAFETY: inside `funlockfile`'s entry.
    let entries = unsafe { holds(crate::sig::me()) };
    for i in (0..entries.len()).rev() {
        let Some((id, _, h)) = entries.entry(i) else {
            continue;
        };
        if h.file == f as usize && h.kind == INPUT && h.lifted != 0 {
            if let Some(h) = entries.entry_mut(id) {
                h.lifted -= 1;
                if h.lifted == 0 {
                    h.was = true;
                }
            }
            return;
        }
    }
}

/// Take the entry `id`, which says `h`, off the table, and give up what it holds. A take that lifted the holder's mark puts it back: always if its output was
/// `written` (tried: a write that fails must not keep a walk waiting), else only with none left, so that no walk passes what a call left
/// by a jump had buffered. Then a walk waits for the next call on the stream, though the holder only waits for input: it takes a jump out
/// of a handler that interrupted a stream call, after which POSIX says nothing of the stream.
#[inline(always)]
unsafe fn pop(me: &SignalState, id: u64, h: table::Hold, written: bool) {
    // SAFETY: a stream's record is never freed; the caller holds it.
    unsafe {
        // (taken out first: a handler run by what follows may jump, and finds it gone)
        holds(me).remove(id);
        let f = h.file as *mut File;
        match h.kind {
            QUEUED if h.was => unqueue(),
            // (the walk around this handler's one is still queued, and may have been woken in vain)
            QUEUED => {
                me.poke.swap(1, Ordering::SeqCst);
            }
            INPUT => end_input(h.was, h.lifted, written, f),
            kind => {
                if h.was && (written || (*f).wlen == 0) {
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
    let mut i = 0;
    // SAFETY: inside `fork`; the records of this thread's calls under way, and a stream's record is never freed.
    unsafe {
        while let Some((_, _, h)) = holds(crate::sig::me()).entry(i) {
            lock_of(h.file as *mut File).after_fork(old, new);
            i += 1;
        }
    }
}

/// Let go of the streams held by the entries newer than `to` (0: of all) and not newer than `upto` (`Tables::release`): the calls
/// that a `siglongjmp`, a handler's changed `pc`, `pthread_exit` or `exit` leaves for good. Called from `words::put`,
/// `pthread_exit` and `exit`.
pub(crate) fn leave_holds(to: u64, upto: u64) {
    let me = crate::sig::me();
    // (no handler runs between the releases: a release never delivers, and at this depth nothing else does)
    me.depth.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the depth is raised.
    unsafe {
        while let Some((id, h)) = crate::words::tables(me).release(to, upto, table::Fault::None) {
            pop(crate::sig::me(), id, h, false);
        }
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
            unsafe {
                lift_for_program(f);
                (*f).flocked = (*f).flocked.saturating_add(1);
            }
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
    // SAFETY: the program's stream; `lifted` and `flocked` are the holder's.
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
        // (last: until here a jump out leaves the take the program's)
        if lock_of(f).takes() != 0 {
            (*f).flocked = (*f).flocked.saturating_sub(1);
        }
        release(f);
    }
}
