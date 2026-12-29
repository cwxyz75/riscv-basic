//! The low-water mark of a stream socket's receive end (`SO_RCVLOWAT`, T410) and the waits that use it.
//!
//! The mark is the **kernel's**, and a setting of the end: `socket_set_watermark` (written only by `setsockopt(SO_RCVLOWAT)`) makes the end's READABLE rise only once that many
//! bytes are queued, or the stream has ended, or the writer can put no more in (`SockBuf::readable_with`). So `poll`, `select` and `epoll` follow it with no help from here, and so
//! does every holder of the end. What the library adds is Linux's blocking `recv`: it waits until `min(lowat, len)` bytes are queued before it takes them ([`wait_queued`]), and
//! `recv(MSG_PEEK | MSG_WAITALL)` waits for the whole `len`. **A wait carries its own byte count (D32):** `object_wait_bytes`, or a port binding with `BYTES`, which the kernel
//! evaluates for that waiter alone ("at least `n` queued, or the stream has ended, or the peer can add no more"). So a wait is never a write to the end: nothing is raised or
//! lowered around it, there is nothing to put back, and a process killed in the wait, a handler that leaves by `siglongjmp` and a `SO_RCVLOWAT` set by another holder during the
//! wait change nothing for anyone. Nothing sleeps and nothing polls: the wait is for READABLE, which the kernel raises in the same step as the write that makes the count.
//!
//! The library reads neither the mark nor the queue: a count flagged `CAPPED` is `min(len, mark)` as the kernel judges it, so a `SO_RCVLOWAT` another holder sets during the wait is
//! seen by it (the change re-judges every waiter).

use core::ffi::c_int;

/// The wait of a blocking `recv` before it reads (and after a read that found nothing): `wait` is the caller's one wait for the end's READABLE, PEER_CLOSED or WRITE_CLOSED (its
/// deadline, its handlers and its other bindings), **for READABLE as the count it is given** (D32: the count rides on the wait, `object_wait_bytes` or a port binding with `BYTES`;
/// the end's mark is not touched): `Err` is the errno the call fails with. `blocking` says whether the call may wait at all (`O_NONBLOCK`, `MSG_DONTWAIT`: a call that may not takes what
/// is there, as Linux's does). **The library needs neither the mark nor the bytes queued:** without `all` the count is `len` **capped by the kernel at the end's mark**
/// (`waitcore::CAPPED`: the threshold is `min(len, mark)`, Linux's `sock_rcvlowat`, as the mark stands when the wait is looked at), and with `all` (`MSG_WAITALL` of a peek) it is
/// the whole `len`, uncapped. A kernel that finds the threshold already met answers the wait at once.
///
/// `Ok(true)`: it waited (the caller reads next); `Ok(false)`: nothing to add (a `len` of 0, or the call may not wait). Used for the wait before a read **and** for every wait after a read that found nothing (another reader may have taken the bytes, or a `MSG_WAITALL` is part
/// way), so the wait is never for a mark higher than what the call needs.
pub(crate) fn wait_queued(
    len: usize,
    all: bool,
    blocking: &mut dyn FnMut() -> bool,
    wait: &mut dyn FnMut(u64) -> Result<(), c_int>,
) -> Result<bool, c_int> {
    let len = len.min(rt::abi::limits::SOCKET_IO_MAX);
    // (nothing asked for: nothing to wait for. A `len` of 1 still waits with its count: the end's own READABLE is `fill >= mark`, which is more than `min(1, mark)` when the mark is above 1)
    if len == 0 {
        return Ok(false);
    }
    // (`blocking` is asked only now, when a wait is the question: for a description another process shares it costs a system call)
    if !blocking() {
        return Ok(false);
    }
    // (one wait, not a loop: it ends on READABLE (the count queued, or the end, or a writer that is stuck), PEER_CLOSED, WRITE_CLOSED or a binding of the caller's own
    // (`SHUT_RD`); whatever ended it, the caller's read takes what is there and says what it finds. The count is the wait's: a process killed in it, or a handler that leaves
    // by `siglongjmp`, leaves nothing behind)
    wait(need_of(len, all)).map(|()| true)
}

/// The wait **before** the first read ([`wait_queued`] when the call is for more than 1 byte). A call for 1 byte (or none) reads first: a byte queued is a byte taken whatever the
/// mark (Linux's `min(SO_RCVLOWAT, 1)`), so a call that finds its byte makes no system call for a wait; one that finds nothing waits **with its count** through [`wait_queued`], as
/// every wait after a read that found nothing does (the end's own READABLE would wait for the whole mark).
pub(crate) fn wait_queued_first(
    len: usize,
    all: bool,
    may_wait: Option<bool>,
    probe: &mut dyn FnMut(u64) -> bool,
    blocking: &mut dyn FnMut() -> bool,
    wait: &mut dyn FnMut(u64) -> Result<(), c_int>,
) -> Result<bool, c_int> {
    // (`may_wait` is what the description's own word says for nothing: `Some(false)` for a call that may not wait (`O_NONBLOCK`, `MSG_DONTWAIT`), which then pays no probe, as a
    // nonblocking read of any length is one system call; `None` when asking costs one (a description another process holds))
    if len <= 1 || may_wait == Some(false) {
        return Ok(false);
    }
    // (a call that finds its count already queued pays one probe, which sleeps never and needs neither the description's flags (a system call when another process holds it) nor
    // the wait on the whole set of objects)
    if probe(need_of(len, all)) {
        return Ok(true);
    }
    wait_queued(len, all, blocking, wait)
}

/// The count of a wait for `len` bytes: `len` capped by the kernel at the end's mark, or the whole `len` with `all`.
fn need_of(len: usize, all: bool) -> u64 {
    len.min(rt::abi::limits::SOCKET_IO_MAX) as u64 | if all { 0 } else { waitcore::CAPPED }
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
