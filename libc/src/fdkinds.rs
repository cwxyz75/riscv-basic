//! `eventfd`, `timerfd` and `signalfd` (EPL2, OD280): descriptors over a kernel object, waited on as any other is (`poll.rs`).
//!
//! An **eventfd**'s counter is a page of shared memory, so a `fork` child has the same one, and an event says what it is; the
//! protocol between the two is `waitcore::evcount`'s. A **timerfd** is a kernel timer. A **signalfd** is an event that says
//! whether a signal of its mask is pending; whoever changes the signal table publishes it (`sig.rs`), and a `fork` child takes an
//! event of its own, as what is pending is each process's.
//!
//! **`EPOLLET`** (EPL3). An eventfd's write asserts READABLE and a read WRITABLE, and no other (`evcount::raises`). A signalfd's
//! event is asserted by each signal of its mask that becomes pending, not only the first (`waitcore::sigfd`). A timerfd needs
//! nothing: the kernel's timer asserts at each expiry, and a periodic one does not fire again until it is read, as Linux's.
//!
//! **Locks.** No lock of its own. The signalfds to publish to are in the signal table, under its lock (`sig.rs`): that orders each
//! publication with the change it tells of. A change costs a look per signalfd, and a system call only where a signal of its
//! mask becomes pending or the last one is taken.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::sync::Mutex;
use rt::abi::signals as sg;
use rt::sys;
use waitcore::bindset::Watch;
use waitcore::{evcount, sigfd};

use crate::descflags::{Shared, NONBLOCK};
use crate::errno;
use crate::poll::{Look, Watchers};
use crate::sig::Wait;
use sockshim::{POLLIN, POLLOUT};

const EINTR: c_int = 4;
const EBADF: c_int = 9;
const EAGAIN: c_int = 11;
const ENOMEM: c_int = 12;
const EINVAL: c_int = 22;

const O_RDWR: c_int = 2;
const O_NONBLOCK: c_int = 0o4000;
const O_CLOEXEC: c_int = 0o2000000;

const EFD_SEMAPHORE: c_int = 1;
const TFD_TIMER_ABSTIME: c_int = 1;
const TFD_TIMER_CANCEL_ON_SET: c_int = 2;
const ECANCELED: c_int = 125;

const CLOCK_REALTIME: c_int = 0;
const CLOCK_MONOTONIC: c_int = 1;
const CLOCK_BOOTTIME: c_int = 7;

/// The bits of an eventfd's or a signalfd's event.
const READABLE: u32 = 1 << 24;
const WRITABLE: u32 = 1 << 25;
/// An eventfd's pulse (`evcount`): a take made room for a writer that waits.
const DRAINED: u32 = 1 << 26;

const PAGE: usize = 4096;
const NS: u64 = 1_000_000_000;

fn fail(e: c_int) -> isize {
    errno::set(e);
    -1
}

/// The shared page of an eventfd.
#[repr(C)]
struct Page {
    value: AtomicU64,
    stuck: AtomicU64,
}

pub struct EventCount {
    page: *mut Page,
    event: u64,
    semaphore: bool,
}

// SAFETY: the page holds atomics only, and the mapping lives until the last reference to this object goes.
unsafe impl Send for EventCount {}
// SAFETY: as above.
unsafe impl Sync for EventCount {}

impl EventCount {
    fn page(&self) -> &Page {
        // SAFETY: mapped when this object was made and unmapped only by its `Drop`.
        unsafe { &*self.page }
    }
}

impl evcount::Counter for EventCount {
    fn load(&self) -> u64 {
        self.page().value.load(Ordering::SeqCst)
    }
    fn cas(&self, old: u64, new: u64) -> bool {
        self.page()
            .value
            .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
    fn publish(&self, readable: bool, writable: bool, wake: evcount::Wake) {
        let now = sys::object_signals(self.event).a1 as u32;
        let up = (now & READABLE != 0, now & WRITABLE != 0);
        let raise = evcount::raises((readable, writable), up, wake);
        let set = if raise.0 { READABLE } else { 0 } | if raise.1 { WRITABLE } else { 0 };
        let clear = if readable { 0 } else { READABLE } | if writable { 0 } else { WRITABLE };
        sys::object_signal(self.event, clear, set);
    }
    fn stuck_add(&self) {
        self.page().stuck.fetch_add(1, Ordering::SeqCst);
    }
    fn stuck_sub(&self) {
        self.page().stuck.fetch_sub(1, Ordering::SeqCst);
    }
    fn stuck(&self) -> u64 {
        self.page().stuck.load(Ordering::SeqCst)
    }
    fn pulse(&self) {
        sys::object_signal(self.event, DRAINED, 0);
        sys::object_signal(self.event, 0, DRAINED);
    }
}

impl Drop for EventCount {
    fn drop(&mut self) {
        sys::handle_close(self.event);
        crate::compat::munmap(self.page as *mut c_void, PAGE);
    }
}

pub struct SignalSet {
    /// This process's event (a `fork` child is given another); 0: there was no room for one.
    event: AtomicU64,
    mask: AtomicU64,
    /// When the mask was last changed, in the count of signals sent to threads: what is pending under the new one is told again from then (0: never).
    since: AtomicU64,
    /// The signals of the mask that were pending when the event was last told.
    told: AtomicU64,
}

impl SignalSet {
    /// Say on the event whether a signal of the mask is in `pending` (the signal table's lock is held).
    pub fn publish(&self, pending: u64) {
        let now = pending & self.mask.load(Ordering::SeqCst);
        if let Some(readable) = sigfd::publication(self.told.swap(now, Ordering::SeqCst), now) {
            let set = if readable { READABLE } else { 0 };
            sys::object_signal(self.event.load(Ordering::Acquire), READABLE, set);
        }
    }

