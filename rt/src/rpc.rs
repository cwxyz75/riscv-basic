//! One request and its reply on a channel, by `channel_call`: one system call, the thread that reads the request runs at the caller's
//! priority while the call lasts (DC1), and the kernel picks the reply by the request's transaction id (its first four bytes), so
//! replies to other callers of the same channel stay queued for them.

use crate::sys;
use abi::status::Status;

/// Send `req` with the handles `send` and wait until `deadline` (milliseconds on the `clock_get` clock) for the reply: its length and
/// handle count, in `rep` and `got`. An error leaves a handle of `send` either still the caller's (the request did not go) or a value
/// that names nothing (it went): closing it is right in both cases, a handle value being never used again.
pub(crate) fn call(
    ch: u64,
    req: &[u8],
    send: &[u64],
    rep: &mut [u8],
    got: &mut [u64],
    deadline: u64,
) -> Result<(usize, usize), i32> {
    let args = crate::CallArgs {
        req_bytes: req.as_ptr() as u64,
        req_handles: send.as_ptr() as u64,
        req_nbytes: req.len() as u32,
        req_nhandles: send.len() as u32,
        rep_bytes: rep.as_mut_ptr() as u64,
        rep_handles: got.as_mut_ptr() as u64,
        rep_max_bytes: rep.len() as u32,
        rep_max_handles: got.len() as u32,
        deadline,
    };
    let r = sys::channel_call(ch, &args);
    if r.status != 0 {
        return Err(r.status);
    }
    Ok((r.a1, r.a2))
}

/// Whether a failed call gave up its wait: the request went and the reply may still arrive.
pub(crate) fn gave_up(status: i32) -> bool {
    status == Status::TimedOut.code() || status == Status::Interrupted.code()
}

/// Read and drop every message queued on a channel that has one user and no call under way, so that whatever is there is a late
/// reply to a call that gave up; the handles that came with it are closed. `buf` is at least as large as the largest reply.
/// Returns how many messages it dropped.
pub(crate) fn discard_queued(ch: u64, buf: &mut [u8]) -> u32 {
    let mut hs = [0u64; 4];
    let mut dropped = 0;
    loop {
        let r = sys::channel_read(ch, buf.as_mut_ptr(), buf.len(), hs.as_mut_ptr(), hs.len());
        if r.status == Status::Retry.code() {
            continue; // (AC6: nothing was taken: read again)
        }
        if r.status != 0 {
            return dropped;
        }
        dropped += 1;
        for &h in &hs[..r.a2.min(hs.len())] {
            sys::handle_close(h);
        }
    }
}
