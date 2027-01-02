//! BSD sockets over the native network protocol (S9 step 6, S9-SPEC 9): a shim, never the reverse. A socket is a descriptor of
//! the third kind (beside the standard streams and files). The decisions (errno table, sockaddr and inet formats, option
//! rules, poll masks) are in the host-tested `sockshim` crate; this file applies them to `rt::net`.
//!
//! **Blocking is done in one place** ([`wait_on`], SKT1): `rt::net` offers calls that try once (`try_read`, `try_accept`, ...) and the object and signals
//! to wait for, and the library waits through `sig::wait_any`, the wait every blocking call uses, which hears signals: a handler that runs ends the call with
//! `EINTR` (unless it was installed with `SA_RESTART` and the program set no timeout, as on Linux), and `EAGAIN` is the answer only when the program's own
//! `SO_RCVTIMEO` or `SO_SNDTIMEO` passes. A blocking call may wait for ever on the program's own objects (as a pipe read does). A request to the stack
//! carries no deadline of the library's own (NR13): it waits for the stack's answer, which is the stack dying (`Closed`: ENETDOWN, or ECONNRESET for a
//! stream). The program's `SO_SNDTIMEO` is the one deadline it can give `bind`, `listen` and `connect`: their calls carry it.
//!
//! **A stream's state is not kept here** (SKT1): whether it is connected, failed, finished or reset is the bits of its socket, which every holder sees;
//! the addresses, the options and the pending error are the stack's, asked with `Query`.
//!
//! **Across `fork`, `exec` and `posix_spawn` (SKT3)** a socket is a descriptor like any other: a connection, a listener and a datagram endpoint are handles of the stack's
//! own objects, and the child (or the started program, by the descriptor bundle, `K_SOCKET`) holds duplicates; the stack's record of it (addresses, pending error,
//! options) is the one both see, asked with `Query`. The flags (`O_NONBLOCK`, `shutdown(SHUT_RD)`) are the description's event, shared as for any descriptor.
//! What a process remembers of a socket (the time-outs, a positive `SO_LINGER` time) is **copied, not shared** (Linux shares them: the one difference). An address-less
//! `send` of a datagram socket another process holds asks the stack for the peer. A process started with a socket and no `/svc/net` view can use it and
//! make no new one. Two processes blocked in `recvfrom` do not spin: the channel's READABLE counts only what a read can take (NR8), so no lock orders the readers.
//! **What differs from Linux, by design** (recorded here and in TEST-TOOLS.md's SKT3 row, not as a decision number): the time-outs and a positive linger time are copied, not shared;
//! a stream socket has its port at `listen`, not at `bind(0)` (a program that binds port 0 and asks `getsockname` before `listen` gets 0: the tests use fixed ports); a `SO_SNDBUF` or
//! `SO_RCVBUF` set on a listener after `listen` reaches no accepted connection, in any holder (the stack takes the sizes at `listen`; Linux's accepted socket inherits the current ones);
//! **`SO_RCVBUF`** (T409, OD457): `getsockopt` reports twice what was stored, as Linux does, and the library sets its end's capacity to that figure (`socket_set_capacity`, rounded up to a
//! page); a receiver that does not read holds all of it, whatever sizes the stack delivers in (the kernel stages a write for the tail page it finds, so no page is left part empty: before
//! T409's cause was found a queue filled by writes of 1,460 to 10,000 bytes held only 62 to 82 percent of its capacity). The pages of the end are the program's own (its job pays for them,
//! not the stack's: the program makes the pair, `rt::net`), so what the figure can reach is the program's job's kernel-byte limit, not what the other connections of the stack use. The
//! stack's own receive buffer holds more beyond it (Linux's `SO_RCVBUF` bounds a socket's memory, this one the bytes the end itself holds).
//! **`SO_RCVLOWAT`** (T410) is the end's own, in the kernel, so every holder and every `poll` sees it: a stream is readable only once that many bytes are queued or the stream has ended
//! (a datagram socket takes the option and ignores it, as Linux's UDP does); a blocking `recv` waits for `min(lowat, len)` bytes; `MSG_PEEK | MSG_WAITALL` waits for all of `len` by raising
//! the mark for the length of the wait (another holder's `poll` sees the raised mark meanwhile). A mark above what the queue can hold, or a full queue of small pieces, is readable once
//! the writer can put no more in.
//! **Cost of sharing.** A call that finds its data or room asks no flag: the shared flags are an `object_signals` of the description event, asked after `WouldBlock` as a pipe's are
//! (a receive on a socket another process holds still returns bytes queued before that process's `shutdown(SHUT_RD)`, as Linux's stream does; the end comes when the queue is empty).
//! An address-less send of a datagram socket another process holds goes to "the connected peer" (0.0.0.0 port 0, which the stack fills in), so that no question is asked and a peer
//! another process set is the one used; a socket thought unconnected is asked once (the answer is nearly always the error). The datagram is dropped, as with no route, if the stack finds
//! it disconnected meanwhile.
//! An epoll set is each process's own (OD400(7)): an edge is told to the set of every process that holds the description.
//!
//! **Threads (LSC4).** A blocking call holds no lock while it waits: it takes a reference to the socket's endpoint and waits on the
//! endpoint's own objects, so that a `send`, a `recv`, an `accept` and a `poll` of one socket from several threads never wait for one
//! another. A socket's locks (only `ctl` is ever held while another is taken: `ctl`, then one of `shared`, `rx`, `tx`, or a
//! stream's own lock in `rt::net`):
//! * `rx`, the receive half (its endpoint, the peer a datagram socket takes from, the receive timeout): copied out by `recv` and
//!   `accept` at their start;
//! * `tx`, the send half (its endpoint, the peer it sends to, the send timeout): copied out by `send` and `connect`;
//! * `shared` (the endpoint, the bound address, the options, the pending error): `poll`, the names and the options;
//! * `ctl`, taken before the others and only by `bind`, `listen`, `connect` and the first `send` of an unbound datagram socket,
//!   which change what the socket is: held over their requests to the stack (each waits for the answer) so that two of them do not
//!   both open an endpoint, never over the wait for a connection, and by no call that only moves data or asks for readiness.

use crate::descflags::{self, NONBLOCK, SHUT_RD, SHUT_WR};
use crate::errno;
use crate::poll::{Look, Watchers};
use crate::sync::Mutex;
use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};
use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use rt::abi::signals as sig;
use rt::fs::Fs;
use rt::net::{Link, Listener, Net, NetError, Stream, Udp};
use sockshim::errno::*;
use sockshim::{opt, Kind, Linger, Local, SetOpt};
use waitcore::bindset::Watch;

/// The `/svc` directory of the namespace (0 if the program has no network view).
pub static SVC: AtomicU64 = AtomicU64::new(0);

/// The process's connection to the stack (null: not open). A call reads it with no lock; a published `Net` is never freed, so the
/// reference stays good, and a dead one only has its handle closed (a restart of the stack costs a process a few bytes).
static NET: AtomicPtr<Net> = AtomicPtr::new(core::ptr::null_mut());
/// The connection to `/svc/net-priv`, the authority to bind a port below 1024 (S9-SPEC 7.1): opened at the first such bind, by a program whose view has the name.
static NET_PRIV: AtomicPtr<Net> = AtomicPtr::new(core::ptr::null_mut());

/// The first port that is not privileged.
const PRIVILEGED_BELOW: u16 = 1024;

const NEVER: u64 = u64::MAX;

fn now() -> u64 {
    rt::sys::clock_get()
}

fn fail(e: c_int) -> c_int {
    errno::set(e);
    -1
}

fn failn(e: c_int) -> isize {
    errno::set(e);
    -1
}

/// The process's connection to `/svc/net`, opened on first use. `EACCES` if the program has no such name. Threads that find
/// none open one each, the first to publish wins and the others close theirs.
fn net_connection(slot: &'static AtomicPtr<Net>, name: &[u8]) -> Result<&'static Net, c_int> {
    let p = slot.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: a published `Net` is never freed (`NET`).
        return Ok(unsafe { &*p });
    }
    let h = SVC.load(Ordering::Relaxed);
    if h == 0 {
        return Err(EACCES);
    }
    let mut svc = Fs::new(h);
    match Net::connect(&mut svc, name) {
        Ok(n) => {
            let n = Box::into_raw(Box::new(n));
            match slot.compare_exchange(
                core::ptr::null_mut(),
                n,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                // SAFETY: published, so never freed.
                Ok(_) => Ok(unsafe { &*n }),
                Err(theirs) => {
                    // SAFETY: ours was never published: nothing else has seen it.
                    drop(unsafe { Box::from_raw(n) });
                    // SAFETY: as above for a published `Net`.
                    Ok(unsafe { &*theirs })
                }
            }
        }
        Err(NetError::Sys(_)) => Err(ENETDOWN),
        Err(e) => Err(errno_of_net(e)),
    }
}

/// Run `f` with the process's connection to the stack.
fn with_net<R>(f: impl FnOnce(&Net) -> Result<R, NetError>) -> Result<R, c_int> {
    call_on(&NET, net_connection(&NET, b"net")?, f)
}

/// [`with_net`] for a call that opens `port`: a port below 1024 is asked of `/svc/net-priv` if the view has it (the stack refuses it on `/svc/net`,
/// `EACCES`).
fn with_net_for<R>(port: u16, f: impl FnOnce(&Net) -> Result<R, NetError>) -> Result<R, c_int> {
    if port != 0 && port < PRIVILEGED_BELOW {
        if let Ok(net) = net_connection(&NET_PRIV, b"net-priv") {
            return call_on(&NET_PRIV, net, f);
        }
    }
    with_net(f)
}

fn call_on<R>(
    slot: &'static AtomicPtr<Net>,
    net: &'static Net,
    f: impl FnOnce(&Net) -> Result<R, NetError>,
) -> Result<R, c_int> {
    match f(net) {
        Ok(r) => Ok(r),
        Err(e) => {
            // the stack died: the next call opens a new connection (one thread of those that saw it closes this one)
            if e == NetError::Closed
                && net.is_gone()
                && slot
                    .compare_exchange(
                        core::ptr::from_ref(net).cast_mut(),
                        core::ptr::null_mut(),
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                net.hang_up();
            }
            Err(errno_of_net(e))
        }
    }
}

/// `with_net` for the other modules of the library (`getaddrinfo`), with the stack's own errors as plain values.
pub(crate) fn with_net_pub<R>(f: impl FnOnce(&Net) -> Result<R, NetError>) -> Result<R, c_int> {
    with_net(f)
}

/// An `exec` that waits for the program it started has let go of its descriptors (the sockets are closed, with the stack told as a close tells it):
/// the connection to the stack goes too, closed and not freed (a call another thread is inside holds a reference; a later socket opens a new one).
pub(crate) fn release_for_exec() {
    for slot in [&NET, &NET_PRIV] {
        let net = slot.swap(core::ptr::null_mut(), Ordering::AcqRel);
        if !net.is_null() {
            // SAFETY: a published `Net` is never freed.
            unsafe { &*net }.hang_up();
        }
    }
}

pub(crate) fn errno_of_net(e: NetError) -> c_int {
    match e {
        NetError::Stack(s) => sockshim::errno_of_status(s),
        NetError::Sys(s) => sockshim::errno_of_kernel(s),
        // (the caller's own deadline passed: an SO_RCVTIMEO or SO_SNDTIMEO that expired, or a timed call. The library makes none of its own, so this
        // is the only way to EAGAIN here (NR13, S9-SPEC); the stack's own TIMED_OUT, a connect it gave up on, is `Stack(11)`: ETIMEDOUT)
        NetError::TimedOut => EAGAIN,
        NetError::Interrupted => EINTR,
        NetError::Closed => ENETDOWN,
        NetError::Garbled => EINVAL,
        NetError::WouldBlock => EAGAIN,
    }
}

