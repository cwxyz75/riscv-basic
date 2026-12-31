//! `getrandom` over the system random service (`/svc/random`, S9 step 5): bytes from a generator seeded by the entropy device, with Linux's flags (NR13).
//!
//! * Without `GRND_NONBLOCK` a generator that is not seeded yet is **waited for**: the service holds the request and answers when the seed comes, and the call has
//!   no deadline of the library's own (the open of the service goes through the registry's wait, NR11). The service's `NOT_SEEDED` means it can never be
//!   seeded (no entropy device, or it failed): `EIO`, as nothing will change.
//! * With `GRND_NONBLOCK` it is `EAGAIN` at once: the service is asked not to wait (`OP_READ_NOWAIT`) and answers `SEEDING`. (The open of the service waits in
//!   the registry for a service that has not published yet, as every open of a system service does, NR11: a local service's start, not a deadline.)
//! * `GRND_RANDOM` is Linux's: the same pool (there is one generator). `GRND_INSECURE` is taken as `GRND_NONBLOCK`: the library never makes up bytes, so an
//!   unseeded generator gives `EAGAIN` there too. Any other bit, and `GRND_RANDOM` with `GRND_INSECURE`, is `EINVAL`. A program whose `/svc` view lacks the
//!   name gets `EACCES`.
//! * The library's lock (`RAND`) guards only the connection it keeps: it is taken out for a call and put back, so a thread that waits for the seed holds nothing
//!   another needs (another thread's call makes a connection of its own).
use crate::errno;
use crate::sync::Mutex;
use core::ffi::c_void;
use rt::random::{Random, RandomError};

const GRND_NONBLOCK: u32 = 1;
const GRND_RANDOM: u32 = 2;
const GRND_INSECURE: u32 = 4;

/// The connection kept between calls (taken for a call, put back after it).
static RAND: Mutex<Option<Random>> = Mutex::new(None);

#[no_mangle]
pub unsafe extern "C" fn getrandom(buf: *mut c_void, len: usize, flags: u32) -> isize {
    let _entry = crate::sig::enter();
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) != 0
        || flags & (GRND_RANDOM | GRND_INSECURE) == (GRND_RANDOM | GRND_INSECURE)
    {
        errno::set(22); // EINVAL
        return -1;
    }
    if len == 0 {
        return 0;
    }
    if buf.is_null() {
        errno::set(14); // EFAULT
        return -1;
    }
    let nowait = flags & (GRND_NONBLOCK | GRND_INSECURE) != 0;
    let n = len.min(256); // like Linux: a short count for a large request
    let kept = RAND.lock().take();
    let mut r = match kept {
        Some(r) => r,
        None => {
            let h = crate::socket::SVC.load(core::sync::atomic::Ordering::Relaxed);
            if h == 0 {
                errno::set(13);
                return -1;
            }
            let mut svc = rt::fs::Fs::new(h);
            // (the open returns at once; a service that has not published yet answers the first request when it has, NR11)
            match Random::connect(&mut svc) {
                Ok(r) => r,
                Err(_) => {
                    errno::set(13); // EACCES: no such name in this program's view
                    return -1;
                }
            }
        }
    };
    let out = core::slice::from_raw_parts_mut(buf as *mut u8, n);
    let done = loop {
        crate::sig::clear_ran();
        let done = if nowait {
            r.fill_nowait(out, u64::MAX)
        } else {
            r.fill(out, u64::MAX)
        };
        if !matches!(done, Err(RandomError::Interrupted)) {
            break done;
        }
        // (the handlers run; `SA_RESTART`'s, or none, and the request is made again. The late answer of this one is dropped by the next one's txid check)
        if !crate::sig::restarts_after_wait() {
            break done;
        }
    };
    let (ret, keep) = match done {
        Ok(()) => (n as isize, true),
        Err(RandomError::Seeding) => {
            errno::set(11); // EAGAIN: not seeded yet
            (-1, true)
        }
        Err(RandomError::Interrupted) => {
            errno::set(4); // EINTR
            (-1, true)
        }
        Err(RandomError::NotSeeded) => {
            errno::set(5); // EIO: it cannot be
            (-1, true)
        }
        Err(_) => {
            // (the connection is gone or garbled: a new one is made at the next call)
            errno::set(5);
            (-1, false)
        }
    };
    if keep {
        let mut slot = RAND.lock();
        if slot.is_none() {
            *slot = Some(r);
        }
    }
    ret
}
