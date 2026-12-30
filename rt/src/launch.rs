//! The client side of the launcher protocol (S4-SPEC section 6): ask the launcher service to start
//! a program that lives in a VMO.

use crate::rpc;
use crate::sys;
use abi::rights::Rights;
use abi::status::Status;
use falloc::{FVec, Reserved};
use proto::launch;
use proto::startup::Startup;

/// What a start gives its asker (AVR4): the program's process and its job.
#[derive(Debug, PartialEq, Eq)]
pub struct Launched {
    /// The process handle (rights: WAIT, INSPECT, KILL, SUSPEND, DUPLICATE, TRANSFER).
    pub proc: u64,
    /// The program's job, duplicated with MANAGE and TRANSFER only: the asker names it as the payer of what it reads on the program's behalf (a request's strings,
    /// `crate::aread`), and **closes it when the program is reaped**.
    pub job: u64,
    /// The PID the launcher bound the program with (0: the request carried no token).
    pub pid: u32,
}

/// Start the ELF at `offset`..`offset + len` of `image_vmo` with `startup`, forwarding `forward`
/// (the handles `startup` refers to, which move to the launcher). `txid` identifies the request.
/// Returns the process handle and the program's job ([`Launched`]), or the
/// launcher's status (negative; a kernel status or a `proto::file::status` value). The request is one `channel_call`; the channel must
/// have no other request of this process under way. `processes` is how many processes the program's job may
/// hold (OD247; 0 is none of its own: the parent's limits apply). `token` is the bind token of a `pidd` reservation (SGN6, 0: none): the launcher
/// binds the program with it before the program starts, and it is **consumed in every case**.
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
    token: u64,
) -> Result<Launched, i32> {
    let extra = if token != 0 {
        Extra::Token(token)
    } else {
        Extra::None
    };
    let r = send(
        ch, image_vmo, offset, len, startup, forward, txid, processes, extra,
    );
    // (a token that did not go is closed here; one that went names nothing)
    if r.is_err() && token != 0 {
        sys::handle_close(token);
    }
    r
}

/// [`spawn_via`] into the job `job` (MANAGE and TRANSFER; SGN9, an `exec`): no job is made and the program is bound to no PID. The job
/// handle is given away and answered back: in [`Launched::job`], or beside the refusal (0 if it was lost with the call).
#[allow(clippy::too_many_arguments)]
pub fn spawn_in_job(
    ch: u64,
    image_vmo: u64,
    offset: u64,
    len: u64,
    startup: &Startup,
    forward: &[u64],
    txid: u32,
    processes: u16,
    job: u64,
) -> Result<Launched, (i32, u64)> {
    let mut back = job;
    let extra = Extra::Job(&mut back);
    send(
        ch, image_vmo, offset, len, startup, forward, txid, processes, extra,
    )
    .map_err(|e| (e, back))
}

/// The handle between the image and the program's.
enum Extra<'a> {
    None,
    Token(u64),
    /// Taken (0) when it goes, and put back if it comes back.
    Job(&'a mut u64),
}

#[allow(clippy::too_many_arguments)]
fn send(
    ch: u64,
    image_vmo: u64,
    offset: u64,
    len: u64,
    startup: &Startup,
    forward: &[u64],
    txid: u32,
    processes: u16,
    mut extra: Extra,
) -> Result<Launched, i32> {
    let (token, in_job) = match &extra {
        Extra::None => (0, false),
        Extra::Token(t) => (*t, false),
        Extra::Job(j) => (**j, true),
    };
    // (LLIM3: strings over the inline limit go in a VMO of ours, which travels with the other handles: the launcher forwards it and never reads it)
    // (room for the strings' VMO handle `pack` may add is made here with the copy: `pack` then cannot refuse for want of it)
    let mut own: FVec<u64> = FVec::try_with_capacity(forward.len().saturating_add(1))
        .map_err(|_| Status::NoMemory.code())?;
    own.try_extend_from_slice(forward)
        .map_err(|_| Status::NoMemory.code())?;
    let (startup_bytes, fwd) = crate::startup::pack(startup, own, 0)?;
    let req = launch::Spawn {
        txid,
        image_offset: offset,
        image_len: len,
        processes,
        startup: &startup_bytes,
        bound: token != 0 && !in_job,
        in_job,
    }
    .encode()
    .map_err(|e| {
        close_extra(forward, &fwd);
        if e == launch::LaunchError::NoMemory {
            Status::NoMemory.code()
        } else {
            -4
        }
    })?;
    // The launcher needs its own handle to the image (ours stays ours).
    let d = sys::handle_duplicate(image_vmo, Rights::SAME.0);
    if d.status != 0 {
        close_extra(forward, &fwd);
        return Err(d.status);
    }
    let hs = match FVec::try_with_capacity(2 + fwd.len()) {
        Ok(mut hs) => {
            // (room was made: these cannot refuse)
            hs.try_push(d.a1 as u64).reserved();
            if token != 0 {
                hs.try_push(token).reserved();
            }
            hs.try_extend_from_slice(&fwd).reserved();
            hs
        }
        Err(_) => {
            sys::handle_close(d.a1 as u64);
            close_extra(forward, &fwd);
            return Err(Status::NoMemory.code());
        }
    };
    // (from here the job goes with the call)
    if let Extra::Job(j) = &mut extra {
        **j = 0;
    }
    // One call, once (OD421), with no deadline (OD420): the launcher is a service on this machine, so the call waits for its answer or for PEER_CLOSED.
    let mut buf = [0u8; 16];
    let mut h = [0u64; launch::REPLY_HANDLES];
    let (len, nhandles) = match rpc::call(ch, &req, &hs, &mut buf, &mut h, u64::MAX) {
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
            pid: launch::reply_pid(&buf[..len]),
        }),
        Some((_, status)) if status != 0 && nhandles == 0 => Err(status),
        Some((_, status)) if status != 0 && nhandles == 1 && in_job => {
            if let Extra::Job(j) = &mut extra {
                **j = h[0];
            }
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
