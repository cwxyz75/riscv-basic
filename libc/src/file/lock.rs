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
use crate::words::{self, Chain};
use core::ffi::c_int;
use core::marker::PhantomData;
use core::sync::atomic::{compiler_fence, AtomicBool, AtomicUsize, Ordering};
use rt::sys;
use waitcore::giveback::{self, Kind, Said};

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
    kind: u8,
    /// A take: it lifted the holder's mark, which it puts back. An input mark: what the stream's `reading` was before.
    was: bool,
    /// An input mark: the stream's `lifted` before it, which counts for the wait around this one.
    lifted: u32,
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
                pop(rec, tried);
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
            kind: LOCKED,
            was: false,
            lifted: 0,
        }
    }

    unsafe fn push(&mut self, f: *mut File, kind: u8) -> Taken<'_> {
        let me = crate::sig::me();
        self.file = f;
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
    // SAFETY: `rec` lives until it is popped below, or by `leave_holds` as this frame is left.
    unsafe {
        let mut list = super::OPEN.lock();
        // (not the walk of a handler over a walk of this thread's, which is queued already)
        rec.was = !me.walker.linked.load(Ordering::Relaxed);
        if rec.was {
            me.walker
                .next
                .store(list.walkers as usize, Ordering::Relaxed);
            me.walker.linked.store(true, Ordering::Relaxed);
            list.walkers = me;
            WALKS.fetch_add(1, Ordering::SeqCst);
        }
        rec.file = f;
        rec.kind = QUEUED;
        rec.prev = me.holds.load(Ordering::Relaxed);
        me.holds
            .store(core::ptr::addr_of_mut!(rec) as usize, Ordering::Relaxed);
        drop(list);
        crate::testhooks::at_walk_queue(true);
        let r = lock_of(f).lock_unless(|| reading_of(f).load(Ordering::SeqCst));
        pop(core::ptr::addr_of_mut!(rec), false);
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
pub(crate) fn materialize(chain: &Chain) {
    let mut rec = words::holds(chain) as *mut Hold;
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
            (*f).flocked = 0;
            // (a call recorded with no lock may still be under the ones that had it: a `fork` child's)
            if (*f).dead && !recorded(f, &words::healed()) {
                // (still held: an opening that takes the record now writes none of what the lock keeps)
                (*f).dead = false;
                super::retire(f);
            }
        });
    }
}