/// The one place a socket call blocks: wait for `mask` on `object` until `deadline`, hearing signals (S9-SPEC 9.3 as amended on 2026-12-20). A handler
/// that ran is `EINTR`; the program's own timeout (`ms` of its `SO_RCVTIMEO` or `SO_SNDTIMEO`, the only deadline there is) passing is `EAGAIN`. With no
/// timeout set a handler installed with `SA_RESTART` does not end the wait; with one set none restarts it (`signal(7)`: socket calls with a timeout are
/// never restarted).
fn wait_on((object, mask): (u64, u32), deadline: u64, ms: u64) -> Result<(), c_int> {
    match crate::sig::wait_any(&[(object, mask)], deadline, ms == 0) {
        crate::sig::Wait::Ready(_) => Ok(()),
        crate::sig::Wait::Timeout => Err(EAGAIN),
        crate::sig::Wait::Interrupted => Err(EINTR),
        crate::sig::Wait::NoRoom => Err(ENOMEM),
    }
}

/// [`wait_on`] for a receive. With `datagram` the wait also ends when another process that holds the socket calls `shutdown(SHUT_RD)` (the description event's bit, DSC3), as it does
/// when this process does; a stream's `SHUT_RD` is the kernel socket's (SC3) and ends the wait by the socket's own WRITE_CLOSED. With `bytes` (D32; 0: none) the wait is for READABLE as
/// that many queued bytes, the wait's own count (the end's mark is not touched).
fn wait_to_read(
    sock: &SockObj,
    own: (u64, u32),
    deadline: u64,
    ms: u64,
    bytes: u64,
    datagram: bool,
) -> Result<(), c_int> {
    let shut = if datagram {
        sock.flags.gate().shut_rd_binding()
    } else {
        None
    };
    let w = match shut {
        Some(shut) => crate::sig::wait_any_bytes(&[own, shut], &[bytes], deadline, ms == 0),
        None => crate::sig::wait_any_bytes(&[own], &[bytes], deadline, ms == 0),
    };
    match w {
        crate::sig::Wait::Ready(_) => Ok(()),
        crate::sig::Wait::Timeout => Err(EAGAIN),
        crate::sig::Wait::Interrupted => Err(EINTR),
        crate::sig::Wait::NoRoom => Err(ENOMEM),
    }
}

// ---------------------------------------------------------------------------------------------------- the descriptor

/// `errno_of_net` for a call on a stream (a connect under way, a read, a write): the stack that is gone ends the connection, which is reset.
fn errno_of_stream(e: NetError) -> c_int {
    match e {
        NetError::Closed => ECONNRESET,
        e => errno_of_net(e),
    }
}

/// What a socket has at the stack: its calls take `&self` (`rt::net`).
enum Ep {
    Udp(Udp),
    /// Connecting, connected or failed: the stream knows which.
    Stream(Stream),
    Listener(Listener),
}

/// An IPv4 address and port.
type Addr = ([u8; 4], u16);

/// A half as a call copies it out: its endpoint, peer and timeout.
type Taken = (Option<Arc<Ep>>, Option<Addr>, u64);

/// One direction of a socket.
#[derive(Default)]
struct Half {
    ep: Option<Arc<Ep>>,
    /// The peer a connected datagram socket takes from and sends to.
    peer: Option<([u8; 4], u16)>,
    /// `SO_RCVTIMEO` of the receive half, `SO_SNDTIMEO` of the send half (0: none).
    ms: u64,
}

#[derive(Default)]
struct Shared {
    ep: Option<Arc<Ep>>,
    bound: Option<([u8; 4], u16)>,
    snd_buf: u32,
    rcv_buf: u32,
    nodelay: bool,
    /// `SO_RCVLOWAT` as set before there was an end to set it on (0: not set, the mark is 1): applied when the connection is made, and inherited by an accepted one.
    lowat: i32,
    /// `SO_LINGER` as set (the stack keeps the abort, `LINGER_ABORT`; the time to wait is this process's).
    linger: Linger,
    /// `l_linger` as the program set it, for `getsockopt`.
    linger_secs: i32,
    /// The count of changes of the options above that the stack keeps (SC1b, `sockshim::optsync`).
    opt_gen: u64,
    /// A pending `SO_ERROR` the stack does not hold: `ECONNRESET` for a connect under way that a `shutdown` abandoned (Linux's `tcp_disconnect` sets `sk_err`); taken once, by the connect
    /// that was waiting for it or by the first `getsockopt(SO_ERROR)`.
    so_error: i32,
    /// The socket was a listener whose listening a holder ended (`shutdown(SHUT_RD)`, SC3): Linux's socket is then closed with its receive side shut, and a `connect` of it is `EINVAL` until it
    /// listens again.
    listening_ended: bool,
    /// The sets to tell of what no signal says (another endpoint, a `shutdown`).
    watchers: Watchers,
}

impl sockshim::optsync::Stored for Shared {
    fn value(&self, o: sockshim::optsync::Opt) -> u32 {
        use sockshim::optsync::Opt;
        match o {
            Opt::NoDelay => u32::from(self.nodelay),
            Opt::SndBuf => self.snd_buf,
            Opt::RcvBuf => self.rcv_buf,
            Opt::LingerAbort => u32::from(self.linger == Linger::Abort),
        }
    }
    fn generation(&self) -> u64 {
        self.opt_gen
    }
    fn set_generation(&mut self, g: u64) {
        self.opt_gen = g;
    }
}

/// The stack's name for an option of `optsync`.
fn option_code(o: sockshim::optsync::Opt) -> u16 {
    use sockshim::optsync::Opt;
    match o {
        Opt::NoDelay => proto::net::option::NODELAY,
        Opt::SndBuf => proto::net::option::SND_BUF,
        Opt::RcvBuf => proto::net::option::RCV_BUF,
        Opt::LingerAbort => proto::net::option::LINGER_ABORT,
    }
}

/// Send the library's value of `o` to the stack until no `setsockopt` overlapped the call: the stack ends with the last value stored (SC1b). No lock is held
/// across a call.
fn push_option(
    sock: &SockObj,
    st: &rt::net::Stream,
    o: sockshim::optsync::Opt,
) -> Result<(), c_int> {
    use sockshim::optsync;
    optsync::converge(
        || optsync::read(&*sock.shared.lock(), o),
        |g| optsync::unchanged(&*sock.shared.lock(), g),
        |v| {
            st.set_option(option_code(o), v).map_err(errno_of_net)?;
            // (the library's own receive end follows the same value, so that the last call to the stack and the last sizing are one value's)
            if o == sockshim::optsync::Opt::RcvBuf {
                size_receive_end(st, v);
            }
            Ok(())
        },
    )
}

/// `setsockopt` of an option the stack keeps: the library's copy changes (`change`) and, with a stream endpoint, the stack is told. The copy and the endpoint are
/// looked at in one hold of the lock, so the change is wholly before the endpoint becomes the socket's (a `connect` sends it then) or wholly after (this call
/// sends it). A refusal leaves the copy as it was when no one changed it meanwhile.
fn set_kept(
    sock: &SockObj,
    o: sockshim::optsync::Opt,
    change: impl FnOnce(&mut Shared),
) -> Result<(), c_int> {
    use sockshim::optsync;
    let (g, ep, prev) = {
        let mut sh = sock.shared.lock();
        let prev = (
            sh.snd_buf,
            sh.rcv_buf,
            sh.nodelay,
            sh.linger,
            sh.linger_secs,
        );
        change(&mut sh);
        (optsync::bump(&mut *sh), sh.ep.clone(), prev)
    };
    let Some(Ep::Stream(st)) = ep.as_deref() else {
        return Ok(());
    };
    if let Err(e) = push_option(sock, st, o) {
        let undone = {
            let mut sh = sock.shared.lock();
            let undone = optsync::unchanged(&*sh, g);
            if undone {
                (
                    sh.snd_buf,
                    sh.rcv_buf,
                    sh.nodelay,
                    sh.linger,
                    sh.linger_secs,
                ) = prev;
                // (the generation moves, so a call of another `setsockopt` or of a `connect` that has read the refused value sends the restored one again)
                optsync::bump(&mut *sh);
            }
            undone
        };
        // (the refused call may have been applied before it failed: the restored value is sent too, and its own failure adds nothing: the stack is not answering)
        if undone {
            let _ = push_option(sock, st, o);
        }
        return Err(e);
    }
    Ok(())
}

impl Shared {
    fn is_on(&self, ep: &Arc<Ep>) -> bool {
        self.ep.as_ref().is_some_and(|now| Arc::ptr_eq(now, ep))
    }
}

/// A socket's description: what the descriptors that share it point to. The last reference closes it.
pub struct SockObj {
    stream: bool,
    /// `O_NONBLOCK`, and a datagram socket's `shutdown(SHUT_RD)` and `shutdown(SHUT_WR)`: the description's, so shared by every process that holds it (DSC3): the flags while only this process
    /// has the socket, the description event once it has crossed to another (`fork`, a started program's bundle). A stream's shut halves are the kernel socket's (SC3).
    flags: descflags::Shared,
    /// The socket came to this process in a bundle: another process holds it, whether or not the flags' event could be taken.
    foreign: AtomicBool,
    /// Its number among the open descriptions ([`crate::poll::next_uid`]).
    uid: u64,
    ctl: Mutex<()>,
    rx: Mutex<Half>,
    tx: Mutex<Half>,
    shared: Mutex<Shared>,
}

impl SockObj {
    fn new(stream: bool, nonblock: bool, ep: Option<Arc<Ep>>) -> SockRef {
        let half = || {
            Mutex::new(Half {
                ep: ep.clone(),
                ..Half::default()
            })
        };
        Arc::new(SockObj {
            stream,
            flags: descflags::Shared::new(if nonblock { NONBLOCK } else { 0 }),
            foreign: AtomicBool::new(false),
            uid: crate::poll::next_uid(),
            ctl: Mutex::new(()),
            rx: half(),
            tx: half(),
            shared: Mutex::new(Shared {
                ep,
                ..Shared::default()
            }),
        })
    }

    pub fn uid(&self) -> u64 {
        self.uid
    }

    pub fn watch(&self, set: &Weak<crate::poll::Set>) {
        self.shared.lock().watchers.add(set);
    }

    /// Tell the sets that watch the socket to look again. Called with none of its locks held but `ctl`.
    fn changed(&self) {
        let sets = self.shared.lock().watchers.list();
        crate::poll::tell(sets, self.uid, true);
    }

    pub(crate) fn nonblocking(&self) -> bool {
        self.flags.get(NONBLOCK)
    }

    fn shut_rd(&self) -> bool {
        self.flags.get(SHUT_RD)
    }

    fn shut_wr(&self) -> bool {
        self.flags.get(SHUT_WR)
    }

    /// Make the flags the description event's, if they are not yet (a `fork` or a started program is about to give the socket to another process).
    pub fn share(&self) -> Result<(), c_int> {
        self.flags.share(|| self.changed())
    }

    /// Whether another process may hold this description (its flags are the event's): what a process remembers of the socket (the peer of a datagram socket) may then be stale,
    /// and the stack's record is asked.
    fn is_shared(&self) -> bool {
        self.flags.event().is_some() || self.foreign.load(Ordering::Relaxed)
    }

    /// What the socket is now (`poll`, the names, the options).
    fn endpoint(&self) -> Option<Arc<Ep>> {
        self.shared.lock().ep.clone()
    }

    /// The endpoint, with a listener that a holder ended (`shutdown(SHUT_RD)`, SC3) given up first: the listening is ended for every holder, so this one's socket is as one that is bound and
    /// not listening, whichever call finds it first (`listen`, `connect`, `shutdown`). The caller holds `ctl`.
    fn live_endpoint(&self) -> Option<Arc<Ep>> {
        let ep = self.endpoint()?;
        if matches!(&*ep, Ep::Listener(l) if l.is_shut()) {
            self.end_listening(&ep);
            return None;
        }
        Some(ep)
    }

