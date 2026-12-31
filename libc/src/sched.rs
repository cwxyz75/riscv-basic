//! Thread scheduling as POSIX names it (SCHED-SMP-SPEC 5.9): `pthread_setschedparam` and the `sched_*` calls, over `thread_set_sched`.
//!
//! **How a policy maps.** `SCHED_FIFO` and `SCHED_RR` are the kernel's real-time band: POSIX priority `p` (1 to 32) is base priority `31 + p`
//! (32 to 63), and `SCHED_RR` is `FIFO` with the round-robin bit (which the kernel stores and reports but does not yet act on in that band:
//! SYSCALLS.md, T268). `SCHED_OTHER` is the normal band, priority 0: a thread already there keeps its base priority, one coming from the
//! real-time band gets [`NORMAL`]. **The policy is read back from the thread itself** (base priority and bit), so the library keeps no record
//! that could disagree with the kernel's.
//!
//! **Rights.** The kernel refuses a priority above the thread's job's maximum (`ACCESS_DENIED`): that is `EPERM` here, for a program the
//! launcher started any real-time policy. The library decides nothing. A thread of another process has no handle here, so naming one is `EPERM`.
//!
//! **A lent priority** (a PI mutex's waiter, a call's caller) is not reported: what is read is the base priority, what was set, as Linux's
//! `pthread_getschedparam` does.
//!
//! No lock: each call is one or two system calls on the named thread. A change by two threads at once is two sets, and the later one stays.

use core::ffi::c_int;
use core::sync::atomic::{AtomicBool, Ordering};

use rt::abi::status::Status;

use crate::thread::{PthreadT, EINVAL, EPERM};

const ESRCH: c_int = 3;

pub(crate) const SCHED_OTHER: c_int = 0;
pub(crate) const SCHED_FIFO: c_int = 1;
pub(crate) const SCHED_RR: c_int = 2;

/// The kernel's highest priority of the normal band: POSIX's real-time priority `p` is `NORMAL_MAX + p`.
const NORMAL_MAX: u8 = 31;
/// The real-time priorities a policy has (POSIX asks for at least 32).
const RT_LEVELS: c_int = 32;
/// The normal priority a thread that leaves the real-time band gets: what a process's first thread starts with.
const NORMAL: u8 = 10;

/// Whether this process has set round robin on a thread: only then does `pthread_create` look at its creator's bit.
static RR_USED: AtomicBool = AtomicBool::new(false);

#[repr(C)]
pub struct SchedParam {
    pub sched_priority: c_int,
}

/// A thread's policy and POSIX priority.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sched {
    pub policy: c_int,
    pub priority: c_int,
}

impl Sched {
    /// `EINVAL` for a policy that is not one of the three, or a priority that is not one of the policy's.
    pub(crate) fn check(self) -> Result<(), c_int> {
        let ok = match self.policy {
            SCHED_OTHER => self.priority == 0,
            SCHED_FIFO | SCHED_RR => (1..=RT_LEVELS).contains(&self.priority),
            _ => false,
        };
        if ok {
            Ok(())
        } else {
            Err(EINVAL)
        }
    }
}

fn errno_of(status: i32) -> c_int {
    match Status::from_code(status) {
        Some(Status::AccessDenied) => EPERM,
        Some(Status::InvalidArgs) => EINVAL,
        // (`ENOMEM`)
        Some(Status::NoMemory | Status::Quota) => 12,
        // (the thread has ended, or its handle went with it)
        _ => ESRCH,
    }
}

/// The thread's base priority and round-robin bit.
fn read(h: u64) -> Result<(u8, bool), c_int> {
    let r = rt::sys::thread_sched(h);
    if r.status != 0 {
        return Err(errno_of(r.status));
    }
    let base = (r.a1 & 0xff) as u8;
    let rr = (r.a1 >> 8) as u64 & rt::abi::sched_flags::ROUND_ROBIN != 0;
    Ok((base, rr))
}

pub(crate) fn write(h: u64, base: u8, rr: bool) -> Result<(), c_int> {
    if rr {
        RR_USED.store(true, Ordering::Relaxed);
    }
    let flags = if rr {
        rt::abi::sched_flags::ROUND_ROBIN as u8
    } else {
        0
    };
    if base > NORMAL_MAX {
        crate::sigthread::before_realtime();
    }
    match rt::sys::thread_set_sched(h, base, flags).status {
        0 => Ok(()),
        e => Err(errno_of(e)),
    }
}