/// Whether a take with no lock of the calling thread's records `f`.
fn recorded(f: *mut File, chain: &Chain) -> bool {
    let mut rec = words::holds(chain) as *const Hold;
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

/// What the records of this thread's calls say of `f`, and of its walks.
fn surviving(f: *mut File, chain: &Chain) -> Said {
    let mut rec = words::holds(chain) as *const Hold;
    let mut said = Said::default();
    while !rec.is_null() {
        // SAFETY: the records of this thread's calls under way.
        unsafe {
            let kind = match (*rec).kind {
                LOCKED => Kind::Take,
                UNLOCKED => Kind::Unlocked,
                INPUT => Kind::Input,
                _ => Kind::Queued,
            };
            said.record(kind, (*rec).file == f);
            rec = (*rec).prev as *const Hold;
        }
    }
    said
}

/// Whether the calling thread holds `f`'s lock more often than anything left of it says, or `f` is marked as waited on by a wait
/// that nothing left records: (more often, marked).
///
/// # Safety
/// As [`lock_of`].
unsafe fn over(f: *mut File, chain: &Chain) -> (bool, bool) {
    // SAFETY: the caller's; `flocked` and `lifted` are the holder's, which is looked at only if this thread is it.
    unsafe {
        if crate::thread::threaded() && !lock_of(f).mine(crate::thread::my_tid()) {
            return (false, false);
        }
        let marked = reading_of(f).load(Ordering::Relaxed) || (*f).lifted != 0;
        giveback::owed(
            lock_of(f).takes(),
            (*f).flocked,
            marked,
            surviving(f, chain),
            giveback::Fault::None,
        )
    }
}

/// Whether [`mend`] has anything to do.
///
/// # Safety
/// As [`lock_of`].
pub(super) unsafe fn amiss(f: *mut File, chain: &Chain) -> bool {
    // SAFETY: the caller's.
    let (held, marked) = unsafe { over(f, chain) };
    // SAFETY: the caller's.
    held || marked || unsafe { unrecorded(f, chain) }
}

/// Whether `f` was closed under a call that took no lock of it, and nothing records that call any more.
///
/// # Safety
/// As [`lock_of`].
unsafe fn unrecorded(f: *mut File, chain: &Chain) -> bool {
    // SAFETY: the caller's.
    unsafe {
        !crate::thread::threaded()
            && (*f).dead
            && !recorded(f, chain)
            && !lock_of(f).mine(crate::thread::my_tid())
    }
}

/// Give back what `f` is held or marked for that nothing left of this thread says: a take of its lock, or the mark that the holder
/// waits for input. False: there was nothing.
///
/// # Safety
/// As [`lock_of`]; inside an entry, with `OPEN` let go.
pub(super) unsafe fn mend(f: *mut File, chain: &Chain) -> bool {
    // SAFETY: the caller's.
    unsafe {
        let (held, marked) = over(f, chain);
        if marked {
            // (what the call left buffered is written by the next walk)
            (*f).lifted = 0;
            reading_of(f).store(false, Ordering::SeqCst);
        }
        if held {
            release(f);
        }
        let done = unrecorded(f, chain);
        if done {
            (*f).dead = false;
            super::retire(f);
        }
        held || marked || done
    }
}

/// The calling thread is ending: it is queued as a walk no more, whatever its records say (one on a stack of the program's own
/// making is never found gone).
pub(crate) fn leave_queue() {
    if crate::sig::me().walker.linked.load(Ordering::Relaxed) {
        // SAFETY: inside an entry, with `OPEN` let go.
        unsafe { unqueue() };
    }
}

/// The calling thread's walk is queued no more, if the record that said it was has gone.
pub(crate) fn mend_queue(chain: &Chain) {
    let me = crate::sig::me();
    if me.walker.linked.load(Ordering::Relaxed) && !surviving(core::ptr::null_mut(), chain).queued {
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
unsafe fn give_back_around(f: *mut File, chain: &Chain) {
    let mut rec = words::holds(chain) as *mut Hold;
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
unsafe fn pop(rec: *mut Hold, written: bool) {
    let me = crate::sig::me();
    if rec.is_null() {
        return;
    }
    // SAFETY: the record of a call under way, or of one being left, whose frame is still there.
    unsafe {
        // (unlinked first: a handler run by what follows may jump, and finds it gone)
        me.holds.store((*rec).prev, Ordering::Relaxed);
        let f = (*rec).file;
        match (*rec).kind {
            QUEUED if (*rec).was => unqueue(),
            // (the walk around this handler's one is still queued, and may have been woken in vain)
            QUEUED => {
                me.poke.swap(1, Ordering::SeqCst);
            }
            INPUT => end_input((*rec).was, (*rec).lifted, written, f),
            kind => {
                if (*rec).was && (written || (*f).wlen == 0) {
                    mark(f);
                }
                if kind == LOCKED {
                    release(f);
                } else if (*f).dead
                    && !recorded(f, &words::healed())
                    && !lock_of(f).mine(crate::thread::my_tid())
                {
                    (*f).dead = false;
                    super::retire(f);
                }
            }
        }
    }
}

/// In a `fork` child: [`super::fork_child`] for the streams the calls under way hold.
pub(super) fn after_fork_held(old: u64, new: u64, chain: &Chain) {
    let mut rec = words::holds(chain) as *const Hold;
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
pub(crate) fn leave_holds(to: usize, chain: &Chain) {
    let me = crate::sig::me();
    let due = || {
        let rec = words::holds(chain);
        rec != 0 && rec != to
    };
    if !due() {
        return;
    }
    // (no handler runs between the releases: a release never delivers, and at this depth nothing else does)
    me.depth.fetch_add(1, Ordering::Relaxed);
    while due() {
        // SAFETY: the depth is raised.
        unsafe { pop(words::holds(chain) as *mut Hold, false) };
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
                0 => give_back_around(f, &words::healed()),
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
