//! `sendmsg`, `recvmsg`, `sendmmsg` and `recvmmsg` (SKT4): the vectored socket calls, each a loop over the one-message calls of `socket.rs` (`send_fd`, `recv_fd`), which move a
//! message's segments in one `socket_writev` or `socket_readv`. **No ancillary data until SKT8**: a `recvmsg` returns `msg_controllen` 0, and a `sendmsg` with control data is
//! `EINVAL`, as Linux's is for a control message it does not know. `readv` and `writev` are in `search.rs`.

use crate::errno;
use crate::socket::{
    addr_in, put_addr, recv_fd, send_fd, RecvInfo, MSG_DONTWAIT, MSG_TRUNC, MSG_WAITFORONE,
};
use core::ffi::{c_int, c_void};
use sockshim::errno::*;

/// `struct msghdr` (Linux, LP64).
#[repr(C)]
pub struct MsgHdr {
    msg_name: *mut c_void,
    msg_namelen: u32,
    msg_iov: *mut [u64; 2],
    msg_iovlen: usize,
    msg_control: *mut c_void,
    msg_controllen: usize,
    msg_flags: c_int,
}

/// `struct mmsghdr`.
#[repr(C)]
pub struct MMsgHdr {
    msg_hdr: MsgHdr,
    msg_len: u32,
}

/// `UIO_MAXIOV`: the most segments of one message.
const IOV_MAX: usize = 1024;

fn failn(e: c_int) -> isize {
    errno::set(e);
    -1
}

/// The segments of `m`, or the errno that refuses them (`EMSGSIZE` for more than 1,024, as Linux's `sendmsg` and `recvmsg` say).
unsafe fn segments<'a>(m: &MsgHdr) -> Result<&'a [[u64; 2]], c_int> {
    if m.msg_iovlen > IOV_MAX {
        return Err(EMSGSIZE);
    }
    if m.msg_iovlen == 0 {
        return Ok(&[]);
    }
    if m.msg_iov.is_null() {
        return Err(EFAULT);
    }
    Ok(core::slice::from_raw_parts(m.msg_iov, m.msg_iovlen))
}

unsafe fn send_one(fd: c_int, m: &MsgHdr, flags: c_int) -> isize {
    let iov = match segments(m) {
        Ok(v) => v,
        Err(e) => return failn(e),
    };
    // (control data is SKT8's: a message that carries some is refused, as Linux refuses one it does not know)
    if !m.msg_control.is_null() && m.msg_controllen != 0 {
        return failn(EINVAL);
    }
    if let Some(u) = crate::fd::unix_of(fd) {
        if !u.is_connected_stream() {
            return crate::unix::send_msg(&u, iov, flags, m.msg_name, m.msg_namelen);
        }
    }
    let to = if m.msg_name.is_null() || m.msg_namelen == 0 {
        None
    } else if crate::fd::is_pair(fd) {
        // (a stream's end takes no address)
        return failn(EISCONN);
    } else {
        match addr_in(m.msg_name, m.msg_namelen) {
            Ok(a) => Some(a),
            Err(e) => return failn(e),
        }
    };
    send_fd(fd, iov, flags, to)
}

unsafe fn recv_one(fd: c_int, m: &mut MsgHdr, flags: c_int) -> isize {
    let iov = match segments(m) {
        Ok(v) => v,
        Err(e) => return failn(e),
    };
    if let Some(u) = crate::fd::unix_of(fd) {
        if !u.is_connected_stream() {
            let (r, truncated) =
                crate::unix::recv_msg(&u, iov, flags, m.msg_name, &mut m.msg_namelen);
            if r >= 0 {
                m.msg_flags = if truncated { MSG_TRUNC } else { 0 };
                m.msg_controllen = 0;
            }
            return r;
        }
    }
    let mut info = RecvInfo::default();
    let r = recv_fd(fd, iov, flags, &mut info);
    if r < 0 {
        return r;
    }
    m.msg_flags = if info.truncated { MSG_TRUNC } else { 0 };
    // (the source of a datagram; a stream's end has none: 0)
    match info.from {
        Some(a) if !m.msg_name.is_null() => put_addr(m.msg_name, &mut m.msg_namelen, a),
        _ => m.msg_namelen = 0,
    }
    m.msg_controllen = 0;
    r
}

#[no_mangle]
pub unsafe extern "C" fn sendmsg(fd: c_int, msg: *const MsgHdr, flags: c_int) -> isize {
    if msg.is_null() {
        return failn(EFAULT);
    }
    send_one(fd, &*msg, flags)
}

#[no_mangle]
pub unsafe extern "C" fn recvmsg(fd: c_int, msg: *mut MsgHdr, flags: c_int) -> isize {
    if msg.is_null() {
        return failn(EFAULT);
    }
    recv_one(fd, &mut *msg, flags)
}

/// `sendmmsg`: the messages one after the other; an error after the first ends the call with the count so far.
#[no_mangle]
pub unsafe extern "C" fn sendmmsg(
    fd: c_int,
    msgvec: *mut MMsgHdr,
    vlen: u32,
    flags: c_int,
) -> c_int {
    if vlen == 0 {
        return 0;
    }
    if msgvec.is_null() {
        errno::set(EFAULT);
        return -1;
    }
    let vlen = (vlen as usize).min(IOV_MAX);
    for i in 0..vlen {
        let m = &mut *msgvec.add(i);
        let r = send_one(fd, &m.msg_hdr, flags);
        if r < 0 {
            return if i > 0 { i as c_int } else { -1 };
        }
        m.msg_len = r as u32;
    }
    vlen as c_int
}

/// `recvmmsg`: the messages one after the other. Without `MSG_WAITFORONE` each waits as `recvmsg` does, so the call returns when `vlen` have come; with it, only the first waits. An
/// error after the first ends the call with the count so far (the error is not kept for the next call, as Linux keeps it: the next receive finds it again). `timeout` is looked at
/// between messages, as Linux looks at it: a receive that waits does not end for it.
#[no_mangle]
pub unsafe extern "C" fn recvmmsg(
    fd: c_int,
    msgvec: *mut MMsgHdr,
    vlen: u32,
    flags: c_int,
    timeout: *const crate::fd::Timespec,
) -> c_int {
    if vlen == 0 {
        return 0;
    }
    if msgvec.is_null() {
        errno::set(EFAULT);
        return -1;
    }
    let deadline = if timeout.is_null() {
        u64::MAX
    } else {
        let t = &*timeout;
        if t.tv_sec < 0 || !(0..1_000_000_000).contains(&t.tv_nsec) {
            errno::set(EINVAL);
            return -1;
        }
        let ms = (t.tv_sec as u64)
            .saturating_mul(1000)
            .saturating_add((t.tv_nsec as u64).div_ceil(1_000_000));
        rt::sys::clock_get().saturating_add(ms)
    };
    let vlen = (vlen as usize).min(IOV_MAX);
    let mut flags = flags;
    for i in 0..vlen {
        let m = &mut *msgvec.add(i);
        let r = recv_one(fd, &mut m.msg_hdr, flags);
        if r < 0 {
            return if i > 0 { i as c_int } else { -1 };
        }
        m.msg_len = r as u32;
        if flags & MSG_WAITFORONE != 0 {
            flags |= MSG_DONTWAIT;
        }
        if rt::sys::clock_get() >= deadline {
            return (i + 1) as c_int;
        }
    }
    vlen as c_int
}