    /// A half's endpoint, peer and timeout as they are now; the lock is not held afterwards.
    fn half(h: &Mutex<Half>) -> Taken {
        let h = h.lock();
        (h.ep.clone(), h.peer, h.ms)
    }

    /// Make `ep` the socket's endpoint, for both halves. The caller holds `ctl`.
    fn publish(&self, ep: Option<Arc<Ep>>) {
        self.shared.lock().ep = ep.clone();
        self.rx.lock().ep = ep.clone();
        self.tx.lock().ep = ep;
        self.changed();
    }

    /// Give up the endpoint of a connect that failed, if it is still the socket's: whether it was given up. The caller holds `ctl`.
    fn give_up_connect(&self, ep: &Arc<Ep>) -> bool {
        {
            let mut s = self.shared.lock();
            if !s.is_on(ep) {
                return false;
            }
            s.ep = None;
        }
        self.rx.lock().ep = None;
        self.tx.lock().ep = None;
        self.changed();
        true
    }

    /// Give up a listener's endpoint because its listening ended, and mark the socket so (`connect` is `EINVAL` until it listens again) only if it was given up here: a `listen` by another
    /// thread may have published a new listener since, which stays. The caller holds `ctl`.
    fn end_listening(&self, ep: &Arc<Ep>) {
        if self.give_up_connect(ep) {
            self.shared.lock().listening_ended = true;
        }
    }
}

impl Drop for SockObj {
    fn drop(&mut self) {
        // (no call can be under way: each holds a reference. The endpoint's channel and socket are closed as its last reference goes,
        // a `poll` that still looks at them included)
        // (no lock: `&mut self`, which in a `fork` child matters)
        let s = self.shared.get_mut();
        // `SO_LINGER {1, 0}` is the stack's: `LINGER_ABORT` is set on the connection, and its last holder's close aborts it. A positive time makes this close
        // wait, whether or not another process holds the socket (OD442 (6), a difference from Linux): the stack raises a bit when the peer has
        // acknowledged every byte, nothing is shut down, and the wait is for that bit, the program's time, or the end of the connection.
        if let (Linger::Wait(secs), Some(Ep::Stream(st))) = (s.linger, s.ep.as_deref()) {
            if st.link() == Link::Up && !st.was_reset() && st.watch_drain().is_ok() {
                let deadline = now().saturating_add(u64::from(secs) * 1000);
                let (object, mask) = st.drain_wait();
                loop {
                    if st.is_drained() {
                        break;
                    }
                    // (a handler that runs ends the wait: the close goes on, as a lingering close on Linux does)
                    if !matches!(
                        crate::sig::wait_any(&[(object, mask)], deadline, false),
                        crate::sig::Wait::Ready(_)
                    ) {
                        break;
                    }
                }
            }
        }
    }
}

pub type SockRef = Arc<SockObj>;

// ---------------------------------------------------------------------------------------------------- crossing to a started program

/// What a socket gives a program that is started with it (SKT3, [`crate::bundle`]): the record's body, the flag bits, and the handles of its endpoint to duplicate (the
/// channel, and for a connection the socket). The description event of the flags is made by the caller, as for a pipe. `None`: nothing of the socket's can be given (a
/// listener, a connection or a datagram endpoint is always something).
pub(crate) struct Carry {
    pub body: fdbundle::SocketBody,
    /// The flag bits of the record (without `SHARED`).
    pub flags: u32,
    pub handles: [u64; 2],
}

impl SockObj {
    /// The socket as a bundle record has it. The program started opens no new endpoint for it: what a socket with no endpoint carries is its kind and its options.
    pub(crate) fn carry(&self) -> Carry {
        use fdbundle::{flags as bf, SockKind};
        let (ep, bound, snd_buf, rcv_buf, nodelay, linger, linger_secs) = {
            let s = self.shared.lock();
            (
                s.ep.clone(),
                s.bound,
                s.snd_buf,
                s.rcv_buf,
                s.nodelay,
                s.linger,
                s.linger_secs,
            )
        };
        // (a listener's accepted connections have the sizes it was asked at `listen`: that is what the holder started gets, so that both accept alike, and what the record says)
        let (snd_buf, rcv_buf) = match ep.as_deref() {
            Some(Ep::Listener(l)) => l.bufs(),
            _ => (snd_buf, rcv_buf),
        };
        let (kind, handles) = match ep.as_deref() {
            None if self.stream => (SockKind::Stream, [0, 0]),
            None => (SockKind::Datagram, [0, 0]),
            Some(Ep::Stream(st)) => (SockKind::Connection, [st.channel(), st.socket()]),
            Some(Ep::Listener(l)) => (SockKind::Listener, [l.channel(), 0]),
            Some(Ep::Udp(u)) => (SockKind::Udp, [u.channel(), 0]),
        };
        let now = self.flags.flags();
        let mut flags = 0;
        for (on, bit) in [
            (now & NONBLOCK != 0, bf::NONBLOCK),
            (now & SHUT_RD != 0, bf::SOCK_SHUT_RD),
            (now & SHUT_WR != 0, bf::SOCK_SHUT_WR),
        ] {
            if on {
                flags |= bit;
            }
        }
        Carry {
            body: fdbundle::SocketBody {
                kind,
                rcv_ms: self.rx.lock().ms,
                snd_ms: self.tx.lock().ms,
                linger: match linger {
                    Linger::Off => 0,
                    Linger::Abort => 1,
                    Linger::Wait(_) => 2,
                },
                linger_secs: match linger {
                    Linger::Wait(n) => n,
                    _ => u32::try_from(linger_secs).unwrap_or(0),
                },
                snd_buf,
                rcv_buf,
                nodelay,
                bound,
            },
            flags,
            handles,
        }
    }

    /// The description event of the flags, once shared.
    pub(crate) fn flags_event(&self) -> Option<u64> {
        self.flags.event()
    }

    /// The flags of a socket that came in a bundle: the description event's, when the record had one that can be taken; else the record's own bits.
    pub(crate) fn take_flags(&self, event: Option<u64>, others: &[u64], flags: u32) {
        use fdbundle::flags as bf;
        if let Some(ev) = event {
            if self.flags.take_event(ev, others) {
                return;
            }
            rt::sys::handle_close(ev);
        }
        self.flags.set(NONBLOCK, flags & bf::NONBLOCK != 0);
        self.flags.set(SHUT_RD, flags & bf::SOCK_SHUT_RD != 0);
        self.flags.set(SHUT_WR, flags & bf::SOCK_SHUT_WR != 0);
    }
}

/// A socket made of a bundle record (SKT3): the handles are this process's now. A socket with no endpoint can make one (it needs the program's own view of `/svc/net`).
pub(crate) fn from_bundle(k: &fdbundle::SocketBody, flags: u32, handles: &[u64]) -> SockRef {
    use fdbundle::{flags as bf, SockKind};
    let port = k.bound.map_or(0, |b| b.1);
    let ep = match k.kind {
        SockKind::Stream | SockKind::Datagram => None,
        SockKind::Connection => Some(Arc::new(Ep::Stream(Stream::from_handles(
            handles[0], handles[1],
        )))),
        SockKind::Listener => Some(Arc::new(Ep::Listener(Listener::from_channel(
            handles[0],
            port,
            (k.snd_buf, k.rcv_buf),
        )))),
        SockKind::Udp => Some(Arc::new(Ep::Udp(Udp::from_channel(handles[0], port)))),
    };
    let stream = !matches!(k.kind, SockKind::Datagram | SockKind::Udp);
    let sock = SockObj::new(stream, flags & bf::NONBLOCK != 0, ep);
    {
        let mut s = sock.shared.lock();
        s.bound = k.bound;
        s.snd_buf = k.snd_buf;
        s.rcv_buf = k.rcv_buf;
        s.nodelay = k.nodelay;
        s.linger = match k.linger {
            1 => Linger::Abort,
            2 => Linger::Wait(k.linger_secs),
            _ => Linger::Off,
        };
        // (`SO_LINGER {0, N}` keeps its N, as a program that set it reads it back)
        s.linger_secs = i32::try_from(k.linger_secs).unwrap_or(i32::MAX);
    }
    // (a time-out the program set is a few days at most as `setsockopt` takes it; a record from elsewhere is held to the same bound so no deadline sum wraps)
    sock.rx.lock().ms = k.rcv_ms.min(1 << 40);
    sock.tx.lock().ms = k.snd_ms.min(1 << 40);
    // (another process holds it: a datagram socket's peer is the stack's record, and this process asks once what it is now, so that an address-less send needs no question)
    sock.foreign.store(true, Ordering::Relaxed);
    if let Some(Ep::Udp(u)) = sock.endpoint().as_deref() {
        if let Ok(q) = u.query(false) {
            if q.remote != ([0; 4], 0) {
                sock.rx.lock().peer = Some(q.remote);
                sock.tx.lock().peer = Some(q.remote);
            }
        }
    }
    sock
}

fn deadline_of(ms: u64) -> u64 {
    if ms == 0 {
        NEVER
    } else {
        now() + ms
    }
}

// ---------------------------------------------------------------------------------------------------- creation

#[no_mangle]
pub extern "C" fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if domain == i32::from(unixshim::AF_UNIX) {
        return crate::unix::socket(ty, protocol);
    }
    let (kind, nonblock) = match sockshim::check_socket_args(domain, ty, protocol) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let s = SockObj::new(kind == sockshim::SOCK_STREAM, nonblock, None);
    match crate::fd::install_socket(s, ty & sockshim::SOCK_CLOEXEC != 0) {
        Some(fd) => fd,
        None => fail(EMFILE),
    }
}

fn get(fd: c_int) -> Result<SockRef, c_int> {
    match crate::fd::socket_of(fd) {
        Ok(Some(s)) => Ok(s),
        Ok(None) => Err(ENOTSOCK),
        Err(()) => Err(EBADF),
    }
}

pub(crate) unsafe fn addr_in(addr: *const c_void, len: u32) -> Result<([u8; 4], u16), c_int> {
    if addr.is_null() {
        return Err(EINVAL);
    }
    let b = core::slice::from_raw_parts(addr as *const u8, (len as usize).min(128));
    sockshim::parse_sockaddr_in(b)
}

/// Whether the address names the family `AF_UNSPEC` (a datagram socket's disconnect).
unsafe fn family_is_unspec(addr: *const c_void, len: u32) -> bool {
    !addr.is_null() && len >= 2 && core::ptr::read_unaligned(addr as *const u16) == 0
}

pub(crate) unsafe fn put_addr(addr: *mut c_void, len: *mut u32, a: ([u8; 4], u16)) {
    if addr.is_null() || len.is_null() {
        return;
    }
    let b = sockshim::format_sockaddr_in(a.0, a.1);
    let n = (*len as usize).min(b.len());
    core::ptr::copy_nonoverlapping(b.as_ptr(), addr as *mut u8, n);
    *len = b.len() as u32;
}

#[no_mangle]
pub unsafe extern "C" fn bind(fd: c_int, addr: *const c_void, len: u32) -> c_int {
    let _entry = crate::sig::enter();
    if let Some(u) = crate::fd::unix_of(fd) {
        return crate::unix::bind(&u, addr, len);
    }
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let (a, port) = match addr_in(addr, len) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let _ctl = sock.ctl.lock();
    {
        let s = sock.shared.lock();
        if s.ep.is_some() || s.bound.is_some() {
            return fail(EINVAL);
        }
    }
    if !sock.stream {
        // a UDP socket opens its endpoint now
        let (_, _, ms) = SockObj::half(&sock.tx);
        let deadline = deadline_of(ms);
        match with_net_for(port, |n| n.open_udp(port, 0, deadline)) {
            Ok(ep) => {
                sock.shared.lock().bound = Some((a, ep.port));
                sock.publish(Some(Arc::new(Ep::Udp(ep))));
                0
            }
            Err(e) => fail(e),
        }
    } else {
        sock.shared.lock().bound = Some((a, port));
        0
    }
}