    /// In a `fork` child (the signal table's lock is held). One that cannot have an event keeps none, and is never ready.
    pub fn renew(&self) {
        let e = sys::event_create();
        let new = if e.status == 0 { e.a1 as u64 } else { 0 };
        sys::handle_close(self.event.swap(new, Ordering::AcqRel));
        self.told.store(0, Ordering::SeqCst);
    }
}

impl Drop for SignalSet {
    fn drop(&mut self) {
        sys::handle_close(*self.event.get_mut());
    }
}

/// A description as a started program is told of it ([`Special::view`]).
pub(crate) enum View {
    Event {
        event: u64,
        /// The address of the counter's page (what `compat::mapping_vmo_dup` finds the VMO by).
        page: usize,
        semaphore: bool,
    },
    Timer {
        timer: u64,
        clock: c_int,
    },
    Signal {
        mask: u64,
    },
    Pid {
        /// 0: the process was over, and its handle gone, when the pidfd was made.
        handle: u64,
        pid: c_int,
        koid: u64,
    },
}

/// A pidfd (DSC5): a duplicate of a child's process handle, and the pid and koid `waitid(P_PIDFD)` and `pidfd_send_signal` find the child by.
pub struct PidFd {
    /// The process under the PID when last looked ([`PidFd::process`]).
    handle: AtomicU64,
    /// The handles of the processes it had before (an `exec`'s): closed with the descriptor, as a wait may be bound to one.
    retired: Mutex<Vec<u64>>,
    pid: c_int,
    /// Names the PID whatever `exec`s it makes.
    koid: u64,
}

impl PidFd {
    /// The process that has the PID: the handle held, or, once that process has ended, the one that took its place by `exec` (SGN9; the
    /// server ends the old one only when the PID is the new one's). 0: the descriptor was made with none, the PID being over.
    fn process(&self) -> u64 {
        let ended = |h: u64| sys::object_signals(h).a1 as u32 & sg::TERMINATED != 0;
        let h = self.handle.load(Ordering::SeqCst);
        let pidd = crate::pids::conn();
        // (a descriptor from another program over a socket has no PID to ask by)
        if h == 0 || self.pid == 0 || pidd == 0 || !ended(h) {
            return h;
        }
        // (the one the server names may have been replaced in turn: asked again while it names another that is over)
        let mut last = sys::koids(h).a1;
        let new = loop {
            let Ok((new, koid)) = rt::pid::pidfd_named(pidd, self.pid as u32) else {
                return h;
            };
            let named = sys::koids(new).a1;
            if koid != self.koid || named == last {
                sys::handle_close(new);
                return h;
            }
            if !ended(new) {
                break new;
            }
            sys::handle_close(new);
            last = named;
        };
        let mut retired = self.retired.lock();
        let kept = retired.try_reserve(1).is_ok();
        if !kept
            || self
                .handle
                .compare_exchange(h, new, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            sys::handle_close(new);
            return self.handle.load(Ordering::SeqCst);
        }
        retired.push(h);
        new
    }
}

pub enum Kind {
    Event(EventCount),
    Timer(u64),
    Signal(Arc<SignalSet>),
    Pid(PidFd),
}

/// An open description of one of the three.
pub struct Special {
    uid: u64,
    /// `O_NONBLOCK`, shared by every process that holds the description (DSC3).
    flags: Shared,
    kind: Kind,
    /// The clock a timerfd was made on (`timerfd_create`'s; 0 for the others): what a started program is told, DSC2.
    clock: c_int,
    watchers: Mutex<Watchers>,
}

impl Drop for Special {
    fn drop(&mut self) {
        // (an eventfd's own `Drop`, and a signal set's, close what they hold)
        match &self.kind {
            Kind::Event(_) => {}
            Kind::Timer(h) => {
                sys::handle_close(*h);
            }
            Kind::Signal(s) => crate::sig::unwatch_signals(s),
            Kind::Pid(p) => {
                let h = p.handle.load(Ordering::SeqCst);
                for &h in p.retired.lock().iter().chain([&h]) {
                    if h != 0 {
                        sys::handle_close(h);
                    }
                }
            }
        }
    }
}

impl Special {
    fn new(kind: Kind, nonblock: bool) -> Arc<Special> {
        Self::with_clock(kind, nonblock, 0)
    }

    fn with_clock(kind: Kind, nonblock: bool, clock: c_int) -> Arc<Special> {
        Arc::new(Special {
            uid: crate::poll::next_uid(),
            flags: Shared::new(if nonblock { NONBLOCK } else { 0 }),
            kind,
            clock,
            watchers: Mutex::new(Watchers::new()),
        })
    }

    /// `O_NONBLOCK`.
    pub(crate) fn nonblock(&self) -> bool {
        self.flags.get(NONBLOCK)
    }

    /// Make the flags the description event's, before another process is given the description (a `fork`, a start), and tell the sets that watch it.
    pub(crate) fn share(&self) -> Result<(), c_int> {
        self.flags.share(|| {
            let sets = self.watchers.lock().list();
            crate::poll::tell(sets, self.uid, false);
        })
    }

    /// The description event, if shared (what a started program is given).
    pub(crate) fn event(&self) -> Option<u64> {
        self.flags.event()
    }

    /// Take the event a bundle gave, as the description's flags.
    pub(crate) fn take_event(&self, ev: u64, others: &[u64]) -> bool {
        self.flags.take_event(ev, others)
    }

    /// What a started program is told of this description (DSC2): the handles it holds (not duplicated here) and what else the kind needs.
    pub(crate) fn view(&self) -> View {
        match &self.kind {
            Kind::Event(c) => View::Event {
                event: c.event,
                page: c.page as usize,
                semaphore: c.semaphore,
            },
            Kind::Timer(h) => View::Timer {
                timer: *h,
                clock: self.clock,
            },
            Kind::Signal(s) => View::Signal {
                mask: s.mask.load(Ordering::SeqCst),
            },
            Kind::Pid(p) => View::Pid {
                handle: p.process(),
                pid: p.pid,
                koid: p.koid,
            },
        }
    }

    pub fn uid(&self) -> u64 {
        self.uid
    }

    pub fn watch(&self, set: &Weak<crate::poll::Set>) {
        self.watchers.lock().add(set);
    }

