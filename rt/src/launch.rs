//! The client side of the launcher protocol (S4-SPEC section 6): ask the launcher service to start
//! a program that lives in a VMO.

extern crate alloc;

use crate::rpc;
use crate::sys;
use abi::rights::Rights;
use abi::status::Status;
use alloc::vec::Vec;
use proto::launch;
use proto::startup::Startup;

/// How long to wait for the launcher's answer (ticks).
const ANSWER_TIMEOUT: u64 = 30_000;

/// What a start gives its asker (AVR4): the program's process and its job.
#[derive(Debug, PartialEq, Eq)]
pub struct Launched {
    /// The process handle (rights: WAIT, INSPECT, KILL, SUSPEND, DUPLICATE, TRANSFER).
    pub proc: u64,
    /// The program's job, duplicated with MANAGE and TRANSFER only: the asker names it as the payer of what it reads on the program's behalf (a request's strings,
    /// `crate::aread`), and **closes it when the program is reaped**.
    pub job: u64,
}

/// Start the ELF at `offset`..`offset + len` of `image_vmo` with `startup`, forwarding `forward`
/// (the handles `startup` refers to, which move to the launcher). `txid` identifies the request.
/// Returns the process handle and the program's job ([`Launched`]), or the
/// launcher's status (negative; a kernel status or a `proto::file::status` value). The request is one `channel_call`; the channel must
/// have no other request of this process under way. `processes` is how many processes the program's job may
/// hold (OD247; 0 is none of its own: the parent's limits apply).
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
) -> Result<Launched, i32> {
    // (LLIM3: strings over the inline limit go in a VMO of ours, which travels with the other handles: the launcher forwards it and never reads it)
    let (startup_bytes, fwd) = crate::startup::pack(startup, forward.to_vec(), 0)?;
    let req = launch::Spawn {
        txid,
        image_offset: offset,
        image_len: len,
        processes,
        startup: &startup_bytes,
    }
    .encode()
    .map_err(|_| {
        close_extra(forward, &fwd);
        -4
    })?;
    // The launcher needs its own handle to the image (ours stays ours).
    let d = sys::handle_duplicate(image_vmo, Rights::SAME.0);
    if d.status != 0 {
        close_extra(forward, &fwd);
        return Err(d.status);
    }
    let mut hs: Vec<u64> = Vec::with_capacity(1 + fwd.len());
    hs.push(d.a1 as u64);
    hs.extend_from_slice(&fwd);
    // A reply to an earlier request (one that arrived after its caller gave up) is discarded, with
    // the process handle it may carry (closing the last handle to a started process ends it).
    rpc::discard_queued(ch, &mut [0u8; 16]);
    // Unanswered at the half of the time, the request is sent again, once, with the same id, the retry mark and no handles (they
    // went with the first): the launcher answers a spawn it already did with the first outcome and starts nothing twice (OD189).
    let start = sys::clock_get();
    let mut buf = [0u8; 16];
    let mut h = [0u64; launch::REPLY_HANDLES];
    let mut r = rpc::call(ch, &req, &hs, &mut buf, &mut h, start + ANSWER_TIMEOUT / 2);
    if r == Err(Status::TimedOut.code()) {
        let again = proto::retry::marked(&req);
        r = rpc::call(ch, &again, &[], &mut buf, &mut h, start + ANSWER_TIMEOUT);
    }
    let (len, nhandles) = match r {
        Ok(x) => x,
        Err(e) => {
            sys::handle_close(d.a1 as u64);
            close_extra(forward, &fwd);
            return Err(e);
        }
    };
    let close_handles = || {
        for &x in &h[..nhandles] {
            sys::handle_close(x);
        }
    };
    match launch::decode_reply(&buf[..len]) {
        Some((id, 0)) if id == txid && nhandles == launch::reply_handles(0) => Ok(Launched {
            proc: h[0],
            job: h[1],
        }),
        Some((id, status)) if id == txid && status != 0 && nhandles == 0 => {
            close_handles();
            Err(status)
        }
        _ => {
            close_handles();
            Err(-4)
        }
    }
}

/// Close the handle `pack` added (the strings' VMO), if there is one: the caller's own `forward` handles stay as `spawn_via` has always left them.
fn close_extra(forward: &[u64], packed: &[u64]) {
    if let Some(&h) = packed.get(forward.len()) {
        sys::handle_close(h);
    }
}