/// An unbound UDP socket gets its endpoint on first use (an ephemeral port).
fn ensure_udp(sock: &SockObj) -> Result<(), c_int> {
    if sock.stream || sock.tx.lock().ep.is_some() {
        return Ok(());
    }
    let _ctl = sock.ctl.lock();
    if sock.endpoint().is_none() {
        let ep = with_net(|n| n.open_udp(0, 0, NEVER))?;
        sock.shared.lock().bound = Some(([0; 4], ep.port));
        sock.publish(Some(Arc::new(Ep::Udp(ep))));
    }
    Ok(())
}

#[no_mangle]
pub unsafe extern "C" fn connect(fd: c_int, addr: *const c_void, len: u32) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if let Some(u) = crate::fd::unix_of(fd) {
        return crate::unix::connect(&u, addr, len);
    }
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    // (`connect` of a datagram socket to `AF_UNSPEC` disconnects it: its address is not read)
    let (a, port) = if !sock.stream && family_is_unspec(addr, len) {
        ([0; 4], 0)
    } else {
        match addr_in(addr, len) {
            Ok(x) => x,
            Err(e) => return fail(e),
        }
    };
    if !sock.stream {
        if let Err(e) = ensure_udp(&sock) {
            return fail(e);
        }
        // the stack keeps the peer and drops the others' datagrams (NET-SPEC 6.6); the library keeps it only as the destination of a send
        let ep = sock.endpoint();
        let Some(Ep::Udp(u)) = ep.as_deref() else {
            return fail(EINVAL);
        };
        let peer = if family_is_unspec(addr, len) {
            None
        } else {
            Some((a, port))
        };
        if let Err(e) = u.connect(peer) {
            return fail(errno_of_net(e));
        }
        sock.rx.lock().peer = peer;
        sock.tx.lock().peer = peer;
        return 0;
    }
    let ctl = sock.ctl.lock();
    match sock.live_endpoint() {
        // (a socket whose listening was ended: Linux's connect says EINVAL until it listens again)
        None if sock.shared.lock().listening_ended => return fail(EINVAL),
        None => {}
        Some(ep) => {
            let Ep::Stream(st) = &*ep else {
                return fail(EINVAL);
            };
            return match st.link() {
                Link::Up => fail(EISCONN),
                Link::Connecting => fail(EALREADY),
                // (a connect that failed and was not asked about: this call says how, once, and the socket is as it was before the connect, so the
                // next `connect` starts afresh: as Linux's second `connect` after a refused asynchronous one)
                Link::Failed => {
                    let e = match st.connect_error() {
                        NetError::Stack(s) => sockshim::errno_of_status(s),
                        e => errno_of_net(e),
                    };
                    sock.give_up_connect(&ep);
                    fail(e)
                }
            };
        }
    }
    let (snd, rcv, nodelay, linger, opt_gen) = {
        let s = sock.shared.lock();
        (s.snd_buf, s.rcv_buf, s.nodelay, s.linger, s.opt_gen)
    };
    // (the program's own SO_SNDTIMEO bounds the calls to the stack too, not only the wait for the outcome: a stack that is not there yet answers none)
    let (_, _, ms) = SockObj::half(&sock.tx);
    let deadline = deadline_of(ms);
    let begun = with_net(|n| {
        n.begin_connect(
            a,
            port,
            if nodelay {
                proto::net::oflags::NODELAY
            } else {
                0
            },
            snd,
            rcv,
            deadline,
        )
    });
    let ep = match begun {
        Ok(st) => {
            // (what the stack keeps for every holder of the connection: sent after the call, on the same channel, so it is in force before any byte)
            if linger == Linger::Abort {
                if let Err(e) = st.set_option(proto::net::option::LINGER_ABORT, 1) {
                    return fail(errno_of_net(e));
                }
            }
            size_receive_end(&st, rcv);
            apply_lowat(&st, sock.shared.lock().lowat);
            Arc::new(Ep::Stream(st))
        }
        Err(e) => return fail(e),
    };
    // (a new connect clears the error an abandoned one left, as Linux's `tcp_connect_init` clears `sk_err`)
    sock.shared.lock().so_error = 0;
    sock.publish(Some(ep.clone()));
    drop(ctl);
    let Ep::Stream(st) = &*ep else {
        return fail(EINVAL);
    };
    // (a `setsockopt` between the read above and the publish found no endpoint to tell, and sent nothing: the stack is told now, with no lock held. One that came
    // after the publish told the stack itself: SC1b)
    if !sockshim::optsync::unchanged(&*sock.shared.lock(), opt_gen) {
        for o in sockshim::optsync::ALL {
            if let Err(e) = push_option(&sock, st, o) {
                let _ctl = sock.ctl.lock();
                sock.give_up_connect(&ep);
                return fail(e);
            }
        }
    }
    if sock.nonblocking() {
        return fail(EINPROGRESS);
    }
    // (a wait for a bit: the connect's outcome. A handler ends it with EINTR and the connect goes on, as on Linux; the program's own SO_SNDTIMEO is
    // EAGAIN, POSIX's)
    loop {
        match st.link() {
            Link::Up => {
                // (a `shutdown` of the socket may abandon this connect as the handshake finishes: under `ctl`, as `shutdown`'s look is, so that the two linearise: either the connect is
                // done and the shutdown finds the link up, or the shutdown abandoned it first and the connect is as reset as Linux's)
                let _ctl = sock.ctl.lock();
                if sock.shared.lock().is_on(&ep) {
                    return 0;
                }
                return fail(abandoned_error(&sock));
            }
            Link::Failed => {
                // the socket is as it was before the call
                let e = match st.connect_error() {
                    NetError::Stack(s) => sockshim::errno_of_status(s),
                    e => errno_of_net(e),
                };
                let _ctl = sock.ctl.lock();
                let on = sock.shared.lock().is_on(&ep);
                sock.give_up_connect(&ep);
                // (abandoned by a `shutdown` of the socket from another thread: Linux's blocked `connect` returns `ECONNRESET`)
                return fail(if on { e } else { abandoned_error(&sock) });
            }
            Link::Connecting => {
                if let Err(e) = wait_on(st.connect_wait(), deadline, ms) {
                    return fail(e);
                }
            }
        }
    }
}

/// The error of a connect that a `shutdown` abandoned while it waited: the pending `SO_ERROR` the shutdown left (taken here, as Linux's blocked `connect` consumes `sk_err`), and
/// `ECONNRESET` if another holder took it.
fn abandoned_error(sock: &SockObj) -> c_int {
    match core::mem::take(&mut sock.shared.lock().so_error) {
        0 => ECONNRESET,
        e => e,
    }
}

/// `SO_RCVBUF`'s other half (SKT4, OD442 (2)): the stack keeps the size the program stored for its own receive buffer, and the library's end of the connection holds as many bytes
/// as `getsockopt` reports (the stored size doubled, as Linux does), so that a large window is not throttled by the kernel socket's 64 KiB. The stack never grows this end itself.
/// With nothing stored the end keeps its default.
/// `SO_RCVLOWAT` stored before the end existed, applied to it (T410).
fn apply_lowat(st: &Stream, stored: i32) {
    if stored > 1 {
        let _ = crate::lowat::set(st.socket(), stored);
    }
}

fn size_receive_end(st: &Stream, stored: u32) {
    if stored != 0 {
        let _ = st.set_capacity(u64::from(stored) * 2);
    }
}