    /// The signals a signalfd reads and when that was last changed ([`SignalSet`]); `None` for anything else.
    pub(crate) fn signal_mask(&self) -> Option<(u64, u64)> {
        match &self.kind {
            Kind::Signal(s) => Some((
                s.mask.load(Ordering::SeqCst),
                s.since.load(Ordering::SeqCst),
            )),
            _ => None,
        }
    }

    /// What `poll` and epoll are told of it, asked for `want`.
    pub fn look(&self, want: i16) -> Look {
        let mut watch = Vec::new();
        let now = match &self.kind {
            Kind::Event(c) => {
                let (r, w) = evcount::levels(evcount::Counter::load(c));
                let signals = sys::object_signals(c.event).a1 as u32;
                if (signals & READABLE != 0, signals & WRITABLE != 0) != (r, w) {
                    evcount::sync(c);
                }
                let mask = if want & POLLIN != 0 { READABLE } else { 0 }
                    | if want & POLLOUT != 0 { WRITABLE } else { 0 };
                if mask != 0 {
                    watch.push(Watch {
                        object: c.event,
                        mask,
                        edge: false,
                    });
                }
                (if r { POLLIN } else { 0 }) | (if w { POLLOUT } else { 0 })
            }
            Kind::Timer(h) => {
                if want & POLLIN != 0 {
                    watch.push(Watch {
                        object: *h,
                        mask: sg::SIGNALED,
                        edge: false,
                    });
                }
                if sys::object_signals(*h).a1 as u32 & sg::SIGNALED != 0 {
                    POLLIN
                } else {
                    0
                }
            }
            Kind::Signal(s) => {
                let event = s.event.load(Ordering::Acquire);
                if want & POLLIN != 0 && event != 0 {
                    watch.push(Watch {
                        object: event,
                        mask: READABLE,
                        edge: false,
                    });
                }
                if crate::sig::pending() & s.mask.load(Ordering::SeqCst) != 0 {
                    POLLIN
                } else {
                    0
                }
            }
            Kind::Pid(p) => {
                // (`sockshim`'s table: TERMINATED is POLLIN. One that was over when it was made has no handle and is always ready)
                let h = p.process();
                if h == 0 {
                    POLLIN
                } else {
                    let mask = sockshim::signals_to_watch(
                        sockshim::Kind::Process,
                        want,
                        sockshim::Local::default(),
                        0,
                    );
                    if mask != 0 {
                        watch.push(Watch {
                            object: h,
                            mask,
                            edge: false,
                        });
                    }
                    sockshim::events(
                        sockshim::Kind::Process,
                        sys::object_signals(h).a1 as u32,
                        sockshim::Local::default(),
                    )
                }
            }
        };
        Look {
            now,
            always: 0,
            watch,
            marks: None,
        }
    }

    pub fn fcntl(&self, cmd: c_int, arg: c_int) -> c_int {
        match cmd {
            3 => O_RDWR | if self.nonblock() { O_NONBLOCK } else { 0 },
            4 => {
                self.flags.set(NONBLOCK, arg & O_NONBLOCK != 0);
                0
            }
            1 | 2 => 0, // F_GETFD / F_SETFD
            _ => fail(EINVAL) as c_int,
        }
    }

    /// Sleep until `object` has one of `mask`; `Err(errno)`.
    fn sleep(object: u64, mask: u32) -> Result<(), c_int> {
        Self::slept(crate::sig::wait_any(&[(object, mask)], u64::MAX, true))
    }

    fn slept(w: Wait) -> Result<(), c_int> {
        match w {
            Wait::Interrupted => Err(EINTR),
            Wait::NoRoom => Err(ENOMEM),
            _ => Ok(()),
        }
    }

    /// `read`.
    ///
    /// # Safety
    /// `out` is writable for `n` bytes.
    pub unsafe fn read(&self, out: *mut u8, n: usize) -> isize {
        self.read_with(out, n, false)
    }

    /// [`Special::read`]; with `dontwait`, `EAGAIN` where it would sleep.
    ///
    /// # Safety
    /// As `read`.
    pub(crate) unsafe fn read_with(&self, out: *mut u8, n: usize, dontwait: bool) -> isize {
        if let Kind::Signal(s) = &self.kind {
            return read_signals(s, out, n, &self.flags, dontwait);
        }
        if n < 8 {
            return fail(EINVAL);
        }
        loop {
            let got = match &self.kind {
                Kind::Event(c) => evcount::take(c, c.semaphore),
                Kind::Timer(h) => {
                    let r = sys::timer_take(*h);
                    // (`TFD_TIMER_CANCEL_ON_SET`: the clock stepped since this setting last said; told once, to whoever reads next)
                    if r.a2 != 0 {
                        return fail(ECANCELED);
                    }
                    Some(r.a1 as u64).filter(|&k| k != 0)
                }
                Kind::Signal(_) => return fail(EBADF),
                Kind::Pid(_) => return fail(EINVAL), // (a pidfd is not read: Linux's answer)
            };
            if let Some(v) = got {
                // SAFETY: the caller's contract: 8 bytes of `out`, at any alignment.
                unsafe { (out as *mut u64).write_unaligned(v) };
                return 8;
            }
            let wait = match &self.kind {
                Kind::Event(c) => {
                    // (a level left up by a change that is being published would end the sleep at once)
                    evcount::sync(c);
                    (c.event, READABLE)
                }
                Kind::Timer(h) => (*h, sg::SIGNALED),
                Kind::Signal(_) | Kind::Pid(_) => return fail(EBADF),
            };
            if dontwait || self.nonblock() {
                return fail(EAGAIN);
            }
            if let Err(e) = Self::sleep(wait.0, wait.1) {
                return fail(e);
            }
        }
    }

    /// Sleep until a `read` that does not wait may have something to take.
    pub(crate) fn wait_readable(&self) -> Result<(), c_int> {
        match &self.kind {
            Kind::Event(c) => {
                evcount::sync(c);
                Self::sleep(c.event, READABLE)
            }
            Kind::Timer(h) => Self::sleep(*h, sg::SIGNALED),
            Kind::Signal(s) => signals_wait(s),
            Kind::Pid(_) => Err(EINVAL),
        }
    }

