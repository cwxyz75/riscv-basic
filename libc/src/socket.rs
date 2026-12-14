//! BSD sockets over the native network protocol (S9 step 6, S9-SPEC 9): a shim, never the reverse. A socket is a descriptor of
//! the third kind (beside the standard streams and files). The decisions (errno table, sockaddr and inet formats, option
//! rules, poll masks) are in the host-tested `sockshim` crate; this file applies them to `rt::net`.
//!
//! Blocking is done here, by waiting on the objects' signals; the native objects are never blocking. A blocking call may wait
//! for ever on the program's own objects (as a pipe read does); every request to the stack carries a deadline.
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
//!   which change what the socket is: held over their requests to the stack (each with a deadline) so that two of them do not
//!   both open an endpoint, never over the wait for a connection, and by no call that only moves data or asks for readiness.

use crate::errno;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use rt::abi::signals as sig;
use rt::fs::Fs;
use rt::net::{Listener, Net, NetError, Stream, Udp};
use rt::sync::Mutex;
use sockshim::errno::*;
use sockshim::{opt, SetOpt};

/// The `/svc` directory of the namespace (0 if the program has no network view).
pub static SVC: AtomicU64 = AtomicU64::new(0);

/// The process's connection to the stack (null: not open). A call reads it with no lock; a published `Net` is never freed, so the
/// reference stays good, and a dead one only has its handle closed (a restart of the stack costs a process a few bytes).
static NET: AtomicPtr<Net> = AtomicPtr::new(core::ptr::null_mut());
static NET_TXIDS: AtomicU32 = AtomicU32::new(1 << 20);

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
fn net_connection() -> Result<&'static Net, c_int> {
    let p = NET.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: a published `Net` is never freed (`NET`).
        return Ok(unsafe { &*p });
    }
    let h = SVC.load(Ordering::Relaxed);
    if h == 0 {
        return Err(EACCES);
    }
    let mut svc = Fs::new_at(
        h,
        NET_TXIDS.fetch_add(rt::fs::view_step(), Ordering::Relaxed),
    );
    match Net::connect(&mut svc, b"net", now() + 10_000) {
        Ok(n) => {
            let n = Box::into_raw(Box::new(n));
            match NET.compare_exchange(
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
    let net = net_connection()?;
    match f(net) {
        Ok(r) => Ok(r),
        Err(e) => {
            // the stack died: the next call opens a new connection (one thread of those that saw it closes this one)
            if e == NetError::Closed
                && net.is_gone()
                && NET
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

/// In a `fork` child: the connection to the stack is the parent's and is forgotten (opened afresh at the first use); the sockets are gone.
pub(crate) fn fork_child() {
    crate::fd::forget_sockets();
    // (dropping an endpoint closes this process's handles to it and says nothing to the stack: the parent's connections go on)
    let net = NET.swap(core::ptr::null_mut(), Ordering::AcqRel);
    if !net.is_null() {
        // Closed and not freed: `fork` from a signal handler leaves the call it interrupted holding a reference.
        // SAFETY: a published `Net` is never freed.
        unsafe { &*net }.hang_up();
    }
}

fn errno_of_net(e: NetError) -> c_int {
    match e {
        NetError::Stack(s) => sockshim::errno_of_status(s),
        NetError::Sys(s) => sockshim::errno_of_kernel(s),
        NetError::TimedOut => EAGAIN,
        NetError::Closed => ENETDOWN,
        NetError::Garbled => EINVAL,
    }
}

// ---------------------------------------------------------------------------------------------------- the descriptor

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
    linger_abort: bool,
    /// A pending asynchronous error for `SO_ERROR` (a failed nonblocking connect).
    err: c_int,
}

impl Shared {
    fn is_on(&self, ep: &Arc<Ep>) -> bool {
        self.ep.as_ref().is_some_and(|now| Arc::ptr_eq(now, ep))
    }
}

/// A socket's description: what the descriptors that share it point to. The last reference closes it.
pub struct SockObj {
    stream: bool,
    nonblock: AtomicBool,
    shut_rd: AtomicBool,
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
            nonblock: AtomicBool::new(nonblock),
            shut_rd: AtomicBool::new(false),
            ctl: Mutex::new(()),
            rx: half(),
            tx: half(),
            shared: Mutex::new(Shared {
                ep,
                ..Shared::default()
            }),
        })
    }

    fn nonblocking(&self) -> bool {
        self.nonblock.load(Ordering::Relaxed)
    }

    /// What the socket is now (`poll`, the names, the options).
    fn endpoint(&self) -> Option<Arc<Ep>> {
        self.shared.lock().ep.clone()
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
    }

    /// Give up the endpoint of a connect that failed, if it is still the socket's, and the error noted for it. The caller holds
    /// `ctl`.
    fn give_up_connect(&self, ep: &Arc<Ep>) {
        {
            let mut s = self.shared.lock();
            if !s.is_on(ep) {
                return;
            }
            s.ep = None;
            s.err = 0;
        }
        self.rx.lock().ep = None;
        self.tx.lock().ep = None;
    }

    /// Note an error that came from `ep` for `SO_ERROR`, unless the socket has given that endpoint up meanwhile.
    fn note_error(&self, ep: &Arc<Ep>, e: c_int) {
        let mut s = self.shared.lock();
        if s.is_on(ep) {
            s.err = e;
        }
    }

    /// In a `fork` child: the description is given up without a word to the stack (the connection is the parent's).
    pub fn forget(&self) {
        self.shared.lock().linger_abort = false;
    }
}

impl Drop for SockObj {
    fn drop(&mut self) {
        // (no call can be under way: each holds a reference. The endpoint's channel and socket are closed as its last reference goes,
        // a `poll` that still looks at them included)
        // (no lock: `&mut self`, which in a `fork` child matters)
        let s = self.shared.get_mut();
        if s.linger_abort {
            if let Some(Ep::Stream(st)) = s.ep.as_deref() {
                st.abort();
            }
        }
    }
}

pub type SockRef = Arc<SockObj>;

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
    let (kind, nonblock) = match sockshim::check_socket_args(domain, ty, protocol) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let s = SockObj::new(kind == sockshim::SOCK_STREAM, nonblock, None);
    match crate::fd::install_socket(s) {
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

unsafe fn addr_in(addr: *const c_void, len: u32) -> Result<([u8; 4], u16), c_int> {
    if addr.is_null() {
        return Err(EINVAL);
    }
    let b = core::slice::from_raw_parts(addr as *const u8, (len as usize).min(128));
    sockshim::parse_sockaddr_in(b)
}

unsafe fn put_addr(addr: *mut c_void, len: *mut u32, a: ([u8; 4], u16)) {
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
        match with_net(|n| n.open_udp(port, 0, now() + 5000)) {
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
        let ep = with_net(|n| n.open_udp(0, 0, now() + 5000))?;
        sock.shared.lock().bound = Some(([0; 4], ep.port));
        sock.publish(Some(Arc::new(Ep::Udp(ep))));
    }
    Ok(())
}

#[no_mangle]
pub unsafe extern "C" fn connect(fd: c_int, addr: *const c_void, len: u32) -> c_int {
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let (a, port) = match addr_in(addr, len) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    if !sock.stream {
        if let Err(e) = ensure_udp(&sock) {
            return fail(e);
        }
        sock.rx.lock().peer = Some((a, port));
        sock.tx.lock().peer = Some((a, port));
        return 0;
    }
    let ctl = sock.ctl.lock();
    match sock.endpoint().as_deref() {
        None => {}
        Some(Ep::Stream(st)) => {
            // (a connection that is up, or one still under way or failed)
            return fail(if st.connect_outcome() == Some(Ok(())) {
                EISCONN
            } else {
                EALREADY
            });
        }
        Some(_) => return fail(EINVAL),
    }
    let (snd, rcv, nodelay) = {
        let s = sock.shared.lock();
        (s.snd_buf, s.rcv_buf, s.nodelay)
    };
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
            now() + 5000,
        )
    });
    let ep = match begun {
        Ok(st) => Arc::new(Ep::Stream(st)),
        Err(e) => return fail(e),
    };
    sock.publish(Some(ep.clone()));
    drop(ctl);
    if sock.nonblocking() {
        return fail(EINPROGRESS);
    }
    let Ep::Stream(st) = &*ep else {
        return fail(EINVAL);
    };
    let (_, _, ms) = SockObj::half(&sock.tx);
    match st.finish_connect(deadline_of(ms)) {
        Ok(()) => 0,
        Err(NetError::TimedOut) => fail(EAGAIN),
        Err(e) => {
            // the socket is as it was before the call
            let _ctl = sock.ctl.lock();
            sock.give_up_connect(&ep);
            fail(errno_of_net(e))
        }
    }
}