#[no_mangle]
pub extern "C" fn listen(fd: c_int, backlog: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if let Some(u) = crate::fd::unix_of(fd) {
        return crate::unix::listen(&u, backlog);
    }
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let _ctl = sock.ctl.lock();
    // (a holder that ended the listening (`shutdown(SHUT_RD)`) ended it for every holder: this one finds its endpoint dead, and `listen` starts afresh, as Linux's does on the one socket)
    // (a socket that already listens: Linux only updates the backlog and says 0. The stack's accept queue keeps the size it was made with here)
    if matches!(sock.live_endpoint().as_deref(), Some(Ep::Listener(_))) {
        return 0;
    }
    let (bound, snd, rcv, nodelay) = {
        let s = sock.shared.lock();
        if !sock.stream || s.ep.is_some() {
            return fail(EOPNOTSUPP);
        }
        (s.bound, s.snd_buf, s.rcv_buf, s.nodelay)
    };
    let Some((host, port)) = bound else {
        return fail(EDESTADDRREQ);
    };
    // Linux: a backlog of 0 or less is 1, and a larger one than `net.core.somaxconn` is clamped to it. The connections wait in the
    // stack's accept queue, and `accept` is a call that takes one.
    let n = (backlog.max(1) as usize).min(proto::net::limits::SOMAXCONN as usize);
    let (_, _, ms) = SockObj::half(&sock.tx);
    let deadline = deadline_of(ms);
    let made = with_net_for(port, |net| {
        net.listen_stream_with(
            port,
            n,
            if nodelay {
                proto::net::oflags::NODELAY
            } else {
                0
            },
            (snd, rcv),
            deadline,
        )
    });
    match made {
        Ok(l) => {
            {
                let mut sh = sock.shared.lock();
                sh.bound = Some((host, l.port));
                sh.listening_ended = false;
            }
            sock.publish(Some(Arc::new(Ep::Listener(l))));
            0
        }
        Err(e) => fail(e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn accept(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    accept4(fd, addr, len, 0)
}

#[no_mangle]
pub unsafe extern "C" fn accept4(
    fd: c_int,
    addr: *mut c_void,
    len: *mut u32,
    flags: c_int,
) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if let Some(u) = crate::fd::unix_of(fd) {
        return crate::unix::accept4(&u, addr, len, flags);
    }
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let (ep, _, ms) = SockObj::half(&sock.rx);
    let Some(Ep::Listener(l)) = ep.as_deref() else {
        return fail(EINVAL);
    };
    let deadline = deadline_of(ms);
    // (try; with nothing to take wait for the listener's channel: EINTR on a handler, EAGAIN on the program's own timeout or a nonblocking socket)
    let stream = loop {
        match l.try_accept() {
            Ok(st) => break st,
            Err(NetError::WouldBlock) => {
                if sock.nonblocking() {
                    return fail(EAGAIN);
                }
                if let Err(e) = wait_on(l.accept_wait(), deadline, ms) {
                    return fail(e);
                }
            }
            // (the listening was ended by a holder's `shutdown(SHUT_RD)`: for every holder, in the stack. This holder's socket is unlistened too, so a `listen` works again, and the
            // accept is `EINVAL`, as Linux's)
            Err(NetError::Stack(proto::net::status::NOT_LISTENING)) => {
                let _ctl = sock.ctl.lock();
                if let Some(ep) = &ep {
                    sock.end_listening(ep);
                }
                return fail(EINVAL);
            }
            Err(e) => return fail(errno_of_net(e)),
        }
    };
    let remote = stream.remote();
    // (the listener's `SO_RCVBUF` is the accepted connection's)
    size_receive_end(&stream, sock.shared.lock().rcv_buf);
    let lowat = sock.shared.lock().lowat;
    apply_lowat(&stream, lowat);
    let new = SockObj::new(
        true,
        flags & sockshim::SOCK_NONBLOCK != 0,
        Some(Arc::new(Ep::Stream(stream))),
    );
    match crate::fd::install_socket(new, flags & sockshim::SOCK_CLOEXEC != 0) {
        Some(nfd) => {
            if let Some(r) = remote {
                put_addr(addr, len, r);
            }
            nfd
        }
        None => fail(EMFILE),
    }
}

// ---------------------------------------------------------------------------------------------------- data

/// The objects and bits a stream's transfer waits on, how many of the two count, and the deadline.
pub(crate) type StreamWait = ([(u64, u32); 2], usize, u64);

/// What a `stdio` stream's transfer over `sock` waits on: the objects and their bits (how many of the two count) and the deadline
/// (`SO_SNDTIMEO`, `SO_RCVTIMEO`), as the socket's own blocking calls; `None` where there is nothing to wait for.
pub(crate) fn stream_wait(sock: &SockRef, write: bool) -> Option<StreamWait> {
    let (ep, _, ms) = SockObj::half(if write { &sock.tx } else { &sock.rx });
    let (own, shut) = match ep.as_deref() {
        Some(Ep::Stream(st)) => (
            match st.link() {
                Link::Connecting => st.connect_wait(),
                _ if write => st.write_wait(),
                _ => st.read_wait(),
            },
            None,
        ),
        // (a datagram is sent by one call to the stack, which does not wait)
        Some(Ep::Udp(u)) if !write => (
            u.recv_wait_with_error(),
            sock.flags.gate().shut_rd_binding(),
        ),
        _ => return None,
    };
    let count = 1 + usize::from(shut.is_some());
    Some(([own, shut.unwrap_or((0, 0))], count, deadline_of(ms)))
}

/// A data call on a stream whose connect may still be under way: a blocking call waits for its outcome (a bit of the socket), a nonblocking one does
/// not. A connect that failed is its error, taken once (the call does not know a connection that never was).
fn connected(
    st: &Stream,
    nonblock: impl Fn() -> bool,
    deadline: u64,
    ms: u64,
) -> Result<(), c_int> {
    loop {
        match st.link() {
            Link::Up => return Ok(()),
            Link::Failed => {
                return Err(match st.connect_error() {
                    NetError::Stack(s) => sockshim::errno_of_status(s),
                    e => errno_of_stream(e),
                })
            }
            Link::Connecting if nonblock() => return Err(ENOTCONN),
            Link::Connecting => wait_on(st.connect_wait(), deadline, ms)?,
        }
    }
}

/// What a receive was asked for (`recv`'s flags, `readv`'s none).
#[derive(Clone, Copy, Default)]
pub struct RecvFlags {
    /// `MSG_DONTWAIT`: this call does not wait, whatever the descriptor's mode.
    pub dontwait: bool,
    /// `MSG_PEEK`: the bytes (a datagram) are copied and stay queued.
    pub peek: bool,
    /// `MSG_WAITALL` (a stream): wait for every byte asked for, unless the stream ends, a signal's handler runs or an error comes.
    pub waitall: bool,
    /// `MSG_TRUNC`: a datagram's result is its whole length, even when only a part of it fitted.
    pub trunc: bool,
}

/// What a receive learned beside its bytes.
#[derive(Default)]
pub struct RecvInfo {
    /// A datagram's source.
    pub from: Option<([u8; 4], u16)>,
    /// A datagram was longer than the buffers (`MSG_TRUNC` in `msg_flags`).
    pub truncated: bool,
}

/// Copy `src` over the segments `iov`, by the kernel (a private socket pair: written whole at one end, read into the segments from the other), so that a bad address is
/// `EFAULT` and not a fault of the program, as Linux has it. How many bytes went: the segments' room or `src`, whichever is less.
fn scatter(src: &[u8], iov: &[[u64; 2]]) -> Result<usize, c_int> {
    use rt::abi::status::Status;
    let Some(room) = crate::sig::iov_total(iov) else {
        return Err(EINVAL);
    };
    let n = src.len().min(room);
    if n == 0 {
        return Ok(0);
    }
    let c = rt::sys::socket_create();
    if c.status != 0 {
        return Err(ENOMEM);
    }
    let (w, r) = (c.a1 as u64, c.a2 as u64);
    let out = (|| {
        let wr = rt::sys::socket_write(w, src.as_ptr(), n);
        if wr.status != 0 || wr.a1 != n {
            return Err(ENOMEM);
        }
        // (only as many segments as the bytes reach: a vector of more than `SOCKET_IO_MAX` in all is TOO_BIG to the kernel)
        let window = crate::sig::iov_window(iov, 0, n)?;
        let got = rt::sys::socket_xferv(r, false, &window[..], 0);
        match Status::from_code(got.status) {
            Some(Status::Ok) => Ok(got.a1.min(n)),
            Some(Status::InvalidArgs) => Err(EFAULT),
            _ => Err(5),
        }
    })();
    rt::sys::handle_close(w);
    rt::sys::handle_close(r);
    out
}

/// The segments `iov` joined into `out`, by the kernel (as [`scatter`]): `EFAULT` for a bad address. `out` is as long as the segments' sum.
fn gather(iov: &[[u64; 2]], out: &mut [u8]) -> Result<(), c_int> {
    use rt::abi::status::Status;
    if out.is_empty() {
        return Ok(());
    }
    let c = rt::sys::socket_create();
    if c.status != 0 {
        return Err(ENOMEM);
    }
    let (w, r) = (c.a1 as u64, c.a2 as u64);
    let res = (|| {
        let put = rt::sys::socket_xferv(w, true, iov, 0);
        match Status::from_code(put.status) {
            Some(Status::Ok) if put.a1 == out.len() => {}
            Some(Status::InvalidArgs) => return Err(EFAULT),
            _ => return Err(5),
        }
        let got = rt::sys::socket_read(r, out.as_mut_ptr(), out.len());
        if got.status == 0 && got.a1 == out.len() {
            Ok(())
        } else {
            Err(5)
        }
    })();
    rt::sys::handle_close(w);
    rt::sys::handle_close(r);
    res
}

/// The pending error of a datagram endpoint, taken: `ECONNREFUSED` if a port unreachable came back from its peer, once for every holder (the stack takes
/// it, and the endpoint's error bit goes down). Nothing if the bit is down or another holder took the error first.
fn udp_take_error(u: &Udp) -> Result<(), c_int> {
    if !u.error_pending() {
        return Ok(());
    }
    match u.query(true) {
        Ok(q) if q.error != 0 => Err(sockshim::errno_of_status(q.error)),
        Ok(_) => Ok(()),
        Err(e) => Err(errno_of_net(e)),
    }
}

/// Receive on a socket descriptor (`read`, `recv`, `recvfrom`). `from` receives the datagram's source.
pub fn sock_recv(
    sock: &SockRef,
    buf: &mut [u8],
    dontwait: bool,
    from: Option<&mut Option<([u8; 4], u16)>>,
) -> isize {
    let mut info = RecvInfo::default();
    let r = sock_recvv(
        sock,
        &[[buf.as_mut_ptr() as u64, buf.len() as u64]],
        RecvFlags {
            dontwait,
            ..RecvFlags::default()
        },
        Some(&mut info),
    );
    if r >= 0 {
        if let (Some(f), Some(a)) = (from, info.from) {
            *f = Some(a);
        }
    }
    r
}

/// [`sock_recv`] into a vector (`readv`, `recvmsg`): a stream's bytes are scattered by `socket_readv` (SKT4), a datagram over the segments, the rest dropped (`info.truncated`).
pub fn sock_recvv(
    sock: &SockRef,
    iov: &[[u64; 2]],
    fl: RecvFlags,
    mut info: Option<&mut RecvInfo>,
) -> isize {
    let Some(total) = crate::sig::iov_total(iov) else {
        return failn(EINVAL);
    };
    // (a socket only this process holds has its flags in a word: asking is free. One that another process holds has them in the description's event, an `object_signals`:
    // asked only once a call has met `WouldBlock`, as a pipe's read does (DSC3). So a queued byte is read even after another process's `SHUT_RD`, as Linux's stream does)
    if sock
        .flags
        .gate()
        .local_flags()
        .is_some_and(|f| f & SHUT_RD != 0)
    {
        return 0;
    }
    let (ep, _, ms) = SockObj::half(&sock.rx);
    let nonblock = || fl.dontwait || sock.nonblocking();
    let deadline = deadline_of(ms);
    match ep.as_deref() {
        Some(Ep::Stream(st)) => {
            if let Err(e) = connected(st, nonblock, deadline, ms) {
                return failn(e);
            }
            if total == 0 {
                return 0;
            }
            // (T410: a blocking call takes nothing before `min(SO_RCVLOWAT, len)` bytes are queued, or the stream has ended; with `MSG_PEEK | MSG_WAITALL` it waits for all
            // of `len`. The kernel's READABLE is the wait, so `poll` and the others agree)
            // (a wait that ends in an error with bytes queued below the mark still takes them, as Linux's does: the error is told only if the read finds nothing)
            let mut late = crate::lowat::wait_queued_first(
                total,
                fl.peek && fl.waitall,
                sock.flags.gate().dontwait(fl.dontwait).may_wait(),
                &mut |n| {
                    let (h, m) = st.read_wait();
                    crate::sig::probe_bytes(h, m, n)
                },
                &mut || !nonblock(),
                &mut |n| wait_to_read(sock, st.read_wait(), deadline, ms, n, false),
            )
            .err();
            // (a peek ends at the first look: it takes nothing, so going on would see the same bytes)
            let all = fl.waitall && !fl.peek;
            let mut done = 0;
            // (`MSG_TRUNC` on a stream discards the bytes instead of copying them, so the buffer may be NULL: they are read into a scratch buffer, a page a call at most)
            let mut scratch = [0u8; 4096];
            loop {
                let window;
                let discard = [[
                    scratch.as_mut_ptr() as u64,
                    (total - done).min(scratch.len()) as u64,
                ]];
                let part = if fl.trunc && !fl.peek {
                    &discard[..]
                } else if done == 0 && total <= rt::abi::limits::SOCKET_IO_MAX {
                    iov
                } else {
                    match crate::sig::iov_window(iov, done, rt::abi::limits::SOCKET_IO_MAX) {
                        Ok(w) => {
                            window = w;
                            &window[..]
                        }
                        Err(e) => return if done > 0 { done as isize } else { failn(e) },
                    }
                };
                match st.try_readv(part, fl.peek) {
                    Ok(n) => {
                        done += n;
                        if n != 0 && !fl.peek {
                            crate::cancel::moved();
                        }
                        if n == 0 || !all || done >= total {
                            return done as isize;
                        }
                    }
                    Err(NetError::WouldBlock) => {
                        // (nothing queued, and the read half shut by any holder (SC3: the kernel socket's), would have been the end, not WouldBlock)
                        if nonblock() {
                            return if done > 0 {
                                done as isize
                            } else {
                                failn(EAGAIN)
                            };
                        }
                        if let Some(e) = late {
                            return if done > 0 { done as isize } else { failn(e) };
                        }
                        // (T410: the wait is for what is still needed, `total - done`, not for the end's whole mark: a `MSG_WAITALL` that has read part of it must hear the last bytes)
                        let waited = crate::lowat::wait_queued(
                            total - done,
                            fl.peek && fl.waitall,
                            &mut || true,
                            &mut |n| wait_to_read(sock, st.read_wait(), deadline, ms, n, false),
                        );
                        let waited = match waited {
                            Ok(true) => Ok(()),
                            Ok(false) => wait_to_read(sock, st.read_wait(), deadline, ms, 0, false),
                            Err(e) => Err(e),
                        };
                        if let Err(e) = waited {
                            // (bytes queued below the count are still taken, as Linux's loop does: look once more, and the error is told only if the read finds nothing)
                            late = Some(e);
                            continue;
                        }
                    }
                    Err(NetError::Sys(s)) if s == rt::abi::status::Status::InvalidArgs.code() => {
                        return if done > 0 {
                            done as isize
                        } else {
                            failn(EFAULT)
                        };
                    }
                    Err(e) => {
                        return if done > 0 {
                            done as isize
                        } else {
                            failn(errno_of_stream(e))
                        }
                    }
                }
            }
        }
        // (the stack filters a connected socket's datagrams: whatever arrives is for this socket)
        Some(Ep::Udp(u)) => loop {
            // a socket whose peer sent a port unreachable (a pending error stays through a disconnect, as Linux's `sk_err` does) fails the call with `ECONNREFUSED` before it reads (Linux's `sk_err`, taken first)
            if let Err(e) = udp_take_error(u) {
                return failn(e);
            }
            let mut dg = [0u8; proto::net::limits::UDP_MAX];
            match u.try_recv_into(&mut dg, fl.peek) {
                Ok(d) => {
                    let have = d.len.min(dg.len());
                    let n = match scatter(&dg[..have], iov) {
                        Ok(n) => n,
                        Err(e) => return failn(e),
                    };
                    let truncated = d.len > n;
                    if let Some(i) = info.as_deref_mut() {
                        i.from = Some((d.src, d.port));
                        i.truncated = truncated;
                    }
                    return if fl.trunc && truncated {
                        d.len as isize
                    } else {
                        n as isize
                    };
                }
                Err(NetError::WouldBlock) => {
                    if sock.shut_rd() {
                        return 0;
                    }
                    if nonblock() {
                        return failn(EAGAIN);
                    }
                    if let Err(e) =
                        wait_to_read(sock, u.recv_wait_with_error(), deadline, ms, 0, true)
                    {
                        return failn(e);
                    }
                    if sock.shut_rd() {
                        return 0;
                    }
                }
                Err(e) => return failn(errno_of_net(e)),
            }
        },
        Some(Ep::Listener(_)) | None => failn(ENOTCONN),
    }
}

/// Send on a socket descriptor (`write`, `send`, `sendto`). `to` is the destination of a datagram.
/// `sock_send` as `write` and `send` have it: a send on a closed stream raises SIGPIPE (the description is not held then: the
/// handler may `longjmp`, and a held description would never close) unless `nosignal` (`MSG_NOSIGNAL`), and fails with `EPIPE`
/// either way.
pub fn send_signalling(
    sock: SockRef,
    data: &[u8],
    dontwait: bool,
    to: Option<([u8; 4], u16)>,
    nosignal: bool,
) -> isize {
    send_signallingv(
        sock,
        &[[data.as_ptr() as u64, data.len() as u64]],
        dontwait,
        to,
        nosignal,
    )
}

/// [`send_signalling`] from a vector (`writev`, `sendmsg`).
pub fn send_signallingv(
    sock: SockRef,
    iov: &[[u64; 2]],
    dontwait: bool,
    to: Option<([u8; 4], u16)>,
    nosignal: bool,
) -> isize {
    let r = sock_sendv(&sock, iov, dontwait, to);
    let broken = r < 0 && errno::get() == EPIPE;
    drop(sock);
    if broken && !nosignal {
        crate::sig::sigpipe();
        errno::set(EPIPE);
    }
    r
}

/// Send on a socket descriptor from a vector (`write`, `send`, `sendto`, `writev`, `sendmsg`): a stream's bytes are gathered by `socket_writev` (SKT4), a datagram is the segments joined.
pub fn sock_sendv(
    sock: &SockRef,
    iov: &[[u64; 2]],
    dontwait: bool,
    to: Option<([u8; 4], u16)>,
) -> isize {
    let Some(total) = crate::sig::iov_total(iov) else {
        return failn(EINVAL);
    };
    if let Err(e) = ensure_udp(sock) {
        return failn(e);
    }
    let (ep, peer, ms) = SockObj::half(&sock.tx);
    let nonblock = || dontwait || sock.nonblocking();
    let deadline = deadline_of(ms);
    match ep.as_deref() {
        Some(Ep::Stream(st)) => {
            if let Err(e) = connected(st, nonblock, deadline, ms) {
                return failn(e);
            }
            if total == 0 {
                // (a write of no bytes asks the kernel once: a shut write side (SC3) or a gone peer is EPIPE for it too, as on Linux)
                return match rt::sys::socket_write(st.socket(), [].as_ptr(), 0).status() {
                    // (a reset connection first: Linux says its error before the broken pipe)
                    Some(
                        rt::abi::status::Status::PeerClosed | rt::abi::status::Status::BadState,
                    ) => failn(if st.was_reset() { ECONNRESET } else { EPIPE }),
                    _ => 0,
                };
            }
            // the errno of a write that failed: a reset is ECONNRESET, a stack that closed after a clean end EPIPE
            let errno_of = |e: NetError| match e {
                NetError::Stack(12) if st.was_reset() => ECONNRESET,
                NetError::Stack(12) => EPIPE,
                NetError::Sys(s) if s == rt::abi::status::Status::InvalidArgs.code() => EFAULT,
                e => errno_of_stream(e),
            };
            // blocking: all of it (the C contract of a blocking send); nonblocking: what fits
            let mut done = 0;
            while done < total {
                let window;
                let part = if done == 0 && total <= rt::abi::limits::SOCKET_IO_MAX {
                    iov
                } else {
                    match crate::sig::iov_window(iov, done, rt::abi::limits::SOCKET_IO_MAX) {
                        Ok(w) => {
                            window = w;
                            &window[..]
                        }
                        Err(e) => return if done > 0 { done as isize } else { failn(e) },
                    }
                };
                match st.try_writev(part) {
                    Ok(n) => {
                        done += n;
                        if n != 0 {
                            crate::cancel::moved();
                        }
                        // (the mode is asked only when there is more to send: what a nonblocking send takes is what fits)
                        if done < total && nonblock() {
                            break;
                        }
                    }
                    Err(NetError::WouldBlock) => {
                        if nonblock() {
                            if done == 0 {
                                return failn(EAGAIN);
                            }
                            break;
                        }
                        if let Err(e) = wait_on(st.write_wait(), deadline, ms) {
                            if done > 0 {
                                break;
                            }
                            return failn(e);
                        }
                    }
                    Err(e) => {
                        if done > 0 {
                            break;
                        }
                        return failn(errno_of(e));
                    }
                }
            }
            done as isize
        }
        Some(Ep::Udp(u)) => {
            // a socket whose peer sent a port unreachable (a pending error stays through a disconnect, as Linux's `sk_err` does) fails the next call with `ECONNREFUSED`, and the datagram is not sent
            if let Err(e) = udp_take_error(u) {
                return failn(e);
            }
            // (port 0 is not a destination, as on Linux: and 0.0.0.0 port 0 is what the stack takes for "the connected peer")
            if matches!(to, Some((_, 0))) {
                return failn(EINVAL);
            }
            // (the peer of a datagram socket another process may hold is the stack's record, not this process's copy: that one may have been connected elsewhere since, SKT3.
            // A socket this process thinks connected is sent to "the peer" and the stack fills it in: no question asked. One this process thinks unconnected is asked, as it may
            // have been connected elsewhere: it is rare, and the answer is the error nearly always)
            let peer = match to {
                Some(_) => None,
                None if sock.is_shared() && peer.is_some() => Some(([0; 4], 0)),
                None if sock.is_shared() => match u.query(false) {
                    Ok(q) if q.remote != ([0; 4], 0) => Some(q.remote),
                    Ok(_) => None,
                    Err(e) => return failn(errno_of_net(e)),
                },
                None => peer,
            };
            let Some((a, p)) = to.or(peer) else {
                return failn(EDESTADDRREQ);
            };
            if total > proto::net::limits::UDP_MAX {
                return failn(EMSGSIZE);
            }
            // (a datagram is one message: the segments are joined, and the sum is at most UDP_MAX)
            let mut joined = [0u8; proto::net::limits::UDP_MAX];
            if let Err(e) = gather(iov, &mut joined[..total]) {
                return failn(e);
            }
            match u.send_to(a, p, &joined[..total]) {
                Ok(()) => total as isize,
                Err(e) => failn(errno_of_net(e)),
            }
        }
        Some(Ep::Listener(_)) | None => failn(if sock.stream { ENOTCONN } else { EINVAL }),
    }
}

pub(crate) const MSG_PEEK: c_int = 2;
pub(crate) const MSG_TRUNC: c_int = 0x20;
pub(crate) const MSG_DONTWAIT: c_int = 0x40;
const MSG_EOR: c_int = 0x80;
pub(crate) const MSG_WAITALL: c_int = 0x100;
pub(crate) const MSG_NOSIGNAL: c_int = 0x4000;
const MSG_MORE: c_int = 0x8000;
const MSG_DONTROUTE: c_int = 4;
const MSG_CONFIRM: c_int = 0x800;
/// `recvmmsg` only: wait for the first message and take the others that are there.
pub(crate) const MSG_WAITFORONE: c_int = 0x10000;
/// `recvmsg` only: the descriptors of an `SCM_RIGHTS` message are close-on-exec.
const MSG_CMSG_CLOEXEC: c_int = 0x4000_0000;

/// What a `send` flag word asks for: `(dontwait, nosignal)`. `MSG_OOB` has no meaning for these sockets (`EOPNOTSUPP`); the flags that only hint (`MSG_MORE`, `MSG_EOR`,
/// `MSG_DONTROUTE`, `MSG_CONFIRM`) are taken and change nothing, as on a stream or a loopback that has no use for them.
pub(crate) fn send_flags(flags: c_int) -> Result<(bool, bool), c_int> {
    if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL | MSG_MORE | MSG_EOR | MSG_DONTROUTE | MSG_CONFIRM)
        != 0
    {
        return Err(EOPNOTSUPP);
    }
    Ok((flags & MSG_DONTWAIT != 0, flags & MSG_NOSIGNAL != 0))
}

/// What a `recv` flag word asks for. `MSG_OOB` and `MSG_ERRQUEUE` are `EOPNOTSUPP`; `MSG_NOSIGNAL` says nothing of a receive and Linux takes it.
pub(crate) fn recv_flags(flags: c_int) -> Result<RecvFlags, c_int> {
    if flags
        & !(MSG_PEEK
            | MSG_TRUNC
            | MSG_DONTWAIT
            | MSG_WAITALL
            | MSG_NOSIGNAL
            | MSG_WAITFORONE
            | MSG_CMSG_CLOEXEC)
        != 0
    {
        return Err(EOPNOTSUPP);
    }
    Ok(RecvFlags {
        dontwait: flags & MSG_DONTWAIT != 0,
        peek: flags & MSG_PEEK != 0,
        waitall: flags & MSG_WAITALL != 0,
        trunc: flags & MSG_TRUNC != 0,
    })
}

/// Send `iov` on the socket or `socketpair` end `fd`, to `to` for a datagram: `sendto`, `sendmsg`.
pub(crate) unsafe fn send_fd(
    fd: c_int,
    iov: &[[u64; 2]],
    flags: c_int,
    to: Option<([u8; 4], u16)>,
) -> isize {
    let (dontwait, nosignal) = match send_flags(flags) {
        Ok(f) => f,
        Err(e) => {
            // (a descriptor that is not a socket is `ENOTSOCK` before a flag is `EOPNOTSUPP`)
            return match get(fd) {
                Err(e2) if !crate::fd::is_pair(fd) => failn(e2),
                _ => failn(e),
            };
        }
    };
    if crate::fd::is_pair(fd) {
        // (a stream: no address)
        if to.is_some() {
            return failn(EISCONN);
        }
        if let Some(r) = crate::fd::pair_sendv(fd, iov, nosignal, dontwait) {
            return r;
        }
    }
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return failn(e),
    };
    send_signallingv(sock, iov, dontwait, to, nosignal)
}