    /// `write`: an eventfd's alone.
    pub fn write(&self, data: &[u8]) -> isize {
        self.write_with(data, false)
    }

    /// [`Special::write`]; with `dontwait`, `EAGAIN` where it would sleep.
    pub(crate) fn write_with(&self, data: &[u8], dontwait: bool) -> isize {
        let Kind::Event(c) = &self.kind else {
            return fail(EINVAL);
        };
        let Some(Ok(bytes)) = data.get(..8).map(<[u8; 8]>::try_from) else {
            return fail(EINVAL);
        };
        let v = u64::from_ne_bytes(bytes);
        if v > evcount::MAX {
            return fail(EINVAL);
        }
        if evcount::add(c, v) {
            return 8;
        }
        if dontwait || self.nonblock() {
            return fail(EAGAIN);
        }
        // the pulses from before the next try
        let wait = match crate::poll::EdgeWait::new(c.event, DRAINED) {
            Ok(w) => w,
            Err(e) => return fail(e),
        };
        let mut counted = crate::poll::forks();
        let r = evcount::add_waiting(c, v, || {
            let r = wait.next();
            count_the_child(c, &mut counted);
            r
        });
        match r {
            Ok(()) => 8,
            Err(e) => fail(e),
        }
    }
}

/// The count of stuck writers is in memory a `fork` child shares, and a handler run in a writer's wait may fork: the child's writer goes
/// on waiting, and gives its count back as the parent's does, so it is counted again. `counted`: [`crate::poll::forks`] when this process
/// last counted the writer.
fn count_the_child(c: &impl evcount::Counter, counted: &mut u64) {
    let now = crate::poll::forks();
    if now != *counted {
        evcount::Counter::stuck_add(c);
        *counted = now;
    }
}

/// A `stdio` write's wait for room in an eventfd: `evcount::add_waiting`'s, held apart so that the write is tried between the sleeps.
pub(crate) struct Room {
    s: Arc<Special>,
    wait: crate::poll::EdgeWait,
    counted: core::cell::Cell<u64>,
}

impl Room {
    pub(crate) fn new(s: &Arc<Special>) -> Result<Room, c_int> {
        let Kind::Event(c) = &s.kind else {
            return Err(EINVAL);
        };
        let wait = crate::poll::EdgeWait::new(c.event, DRAINED)?;
        // (counted before the next try: a read that makes room after it pulses)
        evcount::Counter::stuck_add(c);
        Ok(Room {
            s: s.clone(),
            wait,
            counted: core::cell::Cell::new(crate::poll::forks()),
        })
    }

    /// Whether this waits on `s`: a `dup2` run by a handler may have put another on the descriptor.
    pub(crate) fn waits_on(&self, s: &Arc<Special>) -> bool {
        Arc::ptr_eq(&self.s, s)
    }

