//! The low-water mark of a stream socket's receive end (`SO_RCVLOWAT`, T410) and the waits that use it.
//!
//! The mark is the **kernel's**: `socket_set_watermark` makes the end's READABLE rise only once that many bytes are queued, or the stream has ended, or the writer can
//! put no more in (`SockBuf::readable_with`). So `poll`, `select` and `epoll` follow it with no help from here, and so does every holder of the end. What the library adds
//! is Linux's blocking `recv`: it waits until `min(lowat, len)` bytes are queued before it takes them ([`wait_queued`]), and `recv(MSG_PEEK | MSG_WAITALL)` waits for
//! the whole `len` ([`wait_queued`] with the target `len`), which it does by **raising the mark to the target around the wait** and putting it back after (a guard,
//! so a signal, a timeout and an error put it back too). Nothing sleeps and nothing polls: the wait is for READABLE, which the kernel raises in the same step as the
//! write that makes the count.
//!
//! **What differs from Linux, by design:** a mark changed for a wait (raised by a peek-and-wait, lowered by a `recv` shorter than the mark) is seen by every other holder of the
//! end while the wait lasts (their `poll` says readable at the changed figure); it is put back by a guard, so a signal, a timeout and an error put it back, but a process killed
//! during the wait, a handler that leaves by `siglongjmp` and a `SO_RCVLOWAT` set by another holder during the wait leave the mark as the wait made it or put back a stale one.
//! The kernel's mark is the end's, not a waiter's: a per-waiter threshold is the owner's question (D-T410-WAIT).

use core::ffi::c_int;

/// Does the SOCKET topic say the stream has ended for this end's reader (the peer shut its write side or is gone)?
fn ended(rec: &rt::abi::info::SocketInfo) -> bool {
    rec.shutdown & rt::abi::info::socket_shutdown::READ != 0
}

/// Puts an end's mark back as it was when dropped.
struct Restore {
    h: u64,
    old: u64,
}

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = rt::sys::socket_set_watermark(self.h, self.old);
    }
}

/// Block until `target` bytes of end `h` are queued, or its stream has ended, or its writer can put no more in. `wait` is the caller's one wait for the end's READABLE,
/// PEER_CLOSED or WRITE_CLOSED (its deadline, its handlers and its other bindings: `Err` is the errno the call fails with); `blocking` says whether the call may wait at all (`O_NONBLOCK`,
/// `MSG_DONTWAIT`: a call that may not takes what is there, as Linux's does). With `target` at most 1 nothing waits
///
/// `Ok(true)`: it waited, or the target is queued (the caller reads next); `Ok(false)`: nothing to add (the target is queued, the stream ended, the call may not wait, or the mark is 1: the caller's own read and wait
/// are right). Used for the wait before a read **and** for every wait after a read that found nothing (another reader may have taken the bytes, or a `MSG_WAITALL` is part way), so
/// the wait is never for a mark higher than what the call needs.
///
/// `all` is `MSG_WAITALL` of a peek: the target is the whole `len`. Without it the target is `min(lowat, len)`, Linux's `sock_rcvlowat`. A target that is not the end's own
/// mark is made the mark for the length of the wait.
pub(crate) fn wait_queued(
    h: u64,
    len: usize,
    all: bool,
    blocking: &mut dyn FnMut() -> bool,
    wait: &mut dyn FnMut() -> Result<(), c_int>,
) -> Result<bool, c_int> {
    if len == 0 {
        return Ok(false);
    }
    let Ok(rec) = rt::sys::socket_record(h) else {
        return Ok(false);
    };
    let mark = (rec.watermark.max(1)) as usize;
    // (a mark of 1 and no `all`: the end's own READABLE is the wait the caller makes, with nothing to add)
    if mark <= 1 && !all {
        return Ok(false);
    }
    let len = len.min(rt::abi::limits::SOCKET_IO_MAX);
    let target = if all { len } else { len.min(mark) };
    // (`blocking` is asked only now, when a wait is the question: for a description another process shares it costs a system call)
    // (the target is queued already: `Ok(true)`, so a caller that came here after a read found nothing reads again and does not wait for a mark above what it needs)
    if rec.queued as usize >= target {
        return Ok(true);
    }
    if ended(&rec) || !blocking() {
        return Ok(false);
    }
    let _back = if target != mark {
        // (a target below the mark, a `recv` of one byte with a mark of five, lowers it for the wait: the caller's own wait would be for the mark)
        if rt::sys::socket_set_watermark(h, target as u64).status != 0 {
            return Ok(false);
        }
        Some(Restore {
            h,
            old: mark as u64,
        })
    } else {
        None
    };
    // (one wait, not a loop: it ends on READABLE (the target queued, or the end, or a writer that is stuck), PEER_CLOSED, WRITE_CLOSED or a binding of the caller's own
    // (`SHUT_RD`); whatever ended it, the caller's read takes what is there and says what it finds)
    wait().map(|()| true)
}

/// `setsockopt(SO_RCVLOWAT)` on end `h`: Linux treats a value below 1 as 1.
pub(crate) fn set(h: u64, bytes: i32) -> Result<(), c_int> {
    let r = rt::sys::socket_set_watermark(h, u64::from(bytes.max(1) as u32));
    if r.status == 0 {
        Ok(())
    } else {
        Err(22)
    }
}

/// `getsockopt(SO_RCVLOWAT)` of end `h`: the kernel's mark, which is every holder's.
pub(crate) fn get(h: u64) -> i32 {
    rt::sys::socket_record(h).map_or(1, |r| r.watermark.max(1).min(i32::MAX as u64) as i32)
}
