//! The wall clock (SGN5; FS-SPEC, the amendment of 2026-12-20 (second), section 7): the read-only clock page the launcher gave the program
//! (`clockmodel::page`), read with no system call, and the step event `clockd` signals when the clock jumps. A program with neither has the
//! monotonic clock for its wall clock.
//!
//! **An absolute `CLOCK_REALTIME` deadline** of the library's millisecond waits carries the tag [`REAL`]; each place that sleeps turns it into a
//! monotonic one there ([`watch`]), and the signal thread, told of a step, interrupts the threads that are asleep on one (`sig::stepped`), which
//! look at their words again and turn it again.

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use clockmodel::page::{Page, Params};
use rt::sys;

use crate::errno;

/// The bit of a millisecond deadline that says it is wall time. (`u64::MAX`, never, has it too and is looked for first.)
pub(crate) const REAL: u64 = 1 << 63;
const NS_PER_MS: u64 = 1_000_000;

/// The page, mapped (0: none).
static PAGE: AtomicUsize = AtomicUsize::new(0);
/// The last reading of each generation, for a reader that finds the writer in the middle: copies of the page, the one not in use written by one
/// thread at a time.
static SEEN: [Page; 2] = [Page::new(), Page::new()];
/// The one of the two that holds a whole reading.
static SEEN_AT: AtomicUsize = AtomicUsize::new(0);
static SEEING: AtomicBool = AtomicBool::new(false);
/// The step event (0: none).
static STEP: AtomicU64 = AtomicU64::new(0);

/// Take the two roles the program was started with (start-up; 0: not given). The event's handle stays; the page's VMO is mapped and let go (a
/// `fork` child has the mapping and the handle).
pub(crate) fn init(vmo: u64, step: u64) {
    if vmo != 0 {
        if let Some(me) = crate::compat::my_process() {
            let r = sys::process_map(me, vmo, 0, 0, 4096, 1 | rt::abi::map_flags::ANYWHERE);
            if r.status == 0 {
                PAGE.store(r.a1, Ordering::Release);
            }
        }
        sys::handle_close(vmo);
    }
    STEP.store(step, Ordering::Release);
    params(); // (a first reading, kept)
}

pub(crate) fn step_event() -> u64 {
    STEP.load(Ordering::Acquire)
}

/// The page as it is; with no page, the unset clock. A reader that finds the writer in the middle looks a few times more (its five stores block on
/// nothing) and then answers with the last reading, so a writer that is preempted, or died, holds nobody up: the step event that follows its write
/// has the sleepers look again.
pub(crate) fn params() -> Params {
    let at = PAGE.load(Ordering::Acquire);
    if at == 0 {
        return Params::default();
    }
    // SAFETY: the page mapped by `init`, readable for the life of the process; `Page` is four atomic words at its start.
    let page = unsafe { &*(at as *const Page) };
    for _ in 0..100 {
        if let Some(p) = page.try_read() {
            keep(p);
            return p;
        }
        core::hint::spin_loop();
    }
    last().unwrap_or_default()
}

/// The last reading kept (`None` before the first).
fn last() -> Option<Params> {
    // (the slot in use is rewritten only after the other has taken its place, so a few looks find a whole one)
    (0..100).find_map(|_| SEEN[SEEN_AT.load(Ordering::Acquire)].try_read())
}

fn keep(p: Params) {
    if last().is_some_and(|s| s.generation == p.generation) || SEEING.swap(true, Ordering::Acquire)
    {
        return;
    }
    let other = 1 - SEEN_AT.load(Ordering::Relaxed);
    SEEN[other].write(p);
    SEEN_AT.store(other, Ordering::Release);
    SEEING.store(false, Ordering::Release);
}

/// The wall time, nanoseconds since the epoch.
pub(crate) fn real_ns() -> u64 {
    params().wall(sys::clock_ns())
}

/// The tagged deadline for the wall time `ns` (rounded up: a timed wait must not end before the time).
pub(crate) fn real_deadline(sec: i64, nsec: i64) -> u64 {
    let ms = sec
        .saturating_mul(1000)
        .saturating_add((nsec.saturating_add(999_999)) / 1_000_000)
        .max(1) as u64;
    ms | REAL
}

/// A sleep on a deadline: what to sleep until, and, for a wall-clock one, the mark that has a step interrupt this thread while it is held.
pub(crate) struct Watch {
    deadline: u64,
    real: bool,
    /// This watch counted itself in the thread's `realwait`.
    marked: bool,
}