/// What thread `h` (0: the caller) runs as.
pub(crate) fn get(h: u64) -> Result<Sched, c_int> {
    let (base, rr) = read(h)?;
    Ok(if base <= NORMAL_MAX {
        Sched {
            policy: SCHED_OTHER,
            priority: 0,
        }
    } else {
        Sched {
            policy: if rr { SCHED_RR } else { SCHED_FIFO },
            priority: c_int::from(base - NORMAL_MAX),
        }
    })
}

/// Give thread `h` (0: the caller) the policy and priority `s`.
pub(crate) fn set(h: u64, s: Sched) -> Result<(), c_int> {
    s.check()?;
    // (a `vfork` child runs in its parent's thread, whose scheduling is not the child's to change; `exec` carries none to the new program)
    if crate::spawn::in_vfork_child() {
        return Ok(());
    }
    if s.policy == SCHED_OTHER {
        let (base, rr) = read(h)?;
        return match (base <= NORMAL_MAX, rr) {
            (true, false) => Ok(()),
            (true, true) => write(h, base, false),
            (false, _) => write(h, NORMAL, false),
        };
    }
    // (1 to 32, checked above)
    write(h, NORMAL_MAX + s.priority as u8, s.policy == SCHED_RR)
}

/// The spawn flags that give a new thread its creator's round robin (its priority it inherits from the kernel).
/// The base priority and round-robin bit of a thread that is to run as `s` says, or as its caller does (`None`): what a `SIGEV_THREAD` timer
/// keeps for the threads another thread makes for it.
pub(crate) fn for_a_thread(s: Option<Sched>) -> Result<(u8, bool), c_int> {
    let (base, rr) = read(0)?;
    let Some(s) = s else {
        return Ok((base, rr));
    };
    s.check()?;
    Ok(match s.policy {
        SCHED_OTHER => (if base <= NORMAL_MAX { base } else { NORMAL }, false),
        policy => (NORMAL_MAX + s.priority as u8, policy == SCHED_RR),
    })
}

pub(crate) fn inherited_flags() -> u32 {
    if RR_USED.load(Ordering::Relaxed) && matches!(get(0), Ok(s) if s.policy == SCHED_RR) {
        rt::abi::spawn::ROUND_ROBIN
    } else {
        0
    }
}

// ---- fork: the child runs as its parent's thread did (POSIX) ----

/// The forking thread's policy, for the child to take; `None`: the normal band, which a new process's thread is in anyway.
pub(crate) fn before_fork() -> u64 {
    match read(0) {
        Ok((base, rr)) => u64::from(base) | u64::from(rr) << 8,
        Err(_) => 0,
    }
}

/// In the `fork` child, before the program runs. A refusal (the child's job allows less) leaves the child where its job put it.
pub(crate) fn after_fork(saved: u64) {
    let (base, rr) = (saved as u8, saved >> 8 != 0);
    if base == 0 || read(0).is_ok_and(|now| now == (base, rr)) {
        return;
    }
    let _ = write(0, base, rr);
}

// ---- the pthread calls ----

fn status(r: Result<(), c_int>) -> c_int {
    r.err().unwrap_or(0)
}

/// # Safety
/// `th` is a live `pthread_t`, `param` a readable `struct sched_param`.
#[no_mangle]
pub unsafe extern "C" fn pthread_setschedparam(
    th: PthreadT,
    policy: c_int,
    param: *const SchedParam,
) -> c_int {
    let _entry = crate::sig::enter();
    let s = Sched {
        policy,
        // SAFETY: the caller's.
        priority: unsafe { (*param).sched_priority },
    };
    // SAFETY: the caller's `pthread_t`.
    let Some(h) = (unsafe { crate::thread::sched_handle(th) }) else {
        return ESRCH;
    };
    status(set(h, s))
}

/// # Safety
/// `th` is a live `pthread_t`; `policy` and `param` are writable.
#[no_mangle]
pub unsafe extern "C" fn pthread_getschedparam(
    th: PthreadT,
    policy: *mut c_int,
    param: *mut SchedParam,
) -> c_int {
    let _entry = crate::sig::enter();
    // SAFETY: the caller's `pthread_t`.
    let Some(h) = (unsafe { crate::thread::sched_handle(th) }) else {
        return ESRCH;
    };
    match get(h) {
        Ok(s) => {
            // SAFETY: the caller's.
            unsafe {
                *policy = s.policy;
                (*param).sched_priority = s.priority;
            }
            0
        }
        Err(e) => e,
    }
}

/// The priority alone, the policy kept.
///
/// # Safety
/// `th` is a live `pthread_t`.
#[no_mangle]
pub unsafe extern "C" fn pthread_setschedprio(th: PthreadT, priority: c_int) -> c_int {
    let _entry = crate::sig::enter();
    // SAFETY: the caller's `pthread_t`.
    let Some(h) = (unsafe { crate::thread::sched_handle(th) }) else {
        return ESRCH;
    };
    status(get(h).and_then(|now| {
        set(
            h,
            Sched {
                policy: now.policy,
                priority,
            },
        )
    }))
}