/// Receive into `iov` from the socket or `socketpair` end `fd`: `recvfrom`, `recvmsg`. A datagram's source and whether it was cut are in `info`.
pub(crate) unsafe fn recv_fd(
    fd: c_int,
    iov: &[[u64; 2]],
    flags: c_int,
    info: &mut RecvInfo,
) -> isize {
    let fl = match recv_flags(flags) {
        Ok(f) => f,
        Err(e) => {
            return match get(fd) {
                Err(e2) if !crate::fd::is_pair(fd) => failn(e2),
                _ => failn(e),
            };
        }
    };
    if crate::fd::is_pair(fd) {
        if let Some(r) = crate::fd::pair_recvv(fd, iov, fl.peek, fl.waitall, fl.dontwait) {
            return r;
        }
    }
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return failn(e),
    };
    sock_recvv(&sock, iov, fl, Some(info))
}

#[no_mangle]
pub unsafe extern "C" fn sendto(
    fd: c_int,
    buf: *const c_void,
    n: usize,
    flags: c_int,
    to: *const c_void,
    tolen: u32,
) -> isize {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if let Some(u) = crate::fd::unix_of(fd) {
        if !u.is_connected_stream() {
            let iov = [[buf as u64, n as u64]];
            return crate::unix::send_msg(&u, &iov, flags, to, tolen);
        }
    }
    // (a stream's end takes no address: `EISCONN` when one is given and not empty)
    let dest = if crate::fd::is_pair(fd) {
        if !to.is_null() && tolen != 0 {
            return failn(EISCONN);
        }
        None
    } else if to.is_null() {
        None
    } else {
        match addr_in(to, tolen) {
            Ok(a) => Some(a),
            Err(e) => return failn(e),
        }
    };
    let iov = [[buf as u64, n as u64]];
    send_fd(fd, &iov, flags, dest)
}