pub(crate) fn watch(deadline: u64) -> Watch {
    let real = deadline != u64::MAX && deadline & REAL != 0;
    let marked = real && step_event() != 0;
    if marked {
        // (the signal thread hears the step; a program with none starts it here. A refusal leaves the sleep to end at the old time)
        if !crate::sigthread::running() {
            // (starting it takes a library lock, and a wait is reached from calls that enter nothing: the pthread ones)
            let _entry = crate::sig::enter();
            let _ = crate::sigthread::need(false);
        }
        // (said before the page is read: a step after the read finds the mark)
        crate::sig::me().realwait.fetch_add(1, Ordering::SeqCst);
    }
    Watch {
        deadline,
        real,
        marked,
    }
}

impl Watch {
    /// The monotonic deadline, in milliseconds, as the clock is now.
    pub(crate) fn mono(&self) -> u64 {
        if !self.real {
            return self.deadline;
        }
        let wall = (self.deadline & !REAL).saturating_mul(NS_PER_MS);
        params().mono_of(wall).div_ceil(NS_PER_MS).max(1)
    }

    /// Whether the time asked for has come: a monotonic sleep that timed out before it (the clock was set back) is looked at again.
    pub(crate) fn reached(&self) -> bool {
        !self.real || real_ns() >= (self.deadline & !REAL).saturating_mul(NS_PER_MS)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.marked {
            crate::sig::me().realwait.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// `clock_settime` (and `settimeofday`): through `clockd`, for a program whose view of `/svc` lets it write `clock`. `EPERM` for one that may
/// not; `ENOMEM` for a refusal for room; `EIO` if the service is gone or does not answer as one. The call ends with the reply or with the
/// service (its end of the channel closes): there is no deadline.
pub(crate) fn set(ns: u64) -> Result<(), c_int> {
    const EPERM: c_int = 1;
    const EIO: c_int = 5;
    const ENOMEM: c_int = 12;
    let room = |s: i32| {
        use abi::status::Status;
        s == Status::NoMemory.code() || s == Status::Quota.code() || s == proto::file::status::QUOTA
    };
    let of = |e: rt::clock::ClockError| match e {
        rt::clock::ClockError::Sys(s) if room(s) => ENOMEM,
        _ => EIO,
    };
    let svc = crate::socket::SVC.load(Ordering::Relaxed);
    if svc == 0 {
        return Err(EPERM);
    }
    let _entry = crate::sig::enter();
    let mut fs = rt::fs::Fs::new(svc);
    let mut clock = rt::clock::Clock::connect_to_set(&mut fs).map_err(|e| match e {
        // (no `clock` in the view, or one it may not write)
        rt::clock::ClockError::Sys(s)
            if s == proto::file::status::NOT_FOUND
                || s == abi::status::Status::AccessDenied.code() =>
        {
            EPERM
        }
        e => of(e),
    })?;
    match clock.set(ns, u64::MAX) {
        Ok(true) => Ok(()),
        Ok(false) => Err(EPERM),
        Err(e) => Err(of(e)),
    }
}

#[repr(C)]
pub struct Timespec {
    pub sec: i64,
    pub nsec: i64,
}

#[no_mangle]
pub unsafe extern "C" fn clock_settime(clock: c_int, ts: *const Timespec) -> c_int {
    // SAFETY: the caller's `timespec`.
    let t = unsafe { &*ts };
    let ns = u64::try_from(t.sec)
        .ok()
        .filter(|_| (0..1_000_000_000).contains(&t.nsec))
        .and_then(|s| s.checked_mul(1_000_000_000)?.checked_add(t.nsec as u64));
    let r = match (clock, ns) {
        (0, Some(ns)) => set(ns),
        _ => Err(22),
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn settimeofday(tv: *const [i64; 2], _tz: *const c_void) -> c_int {
    if tv.is_null() {
        return 0;
    }
    // SAFETY: the caller's `timeval`.
    let [sec, usec] = unsafe { *tv };
    if !(0..1_000_000).contains(&usec) {
        errno::set(22);
        return -1;
    }
    let t = Timespec {
        sec,
        nsec: usec * 1000,
    };
    // SAFETY: a local `timespec`.
    unsafe { clock_settime(0, &t) }
}