    pub(crate) fn next(&self) -> Result<(), c_int> {
        let r = self.wait.next();
        if let Kind::Event(c) = &self.s.kind {
            let mut counted = self.counted.get();
            count_the_child(c, &mut counted);
            self.counted.set(counted);
        }
        r
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        if let Kind::Event(c) = &self.s.kind {
            evcount::Counter::stuck_sub(c);
        }
    }
}

/// `struct signalfd_siginfo`.
// (aligned as the header's, whose later fields are `uint64_t`)
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(crate) struct Siginfo {
    pub(crate) signo: u32,
    pub(crate) errno: i32,
    pub(crate) code: i32,
    pub(crate) pid: u32,
    pub(crate) uid: u32,
    pub(crate) fd: i32,
    pub(crate) tid: u32,
    pub(crate) band: u32,
    pub(crate) overrun: u32,
    pub(crate) trapno: u32,
    pub(crate) status: i32,
    pub(crate) rest: [u8; 84],
}

const SIGINFO_BYTES: usize = core::mem::size_of::<Siginfo>();
const _: () = assert!(SIGINFO_BYTES == 128);

/// # Safety
/// `out` is writable for `n` bytes.
unsafe fn read_signals(
    s: &SignalSet,
    out: *mut u8,
    n: usize,
    flags: &Shared,
    dontwait: bool,
) -> isize {
    let room = n / SIGINFO_BYTES;
    if room == 0 {
        return fail(EINVAL);
    }
    loop {
        let mut done = 0;
        while done < room {
            let Some((signo, from)) = crate::sig::take_pending(s.mask.load(Ordering::SeqCst))
            else {
                break;
            };
            let info = Siginfo {
                signo: signo as u32,
                errno: 0,
                code: from.code,
                pid: from.pid,
                uid: if from.pid != 0 {
                    crate::compat::getuid()
                } else {
                    0
                },
                fd: 0,
                tid: 0,
                band: 0,
                overrun: from.timer.map_or(0, |t| t.overrun as u32),
                trapno: 0,
                status: i32::from(from.status),
                rest: {
                    // (`ssi_int` and `ssi_ptr`: `sigqueue`'s value, or a timer's)
                    let value = if signo == 17 { 0 } else { from.value };
                    let mut rest = [0; 84];
                    rest[..4].copy_from_slice(&(value as u32).to_le_bytes());
                    rest[4..12].copy_from_slice(&value.to_le_bytes());
                    rest
                },
            };
            // SAFETY: the caller's contract: `done < room` records fit in `out`, at any alignment.
            unsafe { (out as *mut Siginfo).add(done).write_unaligned(info) };
            done += 1;
        }
        if done > 0 {
            return (done * SIGINFO_BYTES) as isize;
        }
        if dontwait || flags.get(NONBLOCK) {
            return fail(EAGAIN);
        }
        if let Err(e) = signals_wait(s) {
            return fail(e);
        }
    }
}

/// Sleep until a signal of the set may be pending.
fn signals_wait(s: &SignalSet) -> Result<(), c_int> {
    let event = s.event.load(Ordering::Acquire);
    if event == 0 {
        return Err(ENOMEM); // (no room for one in this `fork` child)
    }
    // (registered while it sleeps: a change of the set's mask by another thread wakes it)
    let set = s as *const SignalSet as usize;
    if !crate::sigsend::reading(set, true) {
        return Err(ENOMEM);
    }
    let slept = Special::slept(crate::sig::wait_signalfd(&[(event, READABLE)], &s.mask));
    crate::sigsend::reading(set, false);
    slept
}

fn install(f: Arc<Special>, flags: c_int) -> c_int {
    crate::fd::install_cx(crate::fd::Entry::Special(f), flags & O_CLOEXEC != 0)
        .unwrap_or_else(|e| fail(e) as c_int)
}

fn special(fd: c_int) -> Result<Arc<Special>, c_int> {
    match crate::fd::lookup(fd) {
        Some(crate::fd::Entry::Special(f)) => Ok(f),
        Some(_) => Err(EINVAL),
        None => Err(EBADF),
    }
}

// ---- what a started program is given (DSC2) ----

/// An eventfd made from the handles of the one a starter held: its `event` and the VMO of its counter page. On an error the handles are the caller's.
pub(crate) fn from_event(
    event: u64,
    vmo: u64,
    semaphore: bool,
    nonblock: bool,
) -> Result<Arc<Special>, c_int> {
    let page = crate::compat::map_shared_vmo(vmo, PAGE)?;
    let c = EventCount {
        page: page as *mut Page,
        event,
        semaphore,
    };
    // (the levels the starter last published are the event's; this says them again from the counter, which is the truth)
    evcount::sync(&c);
    Ok(Special::new(Kind::Event(c), nonblock))
}

/// A timerfd made from the timer the starter held and the clock it was made on.
pub(crate) fn from_timer(timer: u64, clock: c_int, nonblock: bool) -> Arc<Special> {
    Special::with_clock(Kind::Timer(timer), nonblock, clock)
}

/// A signalfd of its own over `mask`: what is pending in this process is what it reads (the starter's signals are the starter's).
pub(crate) fn from_signal(mask: u64, nonblock: bool) -> Result<Arc<Special>, c_int> {
    let e = sys::event_create();
    if e.status != 0 {
        return Err(ENOMEM);
    }
    let set = Arc::new(SignalSet {
        event: AtomicU64::new(e.a1 as u64),
        mask: AtomicU64::new(mask),
        since: AtomicU64::new(0),
        told: AtomicU64::new(0),
    });
    crate::sig::watch_signals(set.clone());
    Ok(Special::new(Kind::Signal(set), nonblock))
}

// ---- eventfd ----

#[no_mangle]
pub extern "C" fn eventfd(initval: u32, flags: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if flags & !(EFD_SEMAPHORE | O_NONBLOCK | O_CLOEXEC) != 0 {
        return fail(EINVAL) as c_int;
    }
    // (private and anonymous would be the process's own: this page is shared with `fork` children)
    let page = crate::compat::mmap(core::ptr::null_mut(), PAGE, 3, 0x21, -1, 0);
    if page as usize == usize::MAX {
        return fail(ENOMEM) as c_int;
    }
    let e = sys::event_create();
    if e.status != 0 {
        crate::compat::munmap(page, PAGE);
        return fail(ENOMEM) as c_int;
    }
    let c = EventCount {
        page: page as *mut Page,
        event: e.a1 as u64,
        semaphore: flags & EFD_SEMAPHORE != 0,
    };
    c.page().value.store(u64::from(initval), Ordering::SeqCst);
    evcount::sync(&c);
    install(Special::new(Kind::Event(c), flags & O_NONBLOCK != 0), flags)
}

#[no_mangle]
pub unsafe extern "C" fn eventfd_read(fd: c_int, value: *mut u64) -> c_int {
    let _entry = crate::sig::enter();
    if crate::fd::read(fd, value as *mut c_void, 8) == 8 {
        0
    } else {
        -1
    }
}

#[no_mangle]
pub extern "C" fn eventfd_write(fd: c_int, value: u64) -> c_int {
    let _entry = crate::sig::enter();
    // SAFETY: 8 bytes of a local.
    let n = unsafe { crate::fd::write(fd, core::ptr::addr_of!(value) as *const c_void, 8) };
    if n == 8 {
        0
    } else {
        -1
    }
}

// ---- timerfd ----

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timespec {
    pub(crate) sec: i64,
    pub(crate) nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Itimerspec {
    pub(crate) interval: Timespec,
    pub(crate) value: Timespec,
}

fn ns_of(t: Timespec) -> Option<u64> {
    if t.sec < 0 || t.nsec < 0 || t.nsec >= NS as i64 {
        return None;
    }
    // (more than the clock can say is never: one short of it)
    Some(
        (t.sec as u64)
            .saturating_mul(NS)
            .saturating_add(t.nsec as u64)
            .min(u64::MAX - 1),
    )
}

fn timespec(ns: u64) -> Timespec {
    Timespec {
        sec: (ns / NS) as i64,
        nsec: (ns % NS) as i64,
    }
}

fn timer_of(fd: c_int) -> Result<(Arc<Special>, u64), c_int> {
    let f = special(fd)?;
    match f.kind {
        Kind::Timer(h) => Ok((f, h)),
        _ => Err(EINVAL),
    }
}

/// What is left of the timer and its period.
fn setting(h: u64) -> Itimerspec {
    let mut s = Itimerspec {
        interval: timespec(0),
        value: timespec(0),
    };
    if let Ok(i) = sys::timer_record(h) {
        if i.armed != 0 {
            // (a timer armed on the clock object shows its wall deadline)
            let now = if i.clock == rt::abi::timer::CLOCK_WALL {
                crate::wallclock::real_ns()
            } else {
                sys::clock_ns()
            };
            let left = if i.deadline > now {
                i.deadline - now
            } else if i.period != 0 {
                // (the next of the grid the first uncounted expiry is on)
                i.period - (now - i.deadline) % i.period
            } else {
                1
            };
            s.value = timespec(left);
            s.interval = timespec(i.period);
        }
    }
    s
}

#[no_mangle]
pub extern "C" fn timerfd_create(clockid: c_int, flags: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if !matches!(clockid, CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME)
        || flags & !(O_NONBLOCK | O_CLOEXEC) != 0
    {
        return fail(EINVAL) as c_int;
    }
    let t = sys::timer_create();
    if t.status != 0 {
        return fail(ENOMEM) as c_int;
    }
    install(
        Special::with_clock(Kind::Timer(t.a1 as u64), flags & O_NONBLOCK != 0, clockid),
        flags,
    )
}

#[no_mangle]
pub unsafe extern "C" fn timerfd_settime(
    fd: c_int,
    flags: c_int,
    value: *const Itimerspec,
    old: *mut Itimerspec,
) -> c_int {
    let _entry = crate::sig::enter();
    if flags & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) != 0 {
        return fail(EINVAL) as c_int;
    }
    let (f, h) = match timer_of(fd) {
        Ok(x) => x,
        Err(e) => return fail(e) as c_int,
    };
    // SAFETY: the caller's `itimerspec`.
    let new = unsafe { *value };
    let (Some(value_ns), Some(period)) = (ns_of(new.value), ns_of(new.interval)) else {
        return fail(EINVAL) as c_int;
    };
    let was = setting(h);
    // (an absolute time on the wall clock is armed on the clock object, which the kernel turns at each step; `TFD_TIMER_CANCEL_ON_SET`, which is for
    // such a time alone, has the step told to the next reader, as Linux. A program with no clock object has the monotonic clock for its wall clock)
    let clock = crate::wallclock::clock();
    let r = if value_ns == 0 {
        sys::timer_cancel(h)
    } else if f.clock == CLOCK_REALTIME && flags & TFD_TIMER_ABSTIME != 0 && clock != 0 {
        let cancel = if flags & TFD_TIMER_CANCEL_ON_SET != 0 {
            rt::abi::timer::CANCEL_ON_SET
        } else {
            0
        };
        sys::timer_set_wall(
            h,
            clock,
            value_ns,
            period,
            rt::abi::timer::SLACK_KEEP,
            cancel,
        )
    } else {
        let deadline = if flags & TFD_TIMER_ABSTIME != 0 && f.clock == CLOCK_REALTIME {
            crate::wallclock::params().mono_of(value_ns).max(1)
        } else if flags & TFD_TIMER_ABSTIME != 0 {
            value_ns
        } else {
            sys::clock_ns().saturating_add(value_ns).min(u64::MAX - 1)
        };
        sys::timer_set(h, deadline, period, rt::abi::timer::SLACK_KEEP)
    };
    if r.status != 0 {
        return fail(ENOMEM) as c_int;
    }
    // (set again with the flag before anyone read the step: the new setting is armed and the call says so, with nothing written to `old`, as Linux)
    if value_ns != 0
        && f.clock == CLOCK_REALTIME
        && r.a2 == 1
        && flags & TFD_TIMER_CANCEL_ON_SET != 0
    {
        return fail(ECANCELED) as c_int;
    }
    if !old.is_null() {
        // SAFETY: the caller's `itimerspec`.
        unsafe { *old = was };
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn timerfd_gettime(fd: c_int, value: *mut Itimerspec) -> c_int {
    let _entry = crate::sig::enter();
    let (_f, h) = match timer_of(fd) {
        Ok(x) => x,
        Err(e) => return fail(e) as c_int,
    };
    // SAFETY: the caller's `itimerspec`.
    unsafe { *value = setting(h) };
    0
}

// ---- signalfd ----

#[no_mangle]
pub unsafe extern "C" fn signalfd(fd: c_int, mask: *const u64, flags: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
        return fail(EINVAL) as c_int;
    }
    // SAFETY: the caller's `sigset_t`. (`SIGKILL` and `SIGSTOP` are never read here.)
    let mask =
        unsafe { *mask } & !(1 << (crate::sig::SIGKILL - 1) | 1 << (crate::sig::SIGSTOP - 1));
    if fd != -1 {
        let f = match special(fd) {
            Ok(f) => f,
            Err(e) => return fail(e) as c_int,
        };
        let Kind::Signal(s) = &f.kind else {
            return fail(EINVAL) as c_int;
        };
        s.mask.store(mask, Ordering::SeqCst);
        // (a new mask tells of what is pending in it again, as Linux wakes the descriptor)
        s.told.store(0, Ordering::SeqCst);
        s.since.store(crate::sig::sent_now(), Ordering::SeqCst);
        crate::sig::publish_signals(s);
        // (a signal sent to one thread alone is on no event: the sets that hold this look at it again)
        let sets = f.watchers.lock().list();
        crate::poll::tell(sets, f.uid, true);
        return fd;
    }
    match from_signal(mask, flags & O_NONBLOCK != 0) {
        Ok(f) => install(f, flags),
        Err(e) => fail(e) as c_int,
    }
}

// ---- pidfd (DSC5) ----

const PIDFD_NONBLOCK: c_int = O_NONBLOCK;

/// A pidfd made from the handle a starter held (`handle` 0: the process was over), as a started program is told of it.
pub(crate) fn from_pid(handle: u64, pid: c_int, koid: u64, nonblock: bool) -> Arc<Special> {
    let p = PidFd {
        handle: AtomicU64::new(handle),
        retired: Mutex::new(Vec::new()),
        pid,
        koid,
    };
    Special::new(Kind::Pid(p), nonblock)
}

/// What `waitid(P_PIDFD)` needs of the descriptor `fd`: `EBADF` if it is not open, `EINVAL` if it is not a pidfd.
pub(crate) struct PidView {
    pub pid: c_int,
    pub koid: u64,
    pub nonblock: bool,
}

pub(crate) fn pidfd_of(fd: c_int) -> Result<PidView, c_int> {
    // (Linux answers `EBADF` for any descriptor that is not a pidfd)
    let Ok(f) = special(fd) else {
        return Err(EBADF);
    };
    match &f.kind {
        Kind::Pid(p) => Ok(PidView {
            pid: p.pid,
            koid: p.koid,
            nonblock: f.nonblock(),
        }),
        _ => Err(EBADF),
    }
}

/// `pidfd_open(pid, flags)`: a descriptor for a child of this process, or for another in view (the process server gives the handle, SGN7; `ESRCH` out of view).
/// `PIDFD_NONBLOCK` is the one flag; the descriptor is close-on-exec, as Linux's is.
#[no_mangle]
pub extern "C" fn pidfd_open(pid: c_int, flags: u32) -> c_int {
    let _entry = crate::sig::enter();
    if flags & !(PIDFD_NONBLOCK as u32) != 0 || pid <= 0 {
        return fail(EINVAL) as c_int;
    }
    let p = match crate::spawn::pid_open(pid) {
        Ok(p) => p,
        Err(e) => return fail(e) as c_int,
    };
    let f = from_pid(p.handle, p.pid, p.koid, flags & PIDFD_NONBLOCK as u32 != 0);
    // (Linux's pidfd is close-on-exec from `pidfd_open`)
    crate::fd::install_cx(crate::fd::Entry::Special(f), true).unwrap_or_else(|e| fail(e) as c_int)
}

/// `pidfd_send_signal(pidfd, sig, info, flags)`: `kill`, to the process the descriptor names. `info` must be null (nothing here queues a payload) and `flags` 0.
#[no_mangle]
pub extern "C" fn pidfd_send_signal(
    pidfd: c_int,
    sig: c_int,
    info: *const c_void,
    flags: u32,
) -> c_int {
    let _entry = crate::sig::enter();
    if flags != 0 || !info.is_null() {
        return fail(EINVAL) as c_int;
    }
    let Ok(f) = special(pidfd) else {
        return fail(EBADF) as c_int;
    };
    let Kind::Pid(p) = &f.kind else {
        return fail(EBADF) as c_int;
    };
    crate::spawn::pid_signal(
        &crate::spawn::PidRef {
            handle: p.process(),
            pid: p.pid,
            koid: p.koid,
        },
        sig,
    )
}

/// `syscall(number, ...)` for the numbers a program may call this way (riscv64 Linux's): `pidfd_open`, `pidfd_send_signal`, `memfd_create` and `waitid`. Any other number is `ENOSYS`.
/// (The arguments are taken as the six registers a variadic call passes them in.)
#[no_mangle]
pub unsafe extern "C" fn syscall(
    number: i64,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
    _e: usize,
    _f: usize,
) -> i64 {
    let _entry = crate::sig::enter();
    match number {
        434 => pidfd_open(a as c_int, b as u32) as i64,
        424 => pidfd_send_signal(a as c_int, b as c_int, c as *const c_void, d as u32) as i64,
        279 => memfd_create(a as *const core::ffi::c_char, b as u32) as i64,
        95 => crate::spawn::waitid(a as c_int, b as u32, c as *mut u8, d as c_int) as i64,
        _ => fail(38) as i64,
    }
}

// ---- memfd (DSC5) ----

const MFD_CLOEXEC: u32 = 1;
const MFD_ALLOW_SEALING: u32 = 2;
const MFD_EXEC: u32 = 0x10;
/// Linux's seals, which are not the kernel's bits (`abi::vmo_seals`): the order is SEAL, SHRINK, GROW, WRITE.
const F_SEAL_SEAL: c_int = 1;
const F_SEAL_SHRINK: c_int = 2;
const F_SEAL_GROW: c_int = 4;
const F_SEAL_WRITE: c_int = 8;
const F_ALL_SEALS: c_int = F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE;
const EPERM: c_int = 1;
const EBUSY: c_int = 16;
const EFBIG: c_int = 27;

/// The errno of a kernel status of a call on a memfd's VMO: the seals and V4 are `EPERM` and `EBUSY`, as Linux's memfd answers them.
fn memfd_errno(status: i32) -> c_int {
    use rt::abi::status::Status;
    match Status::from_code(status) {
        Some(Status::AccessDenied) => EPERM,
        Some(Status::BadState) => EBUSY,
        Some(Status::InvalidArgs) => EFBIG,
        Some(Status::NotSupported) => EINVAL,
        _ => ENOMEM,
    }
}

fn to_linux(kernel: u64) -> c_int {
    use rt::abi::vmo_seals as vs;
    let mut r = 0;
    for (k, l) in [
        (vs::SEAL, F_SEAL_SEAL),
        (vs::SHRINK, F_SEAL_SHRINK),
        (vs::GROW, F_SEAL_GROW),
        (vs::WRITE, F_SEAL_WRITE),
    ] {
        if kernel & k != 0 {
            r |= l;
        }
    }
    r
}

fn to_kernel(linux: c_int) -> u64 {
    use rt::abi::vmo_seals as vs;
    let mut r = 0;
    for (k, l) in [
        (vs::SEAL, F_SEAL_SEAL),
        (vs::SHRINK, F_SEAL_SHRINK),
        (vs::GROW, F_SEAL_GROW),
        (vs::WRITE, F_SEAL_WRITE),
    ] {
        if linux & l != 0 {
            r |= k;
        }
    }
    r
}

/// The seals the memfd's VMO has, as the kernel's bits.
fn seals_of(vmo: u64) -> Result<u64, c_int> {
    match sys::vmo_record(vmo) {
        Ok(i) => {
            Ok((i.flags >> rt::abi::info::vmo_info_flags::SEALS_SHIFT) & rt::abi::vmo_seals::ALL)
        }
        Err(e) => Err(memfd_errno(e.status)),
    }
}

/// `memfd_create(name, flags)` (DSC5): an anonymous file of memory, a resizable VMO charged to the caller's job with a stream over it, so that `read`, `write`, `lseek`, `pread` and `pwrite`
/// are the kernel's and the offset is shared by every holder of the stream. Without `MFD_ALLOW_SEALING` it starts sealed against more seals (`F_SEAL_SEAL`), as Linux's does.
#[no_mangle]
pub unsafe extern "C" fn memfd_create(name: *const core::ffi::c_char, flags: u32) -> c_int {
    let _entry = crate::sig::enter();
    if name.is_null() {
        return fail(14) as c_int; // EFAULT
    }
    // (a name of at most 249 bytes, as Linux's; it is not kept)
    let mut len = 0;
    // SAFETY: the caller's NUL-terminated string; at most 250 bytes of it are read.
    while len < 250 && unsafe { *name.add(len) } != 0 {
        len += 1;
    }
    // (`MFD_HUGETLB` and `MFD_NOEXEC_SEAL` are not here: there are no huge pages, and an executable mapping of a memfd is `ENOTSUP` whatever its seals; `MFD_EXEC` is accepted and changes nothing)
    if len >= 250 || flags & !(MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_EXEC) != 0 {
        return fail(EINVAL) as c_int;
    }
    let v = sys::vmo_create_bytes(PAGE as u64, 0, rt::abi::vmo_flags::RESIZABLE);
    if v.status != 0 {
        return fail(ENOMEM) as c_int;
    }
    let vmo = v.a1 as u64;
    let made = (|| {
        // (it holds one page it has no content in: the content size is 0)
        let r = sys::vmo_set_content_size(vmo, 0);
        if r.status != 0 {
            return Err(memfd_errno(r.status));
        }
        let s = sys::stream_create(vmo, rt::abi::stream::READ | rt::abi::stream::WRITE, 0, 0);
        if s.status != 0 {
            return Err(memfd_errno(s.status));
        }
        let stream = s.a1 as u64;
        if flags & MFD_ALLOW_SEALING == 0 {
            let r = sys::vmo_seal(vmo, rt::abi::vmo_seals::SEAL);
            if r.status != 0 {
                sys::handle_close(stream);
                return Err(memfd_errno(r.status));
            }
        }
        Ok(stream)
    })();
    let stream = match made {
        Ok(s) => s,
        Err(e) => {
            sys::handle_close(vmo);
            return fail(e) as c_int;
        }
    };
    let file = Arc::new(crate::fd::File::memfd(vmo, stream));
    crate::fd::install_cx(crate::fd::Entry::File(file), flags & MFD_CLOEXEC != 0)
        .unwrap_or_else(|e| fail(e) as c_int)
}

/// `fcntl(F_ADD_SEALS)` and `fcntl(F_GET_SEALS)` of a memfd. Linux's bits are translated to the kernel's; `F_SEAL_FUTURE_WRITE` and `F_SEAL_EXEC` are `EINVAL`. Seals bind every holder of the VMO,
/// the descriptors of a program it was passed to included.
pub(crate) fn memfd_seals(f: &crate::fd::File, cmd: c_int, arg: c_int) -> Result<c_int, c_int> {
    let seals = seals_of(f.vmo)?;
    if cmd == 1034 {
        return Ok(to_linux(seals));
    }
    if arg & !F_ALL_SEALS != 0 {
        return Err(EINVAL);
    }
    // (Linux: once sealed against seals, even an empty set is refused)
    if seals & rt::abi::vmo_seals::SEAL != 0 {
        return Err(EPERM);
    }
    let r = sys::vmo_seal(f.vmo, to_kernel(arg));
    if r.status != 0 {
        return Err(memfd_errno(r.status));
    }
    Ok(0)
}

/// `ftruncate` of a memfd: the size the VMO has room for, then the content size. A **shrink is refused with `EBUSY` while the kernel refuses it** (OD454): a process of another job maps a part that
/// would go, or a private child of the VMO exists (OD243). Linux cuts a memfd that is not sealed whatever maps it; a memfd here is plain memory, and plain memory is not pulled out from
/// under a program that was handed it (OD449). A growth and a shrink nobody else maps work as Linux's; the seals refuse with `EPERM`.
pub(crate) fn memfd_truncate(f: &crate::fd::File, len: u64) -> Result<(), c_int> {
    let info = f.stream_info().map_err(|_| EINVAL)?;
    let cur = info.content_size;
    if len == cur {
        return Ok(());
    }
    // (the seals first: a refusal changes nothing, not even the room. `F_SEAL_WRITE` alone refuses a growth too, which Linux allows: the kernel counts the content size's growth as a write)
    let seals = seals_of(f.vmo)?;
    let sv = rt::abi::vmo_seals::SHRINK;
    let gr = rt::abi::vmo_seals::GROW;
    let wr = rt::abi::vmo_seals::WRITE;
    if (len < cur && seals & sv != 0) || (len > cur && seals & (gr | wr) != 0) {
        return Err(EPERM);
    }
    let size = sys::vmo_size(f.vmo).a1 as u64;
    let room = len.div_ceil(PAGE as u64).max(1).saturating_mul(PAGE as u64);
    // (the room moves only with the content: a growth to a size the pages already hold leaves them, and so does a shrink that keeps them)
    if room > size || (len < cur && room < size) {
        let r = sys::vmo_set_size(f.vmo, room);
        if r.status != 0 {
            return Err(memfd_errno(r.status));
        }
    }
    let r = sys::vmo_set_content_size(f.vmo, len);
    if r.status != 0 {
        return Err(memfd_errno(r.status));
    }
    Ok(())
}

/// What `mmap` maps of a memfd: a duplicate of the VMO's handle with the rights of a mapping (writable if the descriptor is), and the content size as the length.
pub(crate) fn memfd_map_source(
    f: &crate::fd::File,
    writable: bool,
) -> Result<crate::fd::MapSource, c_int> {
    use rt::abi::rights::{Rights, VmoRights};
    let len = f.stream_info().map_err(|_| EINVAL)?.content_size;
    let rights = Rights::READ.0
        | VmoRights::MAP.bits()
        | Rights::DUPLICATE.0
        | Rights::INSPECT.0
        | if writable { Rights::WRITE.0 } else { 0 };
    let d = sys::handle_duplicate(f.vmo, rights);
    if d.status != 0 {
        return Err(ENOMEM);
    }
    Ok(crate::fd::MapSource {
        vmo: d.a1 as u64,
        off: 0,
        len,
        writable,
        sync: 0,
        memfd: true,
    })
}