#[no_mangle]
pub unsafe extern "C" fn send(fd: c_int, buf: *const c_void, n: usize, flags: c_int) -> isize {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    sendto(fd, buf, n, flags, core::ptr::null(), 0)
}

#[no_mangle]
pub unsafe extern "C" fn recv(fd: c_int, buf: *mut c_void, n: usize, flags: c_int) -> isize {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    recvfrom(
        fd,
        buf,
        n,
        flags,
        core::ptr::null_mut(),
        core::ptr::null_mut(),
    )
}

#[no_mangle]
pub unsafe extern "C" fn recvfrom(
    fd: c_int,
    buf: *mut c_void,
    n: usize,
    flags: c_int,
    from: *mut c_void,
    fromlen: *mut u32,
) -> isize {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    let iov = [[buf as u64, n as u64]];
    if let Some(u) = crate::fd::unix_of(fd) {
        if !u.is_connected_stream() {
            return crate::unix::recv_msg(&u, &iov, flags, from, fromlen).0;
        }
    }
    let mut info = RecvInfo::default();
    let r = recv_fd(fd, &iov, flags, &mut info);
    if r >= 0 {
        if let Some(a) = info.from {
            put_addr(from, fromlen, a);
        } else if crate::fd::is_pair(fd) && !fromlen.is_null() {
            // (a pair's end has no address)
            *fromlen = 0;
        }
    }
    r
}

/// `ioctl(FIONREAD)` (`outq` false) and `ioctl(SIOCOUTQ)` (`outq` true) of a socket (SKT4): a stream's are the SOCKET topic of its end (the bytes the stack has queued for the program and
/// not yet read; the bytes the program wrote and the stack has not yet taken), a datagram socket's `FIONREAD` is the size of the next datagram (a channel peek) and its `SIOCOUTQ` 0 (a send is
/// one message to the stack). A listener or an unconnected socket is `EINVAL`, as Linux's is.
///
/// A stream's `SIOCOUTQ` (T408) is what the program wrote and the peer has not acknowledged, as Linux's: the bytes the stack has not yet taken from the client's end, and the bytes it holds
/// (unsent or in flight), which only it knows and which a `Query` of the stream answers. `nsd` (`SIOCOUTQNSD`) leaves out those in flight: the bytes not yet sent. Only a TCP socket has it
/// (`ENOTTY` for a datagram socket, as on Linux; a TCP listener is `EINVAL` and an unconnected one 0, as Linux's).
pub(crate) fn sock_count(sock: &SockRef, outq: bool, nsd: bool) -> Result<c_int, c_int> {
    let clamp = |n: u64| n.min(c_int::MAX as u64) as c_int;
    match sock.endpoint().as_deref() {
        Some(Ep::Stream(st)) => {
            // (the client's end is read first, then the stack: a byte the stack takes between the two is seen in both (the figure is at worst a little high), never in neither)
            let r = rt::sys::socket_record(st.socket()).map_err(|_| EBADF)?;
            if !outq {
                return Ok(clamp(r.queued));
            }
            let held = match st.query(false) {
                Ok(q) => u64::from(if nsd { q.unsent } else { q.unacked }),
                // (a stack that answers no more has lost the connection: nothing is held for it; any other failure is the call's)
                Err(NetError::Closed) => 0,
                Err(e) => return Err(errno_of_net(e)),
            };
            Ok(clamp(
                r.peer_written
                    .saturating_sub(r.peer_read)
                    .saturating_add(held),
            ))
        }
        // (ENOTTY: a datagram socket has no `SIOCOUTQNSD`)
        _ if nsd && !sock.stream => Err(25),
        Some(Ep::Udp(u)) => {
            if outq {
                return Ok(0);
            }
            // (the stack filters a connected socket's datagrams: whatever is at the front is for this socket)
            let mut none = [0u8; 0];
            match u.try_recv_into(&mut none, true) {
                Ok(d) => Ok(clamp(d.len as u64)),
                Err(NetError::WouldBlock) => Ok(0),
                Err(e) => Err(errno_of_net(e)),
            }
        }
        Some(Ep::Listener(_)) => Err(EINVAL),
        // (nothing yet: a socket not connected or not yet used holds nothing, as on Linux)
        _ => Ok(0),
    }
}

#[no_mangle]
pub extern "C" fn shutdown(fd: c_int, how: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if let Some(r) = crate::fd::pair_shutdown(fd, how) {
        return r;
    }
    if let Some(u) = crate::fd::unix_of(fd) {
        return crate::unix::shutdown(&u, how);
    }

    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    if !(0..=2).contains(&how) {
        return fail(EINVAL);
    }
    let ep = {
        let _ctl = sock.ctl.lock();
        sock.live_endpoint()
    };
    match ep.as_deref() {
        // (SC3, OD467: a TCP stream's shut halves are the kernel socket's: SHUT_RD shuts the stack's write side, SHUT_WR ours, in one call (SHUT_RDWR too: a kill between two calls would leave
        // one half done), whichever holder makes it, and the stack discards what arrives after SHUT_RD and keeps the connection)
        Some(Ep::Stream(st)) => {
            let abandon = {
                // (the link is looked at again under the lock: the handshake may have finished since the endpoint was read, and an established connection is not torn down)
                let _ctl = sock.ctl.lock();
                match st.link() {
                    Link::Up => false,
                    // (a connect that failed and was not asked about: Linux's socket is closed)
                    Link::Failed => return fail(ENOTCONN),
                    // (a connect under way: Linux disconnects it and says 0, whichever half is named, and `sk_err` is `ECONNRESET`: a `connect` that waits returns it at once, and
                    // `SO_ERROR` has it otherwise. The socket is as it was before the connect)
                    Link::Connecting => {
                        // (the endpoint read before the lock may have been given up by another shutdown since: that one made the socket as it was, and this one finds no connection)
                        let Some(ep) = ep.as_ref().filter(|ep| sock.shared.lock().is_on(ep)) else {
                            return fail(ENOTCONN);
                        };
                        sock.shared.lock().so_error = ECONNRESET;
                        sock.give_up_connect(ep);
                        true
                    }
                }
            };
            if abandon {
                // (the stack ends the connect: the waiting `connect`'s wake)
                let _ = st.abort();
                return 0;
            }
            // (a reset or finished connection is closed on Linux: ENOTCONN)
            if st.was_reset() {
                return fail(ENOTCONN);
            }
            if let Err(e) = st.shutdown(match how {
                0 => rt::abi::socket_shutdown_how::READ,
                1 => rt::abi::socket_shutdown_how::WRITE,
                _ => rt::abi::socket_shutdown_how::BOTH,
            }) {
                return fail(errno_of_net(e));
            }
        }
        Some(Ep::Udp(_)) => {
            if how == 0 || how == 2 {
                sock.flags.set(SHUT_RD, true);
            }
            if how >= 1 {
                sock.flags.set(SHUT_WR, true);
            }
            sock.changed();
        }
        // (a listener: its write half is nothing, 0, as on Linux; its read half ends the listening (the socket is closed, a connect to the port is refused), and the socket is as one that
        // is bound and not listening)
        Some(Ep::Listener(_)) if how == 1 => {}
        Some(Ep::Listener(l)) => {
            // (in the stack, for every holder: the connections that waited are reset, the port is free, every holder's `accept` (a blocked one wakes) is `EINVAL`)
            if let Err(e) = l.shutdown() {
                return fail(errno_of_net(e));
            }
            let _ctl = sock.ctl.lock();
            if let Some(ep) = &ep {
                sock.end_listening(ep);
            }
        }
        // (a datagram socket with no endpoint yet: its read half, as it was)
        None if !sock.stream && how == 0 => {
            sock.flags.set(SHUT_RD, true);
            sock.changed();
        }
        // (a stream socket with no connection: ENOTCONN. Linux also keeps the half named, so that a later `connect` and `write` is EPIPE; the library holds no such mark (the marks of a stream's halves
        // are the kernel socket's, which a connection makes), and the one error that a program learns from is this call's)
        _ => return fail(ENOTCONN),
    }
    0
}

// ---------------------------------------------------------------------------------------------------- names and options

