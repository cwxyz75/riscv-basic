//! The client side of the launcher protocol (S4-SPEC section 6): ask the launcher service to start
//! a program that lives in a VMO.

extern crate alloc;

use crate::rpc;
use crate::sys;
use abi::rights::Rights;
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
    // One call, once (OD421): a launcher that does not answer in time leaves the outcome unknown, and the caller asks the launcher about the program it meant to start.
    let mut buf = [0u8; 16];
    let mut h = [0u64; launch::REPLY_HANDLES];
    let (len, nhandles) = match rpc::call(
        ch,
        &req,
        &hs,
        &mut buf,
        &mut h,
        sys::clock_get() + ANSWER_TIMEOUT,
    ) {
        Ok(x) => x,
        Err(e) => {
            sys::handle_close(d.a1 as u64);
            close_extra(forward, &fwd);
            return Err(e.status());
        }
    };
    let close_handles = || {
        for &x in &h[..nhandles] {
            sys::handle_close(x);
        }
    };
    match launch::decode_reply(&buf[..len]) {
        Some((_, 0)) if nhandles == launch::reply_handles(0) => Ok(Launched {
            proc: h[0],
            job: h[1],
        }),
        Some((_, status)) if status != 0 && nhandles == 0 => {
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
