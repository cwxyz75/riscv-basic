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

use rt::abi::signals as sg;
use rt::sync::Mutex;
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
        sys::event_signal(self.event, clear, set);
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
        sys::event_signal(self.event, DRAINED, 0);
        sys::event_signal(self.event, 0, DRAINED);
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
    /// The signals of the mask that were pending when the event was last told.
    told: AtomicU64,
}

impl SignalSet {
    /// Say on the event whether a signal of the mask is in `pending` (the signal table's lock is held).
    pub fn publish(&self, pending: u64) {
        let now = pending & self.mask.load(Ordering::SeqCst);
        if let Some(readable) = sigfd::publication(self.told.swap(now, Ordering::SeqCst), now) {
            let set = if readable { READABLE } else { 0 };
            sys::event_signal(self.event.load(Ordering::Acquire), READABLE, set);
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
}

pub enum Kind {
    Event(EventCount),
    Timer(u64),
    Signal(Arc<SignalSet>),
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
        }
    }

    pub fn uid(&self) -> u64 {
        self.uid
    }

    pub fn watch(&self, set: &Weak<crate::poll::Set>) {
        self.watchers.lock().add(set);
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
                    });
                }
                (if r { POLLIN } else { 0 }) | (if w { POLLOUT } else { 0 })
            }
            Kind::Timer(h) => {
                if want & POLLIN != 0 {
                    watch.push(Watch {
                        object: *h,
                        mask: sg::SIGNALED,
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
                    });
                }
                if crate::sig::pending() & s.mask.load(Ordering::SeqCst) != 0 {
                    POLLIN
                } else {
                    0
                }
            }
        };
        Look {
            now,
            always: 0,
            watch,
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
        match crate::sig::wait_any(&[(object, mask)], u64::MAX, true) {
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
        if let Kind::Signal(s) = &self.kind {
            return read_signals(s, out, n, &self.flags);
        }
        if n < 8 {
            return fail(EINVAL);
        }
        loop {
            let got = match &self.kind {
                Kind::Event(c) => evcount::take(c, c.semaphore),
                Kind::Timer(h) => Some(sys::timer_take(*h).a1 as u64).filter(|&k| k != 0),
                Kind::Signal(_) => return fail(EBADF),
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
                Kind::Signal(_) => return fail(EBADF),
            };
            if self.nonblock() {
                return fail(EAGAIN);
            }
            if let Err(e) = Self::sleep(wait.0, wait.1) {
                return fail(e);
            }
        }
    }

    /// `write`: an eventfd's alone.
    pub fn write(&self, data: &[u8]) -> isize {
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
        if self.nonblock() {
            return fail(EAGAIN);
        }
        // the pulses from before the next try
        let wait = match crate::poll::EdgeWait::new(c.event, DRAINED) {
            Ok(w) => w,
            Err(e) => return fail(e),
        };
        let r = evcount::add_waiting(c, v, || wait.next());
        match r {
            Ok(()) => 8,
            Err(e) => fail(e),
        }
    }
}

/// `struct signalfd_siginfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Siginfo {
    signo: u32,
    errno: i32,
    code: i32,
    pid: u32,
    uid: u32,
    fd: i32,
    tid: u32,
    band: u32,
    overrun: u32,
    trapno: u32,
    status: i32,
    rest: [u8; 84],
}

const SIGINFO_BYTES: usize = core::mem::size_of::<Siginfo>();
const _: () = assert!(SIGINFO_BYTES == 128);

/// # Safety
/// `out` is writable for `n` bytes.
unsafe fn read_signals(s: &SignalSet, out: *mut u8, n: usize, flags: &Shared) -> isize {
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
                code: i32::from(from.code),
                pid: from.pid,
                uid: if from.pid != 0 {
                    crate::compat::getuid()
                } else {
                    0
                },
                fd: 0,
                tid: 0,
                band: 0,
                overrun: 0,
                trapno: 0,
                status: i32::from(from.status),
                rest: [0; 84],
            };
            // SAFETY: the caller's contract: `done < room` records fit in `out`, at any alignment.
            unsafe { (out as *mut Siginfo).add(done).write_unaligned(info) };
            done += 1;
        }
        if done > 0 {
            return (done * SIGINFO_BYTES) as isize;
        }
        if flags.get(NONBLOCK) {
            return fail(EAGAIN);
        }
        let event = s.event.load(Ordering::Acquire);
        if event == 0 {
            return fail(ENOMEM); // (no room for one in this `fork` child)
        }
        if let Err(e) = Special::sleep(event, READABLE) {
            return fail(e);
        }
    }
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
        told: AtomicU64::new(0),
    });
    crate::sig::watch_signals(set.clone());
    Ok(Special::new(Kind::Signal(set), nonblock))
}

// ---- eventfd ----

#[no_mangle]
pub extern "C" fn eventfd(initval: u32, flags: c_int) -> c_int {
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
    if crate::fd::read(fd, value as *mut c_void, 8) == 8 {
        0
    } else {
        -1
    }
}

#[no_mangle]
pub extern "C" fn eventfd_write(fd: c_int, value: u64) -> c_int {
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
    sec: i64,
    nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Itimerspec {
    interval: Timespec,
    value: Timespec,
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
            let now = sys::clock_ns();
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
    // (`TFD_TIMER_CANCEL_ON_SET` is refused: nothing tells of a step of the wall clock)
    if flags & !TFD_TIMER_ABSTIME != 0 {
        return fail(EINVAL) as c_int;
    }
    let (_f, h) = match timer_of(fd) {
        Ok(x) => x,
        Err(e) => return fail(e) as c_int,
    };
    // SAFETY: the caller's `itimerspec`.
    let new = unsafe { *value };
    let (Some(value_ns), Some(period)) = (ns_of(new.value), ns_of(new.interval)) else {
        return fail(EINVAL) as c_int;
    };
    let was = setting(h);
    let r = if value_ns == 0 {
        sys::timer_cancel(h)
    } else {
        // (the C library has no wall clock: CLOCK_REALTIME is the monotonic one, as `clock_gettime` says)
        let deadline = if flags & TFD_TIMER_ABSTIME != 0 {
            value_ns
        } else {
            sys::clock_ns().saturating_add(value_ns).min(u64::MAX - 1)
        };
        sys::timer_set(h, deadline, period, rt::abi::timer::SLACK_KEEP)
    };
    if r.status != 0 {
        return fail(ENOMEM) as c_int;
    }
    if !old.is_null() {
        // SAFETY: the caller's `itimerspec`.
        unsafe { *old = was };
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn timerfd_gettime(fd: c_int, value: *mut Itimerspec) -> c_int {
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
        crate::sig::publish_signals();
        return fd;
    }
    match from_signal(mask, flags & O_NONBLOCK != 0) {
        Ok(f) => install(f, flags),
        Err(e) => fail(e) as c_int,
    }
}
