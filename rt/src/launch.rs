//! The client side of the launcher protocol (S4-SPEC section 6): ask the launcher service to start
//! a program that lives in a VMO.

extern crate alloc;

use crate::sys;
use abi::rights::Rights;
use abi::signals;
use alloc::vec::Vec;
use proto::launch;
use proto::startup::Startup;

/// How long to wait for the launcher's answer (ticks).
const ANSWER_TIMEOUT: u64 = 30_000;

/// Start the ELF at `offset`..`offset + len` of `image_vmo` with `startup`, forwarding `forward`
/// (the handles `startup` refers to, which move to the launcher). `txid` identifies the request.
/// Returns the process handle (rights: WAIT, INSPECT, KILL, SUSPEND, DUPLICATE, TRANSFER), or the
/// launcher's status (negative; a kernel status or a `proto::file::status` value). `processes` is how many processes the program's job may
/// hold (OD247; 0 is the default, `launch::MAX_PROCESSES`, and the launcher clamps a larger count to it).
#[allow(clippy::too_many_arguments)]
pub fn spawn_via(
    ch: u64,
    image_vmo: u64,
    offset: u64,
    len: u64,
    startup: &Startup,
    forward: &[u64],
    txid: u32,
    processes: u16,
) -> Result<u64, i32> {
    let startup_bytes = startup.encode().map_err(|_| -4)?;
    let req = launch::Spawn {
        txid,
        image_offset: offset,
        image_len: len,
        processes,
        startup: &startup_bytes,
    }
    .encode()
    .map_err(|_| -4)?;
    // The launcher needs its own handle to the image (ours stays ours).
    let d = sys::handle_duplicate(image_vmo, Rights::SAME.0);
    if d.status != 0 {
        return Err(d.status);
    }
    let mut hs: Vec<u64> = Vec::with_capacity(1 + forward.len());
    hs.push(d.a1 as u64);
    hs.extend_from_slice(forward);
    let w = sys::channel_write(ch, req.as_ptr(), req.len(), hs.as_ptr(), hs.len());
    if w.status != 0 {
        sys::handle_close(d.a1 as u64);
        return Err(w.status);
    }
    // A reply to an earlier request (one that arrived after its caller gave up) is discarded, with
    // the process handle it may carry (closing the last handle to a started process ends it).
    // Unanswered at the half of the time, the request is sent again, once, with the same id, the retry mark and no handles (they
    // went with the first): the launcher answers a spawn it already did with the first outcome and starts nothing twice (OD189).
    let start = sys::clock_get();
    let deadline = start + ANSWER_TIMEOUT;
    let mut wait_until = start + ANSWER_TIMEOUT / 2;
    let mut retried = false;
    loop {
        let wait = sys::object_wait(ch, signals::READABLE | signals::PEER_CLOSED, wait_until);
        if wait.status != 0 {
            if !retried {
                retried = true;
                wait_until = deadline;
                let again = proto::retry::marked(&req);
                let w = sys::channel_write(ch, again.as_ptr(), again.len(), core::ptr::null(), 0);
                if w.status != 0 {
                    return Err(w.status);
                }
                continue;
            }
            return Err(wait.status);
        }
        let mut buf = [0u8; 16];
        let mut h = [0u64; 1];
        let r = sys::channel_read(ch, buf.as_mut_ptr(), buf.len(), h.as_mut_ptr(), h.len());
        if r.status != 0 {
            return Err(r.status);
        }
        let reply = launch::decode_reply(&buf[..r.a1]);
        let close_handles = || {
            for &x in &h[..r.a2] {
                sys::handle_close(x);
            }
        };
        match reply {
            Some((id, 0)) if id == txid && r.a2 == 1 => return Ok(h[0]),
            Some((id, status)) if id == txid && status != 0 => {
                close_handles();
                return Err(status);
            }
            Some((id, _)) if id != txid => close_handles(), // stale: keep waiting
            _ => {
                close_handles();
                return Err(-4);
            }
        }
    }
}