#[no_mangle]
pub unsafe extern "C" fn getsockname(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int {
    let _entry = crate::sig::enter();
    if let Some(u) = crate::fd::unix_of(fd) {
        return crate::unix::getsockname(&u, addr, len);
    }
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let (ep, bound) = {
        let s = sock.shared.lock();
        (s.ep.clone(), s.bound)
    };
    let a = match ep.as_deref() {
        Some(Ep::Stream(st)) => st.local(),
        Some(Ep::Udp(u)) => Some((bound.map_or([0; 4], |b| b.0), u.port)),
        _ => bound,
    };
    match a {
        Some(a) => {
            put_addr(addr, len, a);
            0
        }
        None => {
            put_addr(addr, len, ([0; 4], 0));
            0
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn getpeername(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int {
    let _entry = crate::sig::enter();
    if let Some(u) = crate::fd::unix_of(fd) {
        return crate::unix::getpeername(&u, addr, len);
    }
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let a = match sock.endpoint().as_deref() {
        Some(Ep::Stream(st)) => st.remote(),
        // (the stack's record, not this process's copy: a descriptor shared across a `fork` may have been connected elsewhere since)
        Some(Ep::Udp(u)) => match u.query(false) {
            Ok(q) if q.remote != ([0; 4], 0) => Some(q.remote),
            _ => None,
        },
        _ => None,
    };
    match a {
        Some(a) => {
            put_addr(addr, len, a);
            0
        }
        None => fail(ENOTCONN),
    }
}

#[no_mangle]
pub unsafe extern "C" fn setsockopt(
    fd: c_int,
    level: c_int,
    name: c_int,
    val: *const c_void,
    len: u32,
) -> c_int {
    let _entry = crate::sig::enter();
    if let Some(u) = crate::fd::unix_of(fd) {
        return crate::unix::setsockopt(&u, level, name, val, len);
    }
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let bytes: &[u8] = if val.is_null() {
        &[]
    } else {
        core::slice::from_raw_parts(val as *const u8, (len as usize).min(64))
    };
    let set = match sockshim::set_option(level, name, bytes) {
        Ok(set) => set,
        Err(e) => return fail(e),
    };
    // What the stack keeps for every holder (`set_kept`) is sent to it when there is a stream endpoint; before that it is sent with the `Connect` (a size) or
    // as the endpoint is made, and the library keeps it for the socket's own calls.
    let stream = || match sock.endpoint().as_deref() {
        Some(Ep::Stream(_)) => sock.endpoint(),
        _ => None,
    };
    match set {
        SetOpt::Accept => {}
        // stored clamped to what the stack allows, and sent as the explicit, locked size at the next `connect` or `listen` (T100 (4))
        SetOpt::SndBuf(v) => {
            let v = proto::net::stored_buf(v);
            if let Err(e) = set_kept(&sock, sockshim::optsync::Opt::SndBuf, |sh| sh.snd_buf = v) {
                return fail(e);
            }
        }
        SetOpt::RcvBuf(v) => {
            let v = proto::net::stored_buf(v);
            if let Err(e) = set_kept(&sock, sockshim::optsync::Opt::RcvBuf, |sh| sh.rcv_buf = v) {
                return fail(e);
            }
        }
        SetOpt::RcvTimeoutMs(ms) => sock.rx.lock().ms = ms,
        SetOpt::SndTimeoutMs(ms) => sock.tx.lock().ms = ms,
        // (T410: the kernel's, so every holder's. A datagram socket accepts it and keeps nothing, as Linux's UDP ignores it; a stream that is not connected yet has no end
        // to set: Linux keeps the value for it, and so does `shared.lowat`, which `connect` and `accept` apply)
        SetOpt::RcvLowat(v) => {
            sock.shared.lock().lowat = v.max(1);
            if let Some(ep) = stream() {
                if let Ep::Stream(st) = &*ep {
                    if let Err(e) = crate::lowat::set(st.socket(), v) {
                        return fail(e);
                    }
                }
            }
        }
        SetOpt::NoDelay(on) => {
            if let Err(e) = set_kept(&sock, sockshim::optsync::Opt::NoDelay, |sh| sh.nodelay = on) {
                return fail(e);
            }
        }
        SetOpt::Linger(l) => {
            let set = |sh: &mut Shared| {
                sh.linger = l;
                sh.linger_secs = match l {
                    Linger::Wait(n) => n as i32,
                    _ => 0,
                };
            };
            if let Err(e) = set_kept(&sock, sockshim::optsync::Opt::LingerAbort, set) {
                return fail(e);
            }
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn getsockopt(
    fd: c_int,
    level: c_int,
    name: c_int,
    val: *mut c_void,
    len: *mut u32,
) -> c_int {
    let _entry = crate::sig::enter();
    if let Some(u) = crate::fd::unix_of(fd) {
        return crate::unix::getsockopt(&u, level, name, val, len);
    }
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    if val.is_null() || len.is_null() || (*len as usize) < 4 {
        return fail(EINVAL);
    }
    let v: i32 = match (level, name) {
        (opt::SOL_SOCKET, opt::SO_TYPE) => {
            if sock.stream {
                sockshim::SOCK_STREAM
            } else {
                sockshim::SOCK_DGRAM
            }
        }
        (opt::SOL_SOCKET, opt::SO_ERROR) => {
            // the stack's pending error, taken once: the first holder of the socket to ask has it and the rest read 0 (a failed connect's reason, a
            // reset's).
            match sock.endpoint().as_deref() {
                Some(Ep::Stream(st)) => match st.query(true) {
                    Ok(q) if q.error != 0 => sockshim::errno_of_status(q.error),
                    Ok(_) => 0,
                    Err(e) => errno_of_stream(e),
                },
                // a datagram endpoint's: a port unreachable from its connected peer (`ECONNREFUSED`), taken once, as a stream's error is
                Some(Ep::Udp(u)) => match u.query(true) {
                    Ok(q) if q.error != 0 => sockshim::errno_of_status(q.error),
                    Ok(_) => 0,
                    Err(e) => errno_of_net(e),
                },
                _ => core::mem::take(&mut sock.shared.lock().so_error),
            }
        }
        (opt::SOL_SOCKET, opt::SO_REUSEADDR) => 1,
        // twice what was stored (Linux's doubling); never set, the default the stack gives
        (opt::SOL_SOCKET, opt::SO_SNDBUF) => proto::net::reported_buf(
            stack_record(&sock).map_or(sock.shared.lock().snd_buf, |q| q.snd_buf),
            proto::net::limits::SND_BUF_DEFAULT,
        ),
        (opt::SOL_SOCKET, opt::SO_RCVBUF) => proto::net::reported_buf(
            stack_record(&sock).map_or(sock.shared.lock().rcv_buf, |q| q.rcv_buf),
            proto::net::limits::RCV_BUF_DEFAULT,
        ),
        (opt::IPPROTO_TCP, opt::TCP_NODELAY) => {
            i32::from(stack_record(&sock).map_or(sock.shared.lock().nodelay, |q| q.nodelay))
        }
        // (T410: the end's own mark when there is one, else what was stored for it)
        (opt::SOL_SOCKET, opt::SO_RCVLOWAT) => match sock.endpoint().as_deref() {
            Some(Ep::Stream(st)) => crate::lowat::get(st.socket()),
            _ => sock.shared.lock().lowat.max(1),
        },
        (opt::SOL_SOCKET, opt::SO_LINGER) => {
            // struct linger { int l_onoff; int l_linger }: eight bytes
            if (*len as usize) < 8 {
                return fail(EINVAL);
            }
            let (l, secs) = {
                let sh = sock.shared.lock();
                (sh.linger, sh.linger_secs)
            };
            let abort = stack_record(&sock).map_or(l == Linger::Abort, |q| q.linger_abort);
            let (on, secs) = match (abort, l) {
                (true, _) => (1, 0),
                (false, Linger::Wait(_)) => (1, secs),
                (false, _) => (0, 0),
            };
            let mut b = [0u8; 8];
            b[..4].copy_from_slice(&i32::to_ne_bytes(on));
            b[4..].copy_from_slice(&i32::to_ne_bytes(secs));
            core::ptr::copy_nonoverlapping(b.as_ptr(), val as *mut u8, 8);
            *len = 8;
            return 0;
        }
        _ => return fail(ENOPROTOOPT),
    };
    core::ptr::copy_nonoverlapping(v.to_ne_bytes().as_ptr(), val as *mut u8, 4);
    *len = 4;
    0
}

/// The stack's record of the socket's stream, when it has one: the options and sizes as they are for every holder (`Query`, a call). `None`: there is no stream
/// endpoint yet, or the stack does not answer, and the library's own copy is the answer.
fn stack_record(sock: &SockObj) -> Option<proto::net::QueryReply> {
    match sock.endpoint().as_deref() {
        Some(Ep::Stream(st)) => st.query(false).ok(),
        _ => None,
    }
}

const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 0o4000;

/// `fcntl` for the flag a socket descriptor supports.
pub fn sock_fcntl(sock: &SockRef, cmd: c_int, arg: c_int) -> c_int {
    match cmd {
        F_GETFL => 2 | if sock.nonblocking() { O_NONBLOCK } else { 0 },
        F_SETFL => {
            sock.flags.set(NONBLOCK, arg & O_NONBLOCK != 0);
            0
        }
        1 | 2 => 0, // F_GETFD / F_SETFD
        _ => fail(EINVAL),
    }
}

// ---------------------------------------------------------------------------------------------------- readiness

/// What `poll` and epoll are told of a socket, asked for `want`, and what to watch. It takes neither half's lock, so that no call in
/// progress holds it up (LSC4).
pub fn look(sock: &SockObj, want: i16, edge: bool) -> Result<Look, c_int> {
    // (a datagram socket's shut halves are the description event's; a stream's are the kernel socket's signals, SC3)
    let local = Local {
        shut_rd: sock.shut_rd(),
        shut_wr: sock.shut_wr(),
        ..Local::default()
    };
    let mut out = Look::default();
    let ep = sock.endpoint();
    // one object whose signals are the answer
    let of = |kind: Kind, object: u64, local: Local| {
        let signals = rt::sys::object_signals(object).a1 as u32;
        Look {
            now: sockshim::events(kind, signals, local),
            always: sockshim::events(kind, 0, local),
            watch: alloc::vec![Watch {
                object,
                mask: sockshim::signals_to_watch(kind, want, local, signals),
                edge: false,
            }],
            marks: None,
        }
    };
    match ep.as_deref() {
        Some(Ep::Stream(st)) => {
            // The whole of a stream's state is its socket's signals: the bits the stack sets on it (connected, failed, the peer's end, reset) and the
            // socket's own. One look, one object; nothing another thread could read first.
            let signals = rt::sys::object_signals(st.socket()).a1 as u32;
            out = Look {
                now: sockshim::events(Kind::Stream, signals, local),
                // (a failed or reset connection is ready whatever the kernel's bits do, and no binding says so once its bit is up: the look does)
                always: sockshim::stream_events_always(signals, local),
                watch: alloc::vec![Watch {
                    object: st.socket(),
                    mask: sockshim::stream_signals_to_watch(want, local, signals),
                    edge: false,
                }],
                marks: None,
            };
        }
        Some(Ep::Listener(l)) => {
            // (the stack's bit on the listener's channel says that a connection waits)
            out = of(Kind::Listener, l.channel(), local);
        }
        Some(Ep::Udp(u)) => {
            out = of(Kind::Udp, u.channel(), local);
            // (always writable, so a level needs no signal; an edge after a send found the queue full is the queue's room rising)
            if edge && want & sockshim::POLLOUT != 0 {
                if let Some(w) = out.watch.first_mut() {
                    w.mask |= sig::WRITABLE;
                }
            }
        }
        // (a stream socket with no connection, never connected or ended by a `shutdown` of its listening: Linux's TCP_CLOSE, writable and hung up, which is what a poll of
        // a listener another holder ended says too (SC3))
        None if sock.stream => {
            // (an error an abandoned connect left and nobody read is Linux's `sk_err`: `tcp_poll` adds `POLLERR`)
            let err = if sock.shared.lock().so_error != 0 {
                sockshim::POLLERR
            } else {
                0
            };
            let now = sockshim::POLLOUT | sockshim::POLLHUP | err;
            out.now = now;
            out.always = now;
        }
        None => {}
    }
    // (a datagram socket's `shutdown(SHUT_RD)` by another process that holds the socket: its event says so. Not while it is up: a level that is up ends every wait)
    if !local.shut_rd && !matches!(ep.as_deref(), Some(Ep::Stream(_))) {
        if let Some((object, mask)) = sock.flags.gate().shut_rd_binding() {
            out.watch.push(Watch {
                object,
                mask,
                edge: false,
            });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------- inet

#[no_mangle]
pub unsafe extern "C" fn inet_pton(af: c_int, src: *const u8, dst: *mut c_void) -> c_int {
    if af != 2 {
        errno::set(EAFNOSUPPORT);
        return -1;
    }
    let s = core::ffi::CStr::from_ptr(src as *const core::ffi::c_char).to_bytes();
    match sockshim::inet_pton4(s) {
        Some(a) => {
            core::ptr::copy_nonoverlapping(a.as_ptr(), dst as *mut u8, 4);
            1
        }
        None => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn inet_ntop(
    af: c_int,
    src: *const c_void,
    dst: *mut u8,
    size: u32,
) -> *const u8 {
    if af != 2 {
        errno::set(EAFNOSUPPORT);
        return core::ptr::null();
    }
    let mut a = [0u8; 4];
    core::ptr::copy_nonoverlapping(src as *const u8, a.as_mut_ptr(), 4);
    let out = core::slice::from_raw_parts_mut(dst, size as usize);
    match sockshim::inet_ntop4(a, out) {
        Some(n) if n < out.len() => {
            out[n] = 0;
            dst
        }
        _ => {
            errno::set(28); // ENOSPC
            core::ptr::null()
        }
    }
}
