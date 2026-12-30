//! `SCM_RIGHTS` over AF_UNIX (SKT8, OD392, OD408; S9-SPEC 9.2): the **control messages** of passing descriptors, with no machine under them. Where a stream's rights are in its bytes, and what a
//! sender and a receiver do with them, is [`crate::streamrights`] (OD464: the rights ride in the socket, there is no side channel).
//!
//! * **What is sent** is one descriptor bundle (DSC2): a channel that holds the records and handles of every descriptor, so up to [`SCM_MAX_FD`] descriptors are **one** handle.
//! * **Control messages** (`struct cmsghdr`): [`parse_control`] reads the ones a `sendmsg` carries, [`plan_control`] and [`write_control`] make the one a `recvmsg` gives.
use crate::errno::{EINVAL, ENOMEM};
use alloc::vec::Vec;

/// Linux's `SCM_MAX_FD`: the most descriptors one message carries.
pub const SCM_MAX_FD: usize = 253;
pub const SOL_SOCKET: i32 = 1;
pub const SCM_RIGHTS: i32 = 1;
pub const SCM_CREDENTIALS: i32 = 2;
/// `sizeof(struct cmsghdr)` on LP64.
pub const CMSG_HDR: usize = 16;

const fn align8(n: usize) -> usize {
    (n + 7) & !7
}

// ---------------------------------------------------------------------------------------------------------- control messages

/// The descriptor numbers of the `SCM_RIGHTS` messages in `ctl` (the control buffer of a `sendmsg`), in order. Linux's `__scm_send`: a message of another level is skipped, one of
/// `SOL_SOCKET` that is neither `SCM_RIGHTS` nor a whole `SCM_CREDENTIALS` is `EINVAL`, so is a length that is wrong or a count
/// past [`SCM_MAX_FD`].
pub fn parse_control(ctl: &[u8]) -> Result<Vec<i32>, i32> {
    let mut fds: Vec<i32> = Vec::new();
    let mut at = 0usize;
    while at + CMSG_HDR <= ctl.len() {
        let len = u64::from_ne_bytes(ctl[at..at + 8].try_into().map_err(|_| EINVAL)?) as usize;
        let level = i32::from_ne_bytes(ctl[at + 8..at + 12].try_into().map_err(|_| EINVAL)?);
        let kind = i32::from_ne_bytes(ctl[at + 12..at + 16].try_into().map_err(|_| EINVAL)?);
        if len < CMSG_HDR || len > ctl.len() - at {
            return Err(EINVAL);
        }
        if level == SOL_SOCKET && kind == SCM_CREDENTIALS {
            // (a `struct ucred`: what it says is [`control_creds`]'s)
            if len != CMSG_HDR + UCRED {
                return Err(EINVAL);
            }
        } else if level == SOL_SOCKET {
            if kind != SCM_RIGHTS {
                return Err(EINVAL);
            }
            let data = &ctl[at + CMSG_HDR..at + len];
            if !data.len().is_multiple_of(4) || fds.len() + data.len() / 4 > SCM_MAX_FD {
                return Err(EINVAL);
            }
            if fds.try_reserve(data.len() / 4).is_err() {
                return Err(ENOMEM);
            }
            let (words, _) = data.as_chunks::<4>();
            for c in words {
                fds.push(i32::from_ne_bytes(*c));
            }
        }
        at += align8(len);
    }
    Ok(fds)
}

/// The bytes of a `struct ucred`: `{pid, uid, gid}`.
pub const UCRED: usize = 12;

/// The `struct ucred` of the last `SCM_CREDENTIALS` message of `ctl`, which [`parse_control`] has taken.
pub fn control_creds(ctl: &[u8]) -> Option<[u32; 3]> {
    let mut found = None;
    let mut at = 0usize;
    while at + CMSG_HDR <= ctl.len() {
        let len = u64::from_ne_bytes(ctl[at..at + 8].try_into().ok()?) as usize;
        if len < CMSG_HDR || len > ctl.len() - at {
            break;
        }
        let level = i32::from_ne_bytes(ctl[at + 8..at + 12].try_into().ok()?);
        let kind = i32::from_ne_bytes(ctl[at + 12..at + 16].try_into().ok()?);
        if level == SOL_SOCKET && kind == SCM_CREDENTIALS && len == CMSG_HDR + UCRED {
            let word = |i: usize| {
                let b = &ctl[at + CMSG_HDR + 4 * i..at + CMSG_HDR + 4 * i + 4];
                b.try_into().map(u32::from_ne_bytes).ok()
            };
            found = Some([word(0)?, word(1)?, word(2)?]);
        }
        at += align8(len);
    }
    found
}

/// Write the `SCM_CREDENTIALS` message of `ucred` into `out`: the bytes it takes of the buffer, and whether it was cut (`MSG_CTRUNC`; a cut
/// one is not written).
pub fn write_creds(out: &mut [u8], ucred: [u32; 3]) -> (usize, bool) {
    let len = CMSG_HDR + UCRED;
    if out.len() < len {
        return (0, true);
    }
    out[..8].copy_from_slice(&(len as u64).to_ne_bytes());
    out[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    out[12..16].copy_from_slice(&SCM_CREDENTIALS.to_ne_bytes());
    for (i, w) in ucred.iter().enumerate() {
        out[CMSG_HDR + 4 * i..CMSG_HDR + 4 * i + 4].copy_from_slice(&w.to_ne_bytes());
    }
    (align8(len).min(out.len()), false)
}

/// What a `recvmsg` with `room` bytes of control buffer does with `have` descriptors that arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlPlan {
    /// How many descriptors are installed (the rest are closed).
    pub fit: usize,
    /// The bytes of the buffer used: the new `msg_controllen`.
    pub used: usize,
    /// `MSG_CTRUNC`: some descriptors (or all) did not fit.
    pub truncated: bool,
}

/// Linux's `scm_detach_fds`: `(room - sizeof(cmsghdr)) / sizeof(int)` descriptors fit; none fit, or too few, is `MSG_CTRUNC`.
pub fn plan_control(room: usize, have: usize) -> ControlPlan {
    if have == 0 {
        return ControlPlan {
            fit: 0,
            used: 0,
            truncated: false,
        };
    }
    let fit = if room > CMSG_HDR {
        ((room - CMSG_HDR) / 4).min(have)
    } else {
        0
    };
    ControlPlan {
        fit,
        used: if fit == 0 {
            0
        } else {
            align8(CMSG_HDR + 4 * fit).min(room)
        },
        truncated: fit < have,
    }
}

/// The `SCM_RIGHTS` message of `fds`, into the start of `out` (which has room for it: [`plan_control`]).
pub fn write_control(out: &mut [u8], fds: &[i32]) {
    let len = CMSG_HDR + 4 * fds.len();
    out[..8].copy_from_slice(&(len as u64).to_ne_bytes());
    out[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    out[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
    for (i, fd) in fds.iter().enumerate() {
        out[CMSG_HDR + 4 * i..CMSG_HDR + 4 * i + 4].copy_from_slice(&fd.to_ne_bytes());
    }
    // (the padding of the message's last int to its 8: zero)
    let end = align8(len).min(out.len());
    for b in &mut out[len..end] {
        *b = 0;
    }
}