// ---- the sched calls (a `pid` names a process, and the calls act on its first thread, as Linux's do) ----

/// The handle that names `pid`'s thread: 0 (the calling thread) for 0, this process's first thread for its own pid. Another process's thread
/// has no handle here: `EPERM`, `ESRCH` if there is no such process.
fn of_pid(pid: c_int) -> Result<u64, c_int> {
    if pid < 0 {
        return Err(EINVAL);
    }
    if pid == 0 {
        return Ok(0);
    }
    if pid == crate::sig::getpid() {
        return crate::thread::first_thread_handle().ok_or(ESRCH);
    }
    // (signal 0 sends nothing: the call only says whether the process is there)
    if crate::spawn::kill(pid, 0) != 0 && crate::errno::get() == ESRCH {
        return Err(ESRCH);
    }
    Err(EPERM)
}

fn ret(r: Result<c_int, c_int>) -> c_int {
    match r {
        Ok(v) => v,
        Err(e) => {
            crate::errno::set(e);
            -1
        }
    }
}

/// 0 on success, as Linux's (POSIX says the former policy).
///
/// # Safety
/// `param` is null or a readable `struct sched_param`.
#[no_mangle]
pub unsafe extern "C" fn sched_setscheduler(
    pid: c_int,
    policy: c_int,
    param: *const SchedParam,
) -> c_int {
    let _entry = crate::sig::enter();
    if param.is_null() {
        return ret(Err(EINVAL));
    }
    let s = Sched {
        policy,
        // SAFETY: the caller's.
        priority: unsafe { (*param).sched_priority },
    };
    ret(s
        .check()
        .and_then(|()| of_pid(pid))
        .and_then(|h| set(h, s))
        .map(|()| 0))
}

#[no_mangle]
pub extern "C" fn sched_getscheduler(pid: c_int) -> c_int {
    let _entry = crate::sig::enter();
    ret(of_pid(pid).and_then(get).map(|s| s.policy))
}

/// # Safety
/// `param` is null or a readable `struct sched_param`.
#[no_mangle]
pub unsafe extern "C" fn sched_setparam(pid: c_int, param: *const SchedParam) -> c_int {
    let _entry = crate::sig::enter();
    if param.is_null() {
        return ret(Err(EINVAL));
    }
    // SAFETY: the caller's.
    let priority = unsafe { (*param).sched_priority };
    ret(of_pid(pid)
        .and_then(|h| {
            let now = get(h)?;
            set(
                h,
                Sched {
                    policy: now.policy,
                    priority,
                },
            )
        })
        .map(|()| 0))
}

/// # Safety
/// `param` is null or a writable `struct sched_param`.
#[no_mangle]
pub unsafe extern "C" fn sched_getparam(pid: c_int, param: *mut SchedParam) -> c_int {
    let _entry = crate::sig::enter();
    if param.is_null() {
        return ret(Err(EINVAL));
    }
    ret(of_pid(pid).and_then(get).map(|s| {
        // SAFETY: the caller's.
        unsafe { (*param).sched_priority = s.priority };
        0
    }))
}

#[no_mangle]
pub extern "C" fn sched_get_priority_max(policy: c_int) -> c_int {
    ret(match policy {
        SCHED_OTHER => Ok(0),
        SCHED_FIFO | SCHED_RR => Ok(RT_LEVELS),
        _ => Err(EINVAL),
    })
}

#[no_mangle]
pub extern "C" fn sched_get_priority_min(policy: c_int) -> c_int {
    ret(match policy {
        SCHED_OTHER => Ok(0),
        SCHED_FIFO | SCHED_RR => Ok(1),
        _ => Err(EINVAL),
    })
}

/// The kernel's slice: 10 ms for round robin and the normal band, none (0) for `SCHED_FIFO`.
///
/// # Safety
/// `interval` is null or a writable `struct timespec`.
#[no_mangle]
pub unsafe extern "C" fn sched_rr_get_interval(
    pid: c_int,
    interval: *mut crate::thread::Timespec,
) -> c_int {
    let _entry = crate::sig::enter();
    ret(of_pid(pid).and_then(get).and_then(|s| {
        if interval.is_null() {
            return Err(EINVAL);
        }
        let ns = if s.policy == SCHED_FIFO {
            0
        } else {
            10_000_000
        };
        // SAFETY: the caller's.
        unsafe {
            (*interval).tv_sec = 0;
            (*interval).tv_nsec = ns;
        }
        Ok(0)
    }))
}
