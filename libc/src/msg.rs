//! `sendmsg`, `recvmsg`, `sendmmsg` and `recvmmsg` (SKT4): the vectored socket calls, each a loop over the one-message calls of `socket.rs` (`send_fd`, `recv_fd`), which move a
//! message's segments in one `socket_writev` or `socket_readv`. **Ancillary data** (SKT8) is `SCM_RIGHTS` over AF_UNIX (`unixrights.rs`, `unixshim::streamrights`): a `sendmsg` whose control
//! holds one sends the descriptors with the message, and a `recvmsg` with room for them installs them. `SCM_CREDENTIALS` must say the sender's own numbers (else `EPERM`) and is vouched
//! for by the process server (`peercred.rs`). Any other control message of `SOL_SOCKET` is `EINVAL`, and a `recvmsg` of another socket returns `msg_controllen` 0. `readv` and `writev` are in `search.rs`.

use crate::errno;
use crate::socket::{
    addr_in, put_addr, recv_fd, send_fd, RecvInfo, MSG_DONTWAIT, MSG_TRUNC, MSG_WAITFORONE,
};
use core::ffi::{c_int, c_void};
use sockshim::errno::*;

/// `struct msghdr` (Linux, LP64).
#[repr(C)]
pub struct MsgHdr {
    pub(crate) msg_name: *mut c_void,
    pub(crate) msg_namelen: u32,
    pub(crate) msg_iov: *mut [u64; 2],
    pub(crate) msg_iovlen: usize,
    pub(crate) msg_control: *mut c_void,
    pub(crate) msg_controllen: usize,
    pub(crate) msg_flags: c_int,
}

/// `struct mmsghdr`.
#[repr(C)]
pub struct MMsgHdr {
    pub(crate) msg_hdr: MsgHdr,
    pub(crate) msg_len: u32,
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
    // (the control messages: `SCM_RIGHTS` of descriptors and `SCM_CREDENTIALS`, which another kind of socket does not know)
    let mut cred = false;
    if !m.msg_control.is_null() && m.msg_controllen != 0 {
        // (a length no slice can have is `EINVAL`, as Linux's `msg_controllen` bound is)
        if m.msg_controllen > isize::MAX as usize {
            return failn(EINVAL);
        }
        let ctl = core::slice::from_raw_parts(m.msg_control as *const u8, m.msg_controllen);
        let fds = match unixshim::rights::parse_control(ctl) {
            Ok(fds) => fds,
            Err(e) => return failn(e),
        };
        if let Some(said) = unixshim::rights::control_creds(ctl) {
            if crate::fd::unix_of(fd).is_none() {
                return failn(EINVAL);
            }
            // (a sender says only what it is: another's numbers are refused)
            if said != crate::peercred::ucred(crate::sig::getpid() as u32) {
                return failn(1); // (EPERM)
            }
            cred = true;
        }
        if !fds.is_empty() {
            return crate::unixrights::sendmsg(
                fd,
                iov,
                flags,
                m.msg_name,
                m.msg_namelen,
                &fds,
                cred,
            );
        }
    }
    if let Some(u) = crate::fd::unix_of(fd) {
        if !u.is_connected_stream() {
            let with = crate::unix::Ancillary { rights: None, cred };
            return crate::unix::send_msg_ancillary(
                &u,
                iov,
                flags,
                m.msg_name,
                m.msg_namelen,
                with,
            );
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

/// `MSG_CTRUNC`: the control data was cut.
const MSG_CTRUNC: c_int = 8;
/// `MSG_CMSG_CLOEXEC`: the descriptors of an `SCM_RIGHTS` message are close-on-exec.
const MSG_CMSG_CLOEXEC: c_int = 0x4000_0000;

/// What a `recvmsg` gives of the control: the descriptors of `rights` installed (as many as the buffer holds, `MSG_CTRUNC` for the rest) as one `SCM_RIGHTS` message, `msg_controllen` the bytes
/// of it. `cut`: a `MSG_PEEK` met rights, which stay queued and are not given. A message that had rights and no room for them closes them and says `MSG_CTRUNC`, as Linux does.
unsafe fn give_control(
    m: &mut MsgHdr,
    creds: Option<[u32; 3]>,
    rights: Option<crate::unixrights::Bundle>,
    cut: bool,
    flags: c_int,
) {
    let room = if m.msg_control.is_null() {
        0
    } else {
        m.msg_controllen
    };
    m.msg_controllen = 0;
    let mut cut = cut;
    // (the credentials first, as Linux's `scm_recv` puts them, and the descriptors in what is left)
    let mut before = 0;
    if let Some(c) = creds {
        let out = if room == 0 {
            &mut [][..]
        } else {
            core::slice::from_raw_parts_mut(m.msg_control as *mut u8, room)
        };
        let (used, c) = unixshim::rights::write_creds(out, c);
        before = used;
        cut |= c;
        m.msg_controllen = used;
    }
    let room = room - before;
    if let Some(b) = rights {
        let (fds, c) =
            crate::bundle::receive_rights(b.into_raw(), room, flags & MSG_CMSG_CLOEXEC != 0);
        cut |= c;
        if !fds.is_empty() {
            let used = unixshim::rights::plan_control(room, fds.len()).used;
            let out = core::slice::from_raw_parts_mut((m.msg_control as *mut u8).add(before), used);
            unixshim::rights::write_control(out, &fds);
            m.msg_controllen = before + used;
        }
    }
    if cut {
        m.msg_flags |= MSG_CTRUNC;
    }
}

unsafe fn recv_one(fd: c_int, m: &mut MsgHdr, flags: c_int) -> isize {
    let iov = match segments(m) {
        Ok(v) => v,
        Err(e) => return failn(e),
    };
    if let Some(u) = crate::fd::unix_of(fd) {
        if !u.is_connected_stream() {
            let (r, info) =
                crate::unix::recv_msg_full(&u, iov, flags, m.msg_name, &mut m.msg_namelen);
            if r >= 0 {
                m.msg_flags = if info.truncated { MSG_TRUNC } else { 0 };
                // (the sender's own word where its message carried one, else the connection's)
                let creds = u.passes_cred().then(|| match info.sender {
                    0 => u.peer_cred(),
                    p => crate::peercred::ucred(p),
                });
                give_control(m, creds, info.rights, info.cut, flags);
            }
            return r;
        }
        // (a connected stream: its rights come with the bytes, in the socket)
        let room = if m.msg_control.is_null() {
            0
        } else {
            m.msg_controllen
        };
        if let Some((r, got)) = crate::unixrights::recvmsg(fd, iov, flags, room) {
            if r >= 0 {
                m.msg_flags = 0;
                m.msg_namelen = 0;
                let creds = (r > 0 && u.passes_cred()).then(|| u.peer_cred());
                give_control(m, creds, got.rights, got.cut, flags);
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
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if msg.is_null() {
        return failn(EFAULT);
    }
    send_one(fd, &*msg, flags)
}

#[no_mangle]
pub unsafe extern "C" fn recvmsg(fd: c_int, msg: *mut MsgHdr, flags: c_int) -> isize {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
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
    let _entry = crate::sig::enter();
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
    let _entry = crate::sig::enter();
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
