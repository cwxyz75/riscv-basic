//! One request and its reply on a channel, by `channel_call`: one system call, the thread that reads the request runs at the caller's
//! priority while the call lasts (DC1), and the kernel gives the reply to this call by the reply id it issued (CALL2): nothing in the
//! request or the reply matters to it, and a reply never waits in the channel's queue. A call is made **once**: nothing here sends a request
//! again (OD421). A timeout means the outcome is unknown, and a program that needs to know asks the server about the state.

use crate::sys;
use abi::status::Status;

/// How a call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallError {
    /// The wait ended with INTERRUPTED after the server had begun to read the request (CALL3): the call is **kept**, under this id, and [`resume`] waits for
    /// its reply again. It sends nothing. (A program with a [`Blocking`] never sees it.)
    Interrupted(u64),
    /// The reply came and could not be copied out (BUFFER_TOO_SMALL, NO_MEMORY: `status`): the reply stays in its record and the call is kept under `id`; [`resume`]
    /// with a larger buffer takes it.
    Kept(i32, u64),
    /// The deadline passed (or the caller was killed) before the reply came (TIMED_OUT, IPK5). `delivered` is false when the server had **not read** the request:
    /// the kernel took it back, its handles are in their slots again (the values the caller sent are still its own), and the request was never seen, so it
    /// may be made again as a new call. True when the server read it (or the kernel could not take it back): the outcome is unknown and the handles went.
    TimedOut { delivered: bool },
    /// Any other status. NOT_DELIVERED means the call was withdrawn before the server read it: nothing was sent, and the request may be made again.
    Status(i32),
}

impl CallError {
    /// The status the call answered (INTERRUPTED for a kept call).
    pub fn status(self) -> i32 {
        match self {
            CallError::Interrupted(_) => Status::Interrupted.code(),
            CallError::TimedOut { .. } => Status::TimedOut.code(),
            CallError::Kept(s, _) | CallError::Status(s) => s,
        }
    }

    /// Whether the request is known not to have been sent: refused before it was queued, withdrawn (NOT_DELIVERED), or taken back by a timeout (`TimedOut`
    /// with `delivered` false): the handles it carried are still the caller's.
    pub fn not_sent(self) -> bool {
        match self {
            CallError::Interrupted(_) | CallError::Kept(..) => false,
            CallError::TimedOut { delivered } => !delivered,
            CallError::Status(s) => !sent(s),
        }
    }
}

/// Whether a call that ended with `status` had sent its request: TIMED_OUT and PEER_CLOSED come after the request was queued, INTERRUPTED after the server
/// read it, and every other status (NOT_DELIVERED among them) before it left or after it was taken back. A TIMED_OUT may also have been taken back
/// (`a1` of the call says so): [`CallError::TimedOut`] and [`CallError::not_sent`] tell, this does not.
pub fn sent(status: i32) -> bool {
    status == 0
        || status == Status::TimedOut.code()
        || status == Status::PeerClosed.code()
        || status == Status::Interrupted.code()
}

/// One send of a request (`None`), or one wait for the reply of the kept call named.
pub type Attempt<'a> = dyn FnMut(Option<u64>) -> Result<(usize, usize), CallError> + 'a;

/// What runs every blocking call of a program that hears signals (SGN2): it is given the first attempt to make (`None` in `first`: send) and makes
/// as many as it takes. `whole`: the call never ends for a signal (NOT_DELIVERED is sent again).
pub type Blocking =
    fn(whole: bool, first: Option<u64>, attempt: &mut Attempt) -> Result<(usize, usize), CallError>;

static BLOCKING: core::sync::atomic::AtomicPtr<()> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Install the program's [`Blocking`] (the C library, at start-up). A program without one gets every answer of the kernel as it is.
pub fn set_blocking(f: Blocking) {
    BLOCKING.store(f as *mut (), core::sync::atomic::Ordering::Release);
}