#[no_mangle]
pub extern "C" fn listen(fd: c_int, backlog: c_int) -> c_int {
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let _ctl = sock.ctl.lock();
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
    let n = (backlog.max(1) as usize).min(proto::net::limits::POSTED_ACCEPTS_MAX);
    let made = with_net(|net| {
        let l = net.listen_stream(
            port,
            0,
            if nodelay {
                proto::net::oflags::NODELAY
            } else {
                0
            },
            now() + 5000,
        )?;
        for _ in 0..n {
            l.post(snd, rcv)?;
        }
        Ok(l)
    });
    match made {
        Ok(l) => {
            sock.shared.lock().bound = Some((host, l.port));
            sock.publish(Some(Arc::new(Ep::Listener(l))));
            0
        }
        Err(e) => fail(e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn accept(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int {
    accept4(fd, addr, len, 0)
}

#[no_mangle]
pub unsafe extern "C" fn accept4(
    fd: c_int,
    addr: *mut c_void,
    len: *mut u32,
    flags: c_int,
) -> c_int {
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let (ep, _, ms) = SockObj::half(&sock.rx);
    let Some(Ep::Listener(l)) = ep.as_deref() else {
        return fail(EINVAL);
    };
    let deadline = if sock.nonblocking() {
        now()
    } else {
        deadline_of(ms)
    };
    let stream = match l.accept(deadline) {
        Ok(st) => st,
        Err(e) => return fail(errno_of_net(e)),
    };
    let remote = stream.remote();
    let new = SockObj::new(
        true,
        flags & sockshim::SOCK_NONBLOCK != 0,
        Some(Arc::new(Ep::Stream(stream))),
    );
    match crate::fd::install_socket(new) {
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

/// A data call on a stream whose connect may still be under way: a blocking call waits for its outcome, a nonblocking one does
/// not.
fn connected(st: &Stream, nonblock: bool, deadline: u64) -> Result<(), c_int> {
    if st.is_connected() {
        return Ok(());
    }
    if nonblock {
        return match st.connect_outcome() {
            Some(Ok(())) => Ok(()),
            _ => Err(ENOTCONN),
        };
    }
    st.finish_connect(deadline).map_err(errno_of_net)
}

/// Receive on a socket descriptor (`read`, `recv`, `recvfrom`). `from` receives the datagram's source.
pub fn sock_recv(
    sock: &SockRef,
    buf: &mut [u8],
    dontwait: bool,
    from: Option<&mut Option<([u8; 4], u16)>>,
) -> isize {
    if sock.shut_rd.load(Ordering::Relaxed) {
        return 0;
    }
    let (ep, _, ms) = SockObj::half(&sock.rx);
    let nonblock = sock.nonblocking() || dontwait;
    let deadline = if nonblock { now() } else { deadline_of(ms) };
    match ep.as_deref() {
        Some(Ep::Stream(st)) => {
            if let Err(e) = connected(st, nonblock, deadline) {
                return failn(e);
            }
            match st.read(buf, deadline) {
                Ok(n) => n as isize,
                Err(e) => failn(errno_of_net(e)),
            }
        }
        Some(Ep::Udp(u)) => loop {
            match u.recv(deadline) {
                Ok(d) => {
                    // (the peer as it is now: a `connect` of another thread may have set it while this one waited)
                    let peer = sock.rx.lock().peer;
                    if peer.is_some_and(|p| p != (d.src, d.port)) {
                        continue; // a connected UDP socket sees only its peer's datagrams
                    }
                    let n = d.payload.len().min(buf.len());
                    buf[..n].copy_from_slice(&d.payload[..n]);
                    if let Some(f) = from {
                        *f = Some((d.src, d.port));
                    }
                    return n as isize;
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
    let r = sock_send(&sock, data, dontwait, to);
    let broken = r < 0 && errno::get() == EPIPE;
    drop(sock);
    if broken && !nosignal {
        crate::sig::sigpipe();
        errno::set(EPIPE);
    }
    r
}

pub fn sock_send(sock: &SockRef, data: &[u8], dontwait: bool, to: Option<([u8; 4], u16)>) -> isize {
    if let Err(e) = ensure_udp(sock) {
        return failn(e);
    }
    let (ep, peer, ms) = SockObj::half(&sock.tx);
    let nonblock = sock.nonblocking() || dontwait;
    let deadline = if nonblock { now() } else { deadline_of(ms) };
    match ep.as_deref() {
        Some(Ep::Stream(st)) => {
            if let Err(e) = connected(st, nonblock, deadline) {
                return failn(e);
            }
            if data.is_empty() {
                return 0;
            }
            // blocking: all of it (the C contract of a blocking send); nonblocking: what fits
            if nonblock {
                match st.write(data, deadline) {
                    Ok(n) => n as isize,
                    Err(e) => failn(match e {
                        NetError::Stack(12) => EPIPE,
                        e => errno_of_net(e),
                    }),
                }
            } else {
                let mut done = 0;
                while done < data.len() {
                    match st.write(&data[done..], deadline) {
                        Ok(n) => done += n,
                        Err(e) => {
                            if done > 0 {
                                break;
                            }
                            return failn(if st.was_reset() && e == NetError::Stack(12) {
                                ECONNRESET
                            } else {
                                EPIPE
                            });
                        }
                    }
                }
                done as isize
            }
        }
        Some(Ep::Udp(u)) => {
            let Some((a, p)) = to.or(peer) else {
                return failn(EDESTADDRREQ);
            };
            if data.len() > proto::net::limits::UDP_MAX {
                return failn(EMSGSIZE);
            }
            match u.send_to(a, p, data) {
                Ok(()) => data.len() as isize,
                Err(e) => failn(errno_of_net(e)),
            }
        }
        Some(Ep::Listener(_)) | None => failn(if sock.stream { ENOTCONN } else { EINVAL }),
    }
}

#[no_mangle]
pub unsafe extern "C" fn send(fd: c_int, buf: *const c_void, n: usize, flags: c_int) -> isize {
    sendto(fd, buf, n, flags, core::ptr::null(), 0)
}

const MSG_DONTWAIT: c_int = 0x40;
const MSG_NOSIGNAL: c_int = 0x4000;
const MSG_OOB: c_int = 1;
const MSG_PEEK: c_int = 2;

#[no_mangle]
pub unsafe extern "C" fn sendto(
    fd: c_int,
    buf: *const c_void,
    n: usize,
    flags: c_int,
    to: *const c_void,
    tolen: u32,
) -> isize {
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return failn(e),
    };
    if flags & MSG_OOB != 0 {
        return failn(EOPNOTSUPP);
    }
    let dest = if to.is_null() {
        None
    } else {
        match addr_in(to, tolen) {
            Ok(a) => Some(a),
            Err(e) => return failn(e),
        }
    };
    let data: &[u8] = if n == 0 {
        &[]
    } else {
        core::slice::from_raw_parts(buf as *const u8, n)
    };
    send_signalling(
        sock,
        data,
        flags & MSG_DONTWAIT != 0,
        dest,
        flags & MSG_NOSIGNAL != 0,
    )
}

#[no_mangle]
pub unsafe extern "C" fn recv(fd: c_int, buf: *mut c_void, n: usize, flags: c_int) -> isize {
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
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return failn(e),
    };
    if flags & (MSG_OOB | MSG_PEEK) != 0 {
        return failn(EOPNOTSUPP);
    }
    if n == 0 {
        return 0;
    }
    let out = core::slice::from_raw_parts_mut(buf as *mut u8, n);
    let mut src = None;
    let r = sock_recv(&sock, out, flags & MSG_DONTWAIT != 0, Some(&mut src));
    if r >= 0 {
        if let Some(a) = src {
            put_addr(from, fromlen, a);
        }
    }
    r
}

#[no_mangle]
pub extern "C" fn shutdown(fd: c_int, how: c_int) -> c_int {
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    if !(0..=2).contains(&how) {
        return fail(EINVAL);
    }
    if how == 0 || how == 2 {
        sock.shut_rd.store(true, Ordering::Relaxed);
    }
    if how >= 1 {
        match sock.endpoint().as_deref() {
            Some(Ep::Stream(st)) if st.connect_outcome() == Some(Ok(())) => st.shutdown_write(),
            Some(Ep::Udp(_)) => {}
            _ => return fail(ENOTCONN),
        }
    }
    0
}

// ---------------------------------------------------------------------------------------------------- names and options

#[no_mangle]
pub unsafe extern "C" fn getsockname(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int {
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let (ep, bound) = {
        let s = sock.shared.lock();
        (s.ep.clone(), s.bound)
    };
    let a = match ep.as_deref() {
        Some(Ep::Stream(st)) => {
            st.connect_outcome();
            st.local()
        }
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
    let sock = match get(fd) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let a = match sock.endpoint().as_deref() {
        Some(Ep::Stream(st)) => {
            st.connect_outcome();
            st.remote()
        }
        Some(Ep::Udp(_)) => sock.tx.lock().peer,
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
    match set {
        SetOpt::Accept => {}
        SetOpt::SndBuf(v) => sock.shared.lock().snd_buf = v,
        SetOpt::RcvBuf(v) => sock.shared.lock().rcv_buf = v,
        SetOpt::RcvTimeoutMs(ms) => sock.rx.lock().ms = ms,
        SetOpt::SndTimeoutMs(ms) => sock.tx.lock().ms = ms,
        SetOpt::NoDelay(on) => sock.shared.lock().nodelay = on,
        SetOpt::LingerAbort(on) => sock.shared.lock().linger_abort = on,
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
            // the outcome of a nonblocking connect, once known; an error is reported once
            if let Some(ep) = sock.endpoint() {
                if let Ep::Stream(st) = &*ep {
                    if let Some(Err(e)) = st.connect_outcome() {
                        sock.note_error(&ep, sockshim::errno_of_status(e));
                    }
                }
            }
            core::mem::take(&mut sock.shared.lock().err)
        }
        (opt::SOL_SOCKET, opt::SO_REUSEADDR) => 1,
        (opt::SOL_SOCKET, opt::SO_SNDBUF) => sock.shared.lock().snd_buf as i32,
        (opt::SOL_SOCKET, opt::SO_RCVBUF) => sock.shared.lock().rcv_buf as i32,
        (opt::IPPROTO_TCP, opt::TCP_NODELAY) => i32::from(sock.shared.lock().nodelay),
        _ => return fail(ENOPROTOOPT),
    };
    core::ptr::copy_nonoverlapping(v.to_ne_bytes().as_ptr(), val as *mut u8, 4);
    *len = 4;
    0
}

const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 0o4000;

/// `fcntl` for the flag a socket descriptor supports.
pub fn sock_fcntl(sock: &SockRef, cmd: c_int, arg: c_int) -> c_int {
    match cmd {
        F_GETFL => 2 | if sock.nonblocking() { O_NONBLOCK } else { 0 },
        F_SETFL => {
            sock.nonblock
                .store(arg & O_NONBLOCK != 0, Ordering::Relaxed);
            0
        }
        1 | 2 => 0, // F_GETFD / F_SETFD
        _ => fail(EINVAL),
    }
}

// ---------------------------------------------------------------------------------------------------- poll and select

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

/// The current readiness of a socket and the objects whose signals can change it: `(revents, [(handle, mask)])`. It takes neither
/// half's lock, so that no call in progress holds it up (LSC4).
fn sock_ready(sock: &SockObj, events: i16) -> Result<(i16, Vec<(u64, u32)>), c_int> {
    let mut watch = Vec::new();
    let ep = sock.endpoint();
    let ev = match ep.as_deref() {
        Some(Ep::Stream(st)) => {
            // Another thread (in `connect`, or a `poll`) may read the notice that says how the connect ended before this one is
            // woken for it: the watch for that is taken first, so that an outcome after the look below still wakes this `poll`.
            let told = if st.is_connected() {
                None
            } else {
                st.connect_watch().map_err(errno_of_net)?
            };
            let outcome = if st.is_connected() {
                Some(Ok(()))
            } else {
                st.connect_outcome()
            };
            if outcome == Some(Ok(())) {
                let sigs = rt::sys::object_signals(st.socket()).a1 as u32;
                let readable = sigs & (sig::READABLE | sig::PEER_CLOSED | sig::WRITE_CLOSED) != 0;
                let writable = sigs & sig::WRITABLE != 0;
                let failed = st.failed();
                watch.push((
                    st.socket(),
                    sig::READABLE | sig::PEER_CLOSED | sig::WRITE_CLOSED | sig::WRITABLE,
                ));
                watch.push((st.channel(), sig::READABLE | sig::PEER_CLOSED));
                sockshim::poll_stream(events, readable, writable, failed)
            } else {
                watch.push((st.channel(), sig::READABLE | sig::PEER_CLOSED));
                watch.extend(told);
                if let (Some(Err(e)), Some(ep)) = (outcome, &ep) {
                    sock.note_error(ep, sockshim::errno_of_status(e));
                }
                sockshim::poll_connecting(events, outcome.is_some(), outcome.is_some())
            }
        }
        Some(Ep::Listener(l)) => {
            watch.push((l.channel(), sig::READABLE | sig::PEER_CLOSED));
            let sigs = rt::sys::object_signals(l.channel()).a1 as u32;
            let mut r = 0;
            if sigs & sig::READABLE != 0 {
                r |= sockshim::POLLIN;
            }
            if sigs & sig::PEER_CLOSED != 0 {
                r |= sockshim::POLLHUP;
            }
            r & (events | sockshim::POLLHUP)
        }
        Some(Ep::Udp(u)) => {
            watch.push((u.channel(), sig::READABLE | sig::PEER_CLOSED));
            let sigs = rt::sys::object_signals(u.channel()).a1 as u32;
            let mut r = sockshim::POLLOUT;
            if sigs & sig::READABLE != 0 {
                r |= sockshim::POLLIN;
            }
            if sigs & sig::PEER_CLOSED != 0 {
                r |= sockshim::POLLHUP;
            }
            r & (events | sockshim::POLLHUP)
        }
        None => 0,
    };
    Ok((ev, watch))
}

/// `poll`: sockets are checked now, and if none is ready the objects behind them are bound to a port and waited on.
/// Descriptors that are not sockets (files, standard streams) are always ready.
#[no_mangle]
pub unsafe extern "C" fn poll(fds: *mut PollFd, nfds: u64, timeout_ms: c_int) -> c_int {
    if fds.is_null() && nfds > 0 {
        return fail(EINVAL);
    }
    // (no descriptors is a plain timed wait, and a null pointer is not a slice)
    let list: &mut [PollFd] = if nfds == 0 {
        &mut []
    } else {
        core::slice::from_raw_parts_mut(fds, nfds as usize)
    };
    let deadline = if timeout_ms < 0 {
        NEVER
    } else {
        now() + timeout_ms as u64
    };
    let mut port = 0u64;
    loop {
        // a signal's handler that ran ends the call (`EINTR`), before and while it waits
        if crate::sig::deliver().ran {
            if port != 0 {
                rt::sys::handle_close(port);
            }
            return fail(4);
        }
        let mut ready = 0;
        let mut watch: Vec<(u64, u32)> = Vec::new();
        for p in list.iter_mut() {
            p.revents = 0;
            if p.fd < 0 {
                continue;
            }
            match crate::fd::socket_of(p.fd) {
                Ok(Some(sock)) => match sock_ready(&sock, p.events) {
                    Ok((r, w)) => {
                        p.revents = r;
                        watch.extend(w);
                    }
                    Err(e) => {
                        if port != 0 {
                            rt::sys::handle_close(port);
                        }
                        return fail(e);
                    }
                },
                Ok(None) => p.revents = p.events & (sockshim::POLLIN | sockshim::POLLOUT),
                Err(()) => p.revents = sockshim::POLLNVAL,
            }
            ready += i32::from(p.revents != 0);
        }
        if ready > 0 || timeout_ms == 0 || now() >= deadline {
            if port != 0 {
                rt::sys::handle_close(port);
            }
            return ready;
        }
        // nothing ready: wait for any of the objects (one-shot bindings on a fresh port), then look again
        if port != 0 {
            rt::sys::handle_close(port);
        }
        let p = rt::sys::port_create();
        if p.status != 0 {
            return fail(ENOBUFS);
        }
        port = p.a1 as u64;
        for (i, (h, mask)) in watch.iter().enumerate() {
            let _ =
                rt::sys::port_bind_flags(port, *h, *mask, i as u64, rt::abi::port_flags::ONESHOT);
        }
        let sigch = crate::sig::channel();
        if sigch != 0 {
            let _ = rt::sys::port_bind_flags(
                port,
                sigch,
                rt::abi::signals::READABLE,
                u64::MAX,
                rt::abi::port_flags::ONESHOT,
            );
        }
        // (no bindable object, such as a descriptor in the New state only: just sleep out the time)
        let _ = rt::sys::port_wait(port, deadline.min(now() + 1000));
    }
}

/// `<sys/select.h>`'s `FD_SETSIZE`: the descriptors an `fd_set` can name.
const FD_SETSIZE: usize = 256;

#[repr(C)]
pub struct FdSet {
    bits: [u64; FD_SETSIZE / 64],
}

#[no_mangle]
pub unsafe extern "C" fn select(
    n: c_int,
    r: *mut FdSet,
    w: *mut FdSet,
    e: *mut FdSet,
    tv: *const [i64; 2],
) -> c_int {
    // (a set holds no descriptor past FD_SETSIZE, so a larger `n` cannot be honoured: refused, not cut short)
    let n = match usize::try_from(n) {
        Ok(n) if n <= FD_SETSIZE => n,
        _ => return failn(EINVAL) as c_int,
    };
    let test = |s: *mut FdSet, i: usize| !s.is_null() && (*s).bits[i / 64] >> (i % 64) & 1 != 0;
    let mut fds = Vec::new();
    for i in 0..n {
        let mut ev = 0;
        if test(r, i) {
            ev |= sockshim::POLLIN;
        }
        if test(w, i) {
            ev |= sockshim::POLLOUT;
        }
        if ev != 0 || test(e, i) {
            fds.push(PollFd {
                fd: i as c_int,
                events: ev,
                revents: 0,
            });
        }
    }
    let timeout = if tv.is_null() {
        -1
    } else {
        (((*tv)[0] * 1000 + (*tv)[1] / 1000).clamp(0, i32::MAX as i64)) as c_int
    };
    let res = poll(fds.as_mut_ptr(), fds.len() as u64, timeout);
    if res < 0 {
        return res;
    }
    for s in [r, w, e] {
        if !s.is_null() {
            // (the words `n` reaches: a caller's set may be no longer than that)
            (&mut (*s).bits)[..n.div_ceil(64)].fill(0);
        }
    }
    let mut count = 0;
    for p in &fds {
        let i = p.fd as usize;
        let mut hit = false;
        if p.revents & (sockshim::POLLIN | sockshim::POLLHUP | sockshim::POLLERR) != 0
            && p.events & sockshim::POLLIN != 0
            && !r.is_null()
        {
            (*r).bits[i / 64] |= 1 << (i % 64);
            hit = true;
        }
        if p.revents & (sockshim::POLLOUT | sockshim::POLLERR) != 0
            && p.events & sockshim::POLLOUT != 0
            && !w.is_null()
        {
            (*w).bits[i / 64] |= 1 << (i % 64);
            hit = true;
        }
        count += i32::from(hit);
    }
    count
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