static INTERRUPTED: core::sync::atomic::AtomicPtr<()> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Install what runs the handlers when a wait that no signal ends (a file stream's, for the disk) is interrupted; it answers whether the call is
/// to be made again (false: the thread is cancelled, and the call ends with INTERRUPTED).
pub fn set_interrupted(f: fn() -> bool) {
    INTERRUPTED.store(f as *mut (), core::sync::atomic::Ordering::Release);
}

/// [`sys::stream_xfer`] that goes on after an interrupt: the handlers run (a program that installed [`set_interrupted`]) and the call, which moved
/// nothing, is made again. A program without one gets INTERRUPTED.
pub fn stream_xfer(stream: u64, write: bool, ptr: *mut u8, len: usize, at: u64) -> crate::Ret {
    loop {
        let r = sys::stream_xfer(stream, write, ptr, len, at);
        if !ran_handlers(r.status) {
            return r;
        }
    }
}

/// For a file stream call that answered `status` having moved nothing: if it was interrupted and the program installed [`set_interrupted`], runs the
/// handlers and returns true if the caller is to make the call again.
pub fn ran_handlers(status: i32) -> bool {
    let f = INTERRUPTED.load(core::sync::atomic::Ordering::Acquire);
    if status != Status::Interrupted.code() || f.is_null() {
        return false;
    }
    // SAFETY: the only value stored is a `fn() -> bool` (`set_interrupted`).
    unsafe { core::mem::transmute::<*mut (), fn() -> bool>(f)() }
}

fn run(
    whole: bool,
    first: Option<u64>,
    attempt: &mut Attempt,
) -> Result<(usize, usize), CallError> {
    let f = BLOCKING.load(core::sync::atomic::Ordering::Acquire);
    if f.is_null() {
        return attempt(first);
    }
    // SAFETY: the only value stored is a `Blocking` (`set_blocking`).
    let f: Blocking = unsafe { core::mem::transmute::<*mut (), Blocking>(f) };
    f(whole, first, attempt)
}

/// Send `req` with the handles `send` and wait until `deadline` (milliseconds on the `clock_get` clock) for the reply: its length and
/// handle count, in `rep` and `got`. An error leaves a handle of `send` either still the caller's (the request did not go) or a value
/// that names nothing (it went): closing it is right in both cases, a handle value being never used again.
pub fn call(
    ch: u64,
    req: &[u8],
    send: &[u64],
    rep: &mut [u8],
    got: &mut [u64],
    deadline: u64,
) -> Result<(usize, usize), CallError> {
    exchange(false, ch, Some((req, send)), 0, rep, got, deadline)
}

/// [`call`] for a request that is never given up for a signal (`MakeRoom`, a clean-up).
pub fn call_whole(
    ch: u64,
    req: &[u8],
    send: &[u64],
    rep: &mut [u8],
    got: &mut [u64],
    deadline: u64,
) -> Result<(usize, usize), CallError> {
    exchange(true, ch, Some((req, send)), 0, rep, got, deadline)
}

/// Wait again for the reply of the call `id` that a [`CallError::Interrupted`] kept (`channel_call_resume`): it sends nothing. The reply goes to `rep` and
/// `got` as for [`call`], `deadline` is a new one, and an interrupt or a failed copy keeps the call again under the id the error names.
pub fn resume(
    ch: u64,
    id: u64,
    rep: &mut [u8],
    got: &mut [u64],
    deadline: u64,
) -> Result<(usize, usize), CallError> {
    exchange(false, ch, None, id, rep, got, deadline)
}

fn exchange(
    whole: bool,
    ch: u64,
    request: Option<(&[u8], &[u64])>,
    id: u64,
    rep: &mut [u8],
    got: &mut [u64],
    deadline: u64,
) -> Result<(usize, usize), CallError> {
    let (req, send) = request.unwrap_or((&[], &[]));
    let mut args = crate::CallArgs {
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
    let first = request.is_none().then_some(id);
    run(whole, first, &mut |kept| {
        if kept.is_some() {
            args.req_bytes = 0;
            args.req_handles = 0;
            args.req_nbytes = 0;
            args.req_nhandles = 0;
        }
        // (through the cancellable stub: a signal or a cancellation posted since the thread last looked is not slept past, SGN4)
        finish(sys::channel_call_c(poke_word(), ch, kept, &args))
    })
}

/// The calling thread's poke word (`SignalState`), or a word that is never set for a thread with no block. (A dynamic program of the system set never
/// enters the C library, which alone sets one.)
fn poke_word() -> *const u32 {
    static NEVER: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    #[cfg(not(feature = "system"))]
    if let Some(t) = crate::tls::current() {
        // SAFETY: the block lives as long as the calling thread.
        return unsafe { core::ptr::addr_of!((*t.as_ptr()).signal.poke) }.cast();
    }
    NEVER.as_ptr()
}

fn finish(r: crate::Ret) -> Result<(usize, usize), CallError> {
    if r.status == 0 {
        return Ok((r.a1, r.a2));
    }
    // (a call that is kept, an interrupted one or a reply that could not be copied, names its id in `a3`; 0 for none)
    if r.a3 != 0 {
        return Err(if r.status == Status::Interrupted.code() {
            CallError::Interrupted(r.a3 as u64)
        } else {
            CallError::Kept(r.status, r.a3 as u64)
        });
    }
    // (TIMED_OUT's `a1` is 1 when the request was taken back with its handles in their slots, else 0, IPK5)
    if r.status == Status::TimedOut.code() {
        return Err(CallError::TimedOut {
            delivered: r.a1 == 0,
        });
    }
    Err(CallError::Status(r.status))
}
