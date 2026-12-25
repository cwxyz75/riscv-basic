//! The client of the network stack (S8, NET-SPEC 7.5): a typed request/reply connection over a registry-opened channel
//! (`/svc/net`, `/svc/net-priv`, `/svc/net-config`), and UDP and ICMP-echo endpoints on channels of their own. Every call
//! takes a **deadline**, and `u64::MAX` is none: the call waits for the stack's answer, which carries the network's own timeouts (NET-SPEC 7.5). rt supplies no default deadline. `Net::connect` is one open that returns at once: the registry holds it until the stack publishes the
//! name (OD420), so nothing here retries or backs off.
//!
//! The threads of a process share these objects: the calls take `&self`. A request is one `channel_call`, so requests of several
//! threads are under way at once on one connection, each getting its own reply.
//!
//! **A stream's state is on its socket** (SKT1, S9-SPEC 8.5 as amended on 2026-12-20): `bits::CONNECTED`, `CONNECT_FAILED`, `FIN` and `RESET` are user
//! bits the stack sets on the client's socket end, levels that every holder sees, and the rest (the addresses, the options, the pending error) is
//! `Stream::query`, a call. Nothing is told once to whoever reads first, so the stream keeps no state of its own but the addresses it has learned. The
//! calls here **try once** (`try_read`, `try_write`, `try_accept`, `try_recv`: `NetError::WouldBlock` is "not now") and say what to wait for
//! (`Stream::read_wait` and its kin: an object and the signals); the C library waits there through the one wait that hears signals. A Rust program uses the
//! thin waiting wrappers below (`read`, `write`, `accept`, `recv`), which are a try and an `object_wait` with the caller's deadline.

use crate::fs::Fs;
use crate::rpc;
use crate::sync::Mutex;
use crate::sys;
use abi::signals;
use abi::status::Status;
use core::sync::atomic::{AtomicU32, Ordering};
use falloc::{FVec, NoMemory, Reserved};
use proto::net::{self as pn, EpEvent, Info, Request};

/// The largest reply of the stack's service channel: `GetArp` with a full neighbour table (16,388 bytes; `GetStats` is about 1,200 and cannot
/// be more than 341 pairs, which `const _` below holds to).
const REPLY_MAX: usize = 4 + 16 * pn::limits::ARP_MAX;
const _: () = assert!(REPLY_MAX >= 4 + 16 * pn::limits::ARP_MAX && REPLY_MAX >= 4 + 12 * 341);

/// A zeroed buffer for a reply, or `None` when the heap cannot give 16 KiB (the call then fails with the system's `NoMemory`, it does not abort).
fn reply_buffer() -> Option<FVec<u8>> {
    let mut v = FVec::try_with_capacity(REPLY_MAX).ok()?;
    v.try_resize(REPLY_MAX, 0).ok()?;
    Some(v)
}

impl From<NoMemory> for NetError {
    fn from(_: NoMemory) -> NetError {
        NetError::Sys(Status::NoMemory.code())
    }
}

/// A request/reply connection to the stack.
pub struct Net {
    ch: u64,
    txid: AtomicU32,
}

/// What a receive into the caller's buffer says of the datagram it took (or peeked at): the payload is in the buffer, as much of it as fitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Received {
    pub src: [u8; 4],
    pub port: u16,
    /// The datagram's real length, which may be more than the buffer held (`MSG_TRUNC` gives it).
    pub len: usize,
    /// How many datagrams the stack dropped for this endpoint since the previous one.
    pub dropped: u32,
}

/// What a datagram receive returns.
#[derive(Debug, PartialEq, Eq)]
pub struct Datagram {
    pub src: [u8; 4],
    pub port: u16,
    pub payload: FVec<u8>,
    /// How many datagrams the stack dropped for this endpoint since the previous one.
    pub dropped: u32,
}

/// An echo reply.
#[derive(Debug, PartialEq, Eq)]
pub struct EchoReply {
    pub src: [u8; 4],
    pub seq: u16,
    pub ttl: u8,
    pub payload: FVec<u8>,
}

/// Why a call failed: a kernel status, the stack's status, or no answer in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    Sys(i32),
    Stack(i32),
    TimedOut,
    /// The wait was interrupted (a signal): the call did not finish (NR13: the C library's `EINTR`, never `EAGAIN`).
    Interrupted,
    Closed,
    Garbled,
    /// A `try_` call that would have to wait: nothing to take (or no room) now. The object and signals to wait for are the type's `*_wait`.
    WouldBlock,
}

impl Net {
    /// Wrap a connection (the channel `Fs::open` returned for the name).
    pub fn new(ch: u64) -> Net {
        Net {
            ch,
            txid: AtomicU32::new(0),
        }
    }

    pub fn channel(&self) -> u64 {
        self.ch
    }

    /// Open `name` (`net`, `net-priv` or `net-config`) under the `/svc` directory `svc`: one open, which returns at once (OD420). When the stack
    /// has not published the name yet, or is restarting, the registry holds the open and the first call on the connection is answered when
    /// the stack is there, under that call's own deadline. A restart later is seen as the connection's peer closing; a new `connect` waits for the
    /// new instance the same way.
    pub fn connect(svc: &mut Fs, name: &[u8]) -> Result<Net, NetError> {
        match svc.open(name, 0, proto::file::rights::READ) {
            Ok(fs) => Ok(Net::new(fs.ch)),
            Err(e) => Err(NetError::Sys(e.status())),
        }
    }

    /// One request and its reply, with an optional handle to send. `(stack status, body)`.
    pub fn call(
        &self,
        r: &Request,
        send: Option<u64>,
        deadline: u64,
    ) -> Result<(i32, FVec<u8>), NetError> {
        let hs = [send.unwrap_or(0)];
        self.call_with(r, &hs[..usize::from(send.is_some())], deadline)
    }

    /// As `call`, with any number of handles (S9's `Accept` carries two). On a failed send every handle is closed here;
    /// on a sent request the stack owns them.
    pub fn call_with(
        &self,
        r: &Request,
        send: &[u64],
        deadline: u64,
    ) -> Result<(i32, FVec<u8>), NetError> {
        let txid = self.txid.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let req = pn::encode_request(txid, 0, r);
        let Some(mut rep) = reply_buffer() else {
            for &h in send {
                sys::handle_close(h);
            }
            return Err(NetError::Sys(Status::NoMemory.code()));
        };
        // One call, once (OD421): a stack that does not answer by the deadline leaves the outcome unknown (`TimedOut`), and a program that needs to know asks
        // the stack about the state; nothing is sent again.
        match rpc::call(self.ch, &req, send, &mut rep, &mut [], deadline) {
            Ok((len, _)) => {
                let Some((_, status, body)) = pn::decode_reply(&rep[..len]) else {
                    return Err(NetError::Garbled);
                };
                Ok((status, FVec::try_from_slice(body)?))
            }
            Err(e) => {
                for &h in send {
                    sys::handle_close(h);
                }
                let s = e.status();
                if s == Status::Interrupted.code() {
                    Err(NetError::Interrupted)
                } else if s == Status::TimedOut.code() {
                    Err(NetError::TimedOut)
                } else if s == Status::PeerClosed.code()
                    || (s == Status::BadHandle.code() && self.is_gone())
                {
                    Err(NetError::Closed) // (BAD_HANDLE: `hang_up` by another thread)
                } else {
                    Err(NetError::Sys(s))
                }
            }
        }
    }

    /// Whether the connection is over: the stack is gone, or the handle has been closed (`hang_up`).
    pub fn is_gone(&self) -> bool {
        let r = sys::object_signals(self.ch);
        r.status != 0 || r.a1 as u32 & signals::PEER_CLOSED != 0
    }

    /// Give the connection up: the handle is closed, and a call of another thread on it ends with `Closed`.
    pub fn hang_up(&self) {
        sys::handle_close(self.ch);
    }

    fn ok(&self, r: &Request, send: Option<u64>, deadline: u64) -> Result<FVec<u8>, NetError> {
        match self.call(r, send, deadline)? {
            (0, body) => Ok(body),
            (s, _) => Err(NetError::Stack(s)),
        }
    }

    pub fn info(&self, deadline: u64) -> Result<Info, NetError> {
        let b = self.ok(&Request::Info, None, deadline)?;
        pn::decode_info(&b).ok_or(NetError::Garbled)
    }

    pub fn set_config(
        &self,
        addr: [u8; 4],
        mask: [u8; 4],
        gateway: [u8; 4],
        dns: [u8; 4],
        deadline: u64,
    ) -> Result<(), NetError> {
        self.ok(
            &Request::SetConfig {
                addr,
                mask,
                gateway,
                dns,
            },
            None,
            deadline,
        )
        .map(|_| ())
    }

    pub fn clear_config(&self, deadline: u64) -> Result<(), NetError> {
        self.ok(&Request::ClearConfig, None, deadline).map(|_| ())
    }

    pub fn arp(&self, deadline: u64) -> Result<FVec<pn::ArpRow>, NetError> {
        let b = self.ok(&Request::GetArp, None, deadline)?;
        // (`proto::net`'s decoders still build an `alloc` vector, until FA10: its rows move into ours)
        Ok(FVec::try_collect(
            pn::decode_arp(&b).ok_or(NetError::Garbled)?,
        )?)
    }

    pub fn stats(&self, deadline: u64) -> Result<FVec<(u16, u64)>, NetError> {
        let b = self.ok(&Request::GetStats, None, deadline)?;
        Ok(FVec::try_collect(
            pn::decode_stats(&b).ok_or(NetError::Garbled)?,
        )?)
    }

    fn open_endpoint(
        &self,
        kind: u16,
        port: u16,
        addr: [u8; 4],
        oflags: u32,
        deadline: u64,
    ) -> Result<(u64, FVec<u8>), NetError> {
        self.open_endpoint_with(kind, port, addr, oflags, (0, 0, 0), deadline)
    }

    /// `open_endpoint` with a listener's `(backlog, snd_buf, rcv_buf)`.
    fn open_endpoint_with(
        &self,
        kind: u16,
        port: u16,
        addr: [u8; 4],
        oflags: u32,
        (backlog, snd_buf, rcv_buf): (u32, u32, u32),
        deadline: u64,
    ) -> Result<(u64, FVec<u8>), NetError> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(NetError::Sys(c.status));
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        match self.ok(
            &Request::Open {
                kind,
                local_port: port,
                local_addr: addr,
                oflags,
                backlog,
                snd_buf,
                rcv_buf,
            },
            Some(theirs),
            deadline,
        ) {
            Ok(b) => Ok((mine, b)),
            Err(e) => {
                sys::handle_close(mine);
                Err(e)
            }
        }
    }

    /// Bind a UDP endpoint (`port` 0: an ephemeral one).
    pub fn open_udp(&self, port: u16, oflags: u32, deadline: u64) -> Result<Udp, NetError> {
        let (ch, body) = self.open_endpoint(pn::kind::UDP, port, [0; 4], oflags, deadline)?;
        let (port, _) = pn::decode_open_reply(&body).ok_or(NetError::Garbled)?;
        Ok(Udp {
            ch,
            port,
            cookie: AtomicU32::new(0),
            reading: Mutex::new(()),
        })
    }

    pub fn open_echo(&self, deadline: u64) -> Result<Echo, NetError> {
        let (ch, _) = self.open_endpoint(pn::kind::ICMP_ECHO, 0, [0; 4], 0, deadline)?;
        Ok(Echo { ch, cookie: 0 })
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        sys::handle_close(self.ch);
    }
}

/// Take the endpoint event that is queued, if there is one.
fn try_event(ch: u64) -> Result<Option<FVec<u8>>, NetError> {
    let mut buf = FVec::try_with_capacity(2048)?;
    buf.try_resize(2048, 0)?;
    let rd = sys::channel_read(ch, buf.as_mut_ptr(), buf.len(), core::ptr::null_mut(), 0);
    if rd.status == Status::ShouldWait.code() {
        return Ok(None);
    }
    if rd.status != 0 {
        return Err(NetError::Closed);
    }
    buf.truncate(rd.a1);
    Ok(Some(buf))
}

/// Wait until an endpoint's channel has something (or its peer is gone): whether the peer is gone.
/// Whether the peer of the channel has gone (a handle that cannot be looked at counts as gone).
fn peer_closed(ch: u64) -> bool {
    let r = sys::object_signals(ch);
    r.status != 0 || r.a1 as u32 & signals::PEER_CLOSED != 0
}

fn wait_event(ch: u64, deadline: u64) -> Result<bool, NetError> {
    let wait = sys::object_wait(ch, signals::READABLE | signals::PEER_CLOSED, deadline);
    if wait.status != 0 {
        return Err(NetError::TimedOut);
    }
    Ok(wait.a1 as u32 & signals::PEER_CLOSED != 0)
}

/// Read the next endpoint event, waiting until `deadline`.
fn next_event(ch: u64, deadline: u64) -> Result<FVec<u8>, NetError> {
    loop {
        let closed = wait_event(ch, deadline)?;
        match try_event(ch)? {
            Some(b) => return Ok(b),
            None if closed => return Err(NetError::Closed),
            None => {}
        }
    }
}

fn send_msg(ch: u64, b: &[u8]) -> Result<(), NetError> {
    let w = sys::channel_write(ch, b.as_ptr(), b.len(), core::ptr::null(), 0);
    match w.status {
        0 => Ok(()),
        s if s == Status::PeerClosed.code() => Err(NetError::Closed),
        s => Err(NetError::Sys(s)),
    }
}

/// What a failed `object_wait` is: the deadline, or the wait's own failure (an interrupt, no memory), which is not a deadline.
fn wait_failed(status: i32) -> NetError {
    if status == Status::TimedOut.code() {
        NetError::TimedOut
    } else if status == Status::Interrupted.code() {
        NetError::Interrupted
    } else {
        NetError::Sys(status)
    }
}

/// A UDP endpoint.
pub struct Udp {
    ch: u64,
    pub port: u16,
    cookie: AtomicU32,
    /// Held over one nonblocking read of the channel: a message another thread's read holds out leaves the channel readable, and
    /// a second reader would go round between the wait and the read until that copy ends.
    reading: Mutex<()>,
}

impl Udp {
    /// Send a datagram. Fire and forget: a later failure (no route) arrives as a `Notice` from `recv`.
    pub fn send_to(&self, dst: [u8; 4], port: u16, payload: &[u8]) -> Result<(), NetError> {
        let cookie = self.cookie.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        send_msg(self.ch, &pn::encode_send_udp(cookie, dst, port, payload))
    }

    /// The next datagram, waiting until `deadline`: a try and an `object_wait` (the C library waits through its own wait instead, which hears signals).
    pub fn recv(&self, deadline: u64) -> Result<Datagram, NetError> {
        loop {
            match self.try_recv() {
                Err(NetError::WouldBlock) => {
                    let (object, mask) = self.recv_wait();
                    let w = sys::object_wait(object, mask, deadline);
                    if w.status != 0 {
                        return Err(wait_failed(w.status));
                    }
                }
                r => return r,
            }
        }
    }

    /// The object and signals that say a datagram may be waiting, or that the stack has gone.
    pub fn recv_wait(&self) -> (u64, u32) {
        (self.ch, signals::READABLE | signals::PEER_CLOSED)
    }

    /// [`Udp::recv_wait`] and the endpoint's error bit too: for a socket that may be connected, whose blocked call ends with `ECONNREFUSED` when a port
    /// unreachable comes back. A caller waits on this only after it has found the bit down (`error_pending`), or it would not wait at all.
    pub fn recv_wait_with_error(&self) -> (u64, u32) {
        (
            self.ch,
            signals::READABLE | signals::PEER_CLOSED | pn::udp_bits::ERROR,
        )
    }

    /// The next datagram: `WouldBlock` if none is queued, `Closed` when the stack has gone and nothing is left. Notices are skipped.
    pub fn try_recv(&self) -> Result<Datagram, NetError> {
        let mut buf = FVec::try_with_capacity(proto::net::limits::UDP_MAX)?;
        buf.try_resize(proto::net::limits::UDP_MAX, 0)?;
        let r = self.try_recv_into(&mut buf, false)?;
        buf.truncate(r.len.min(buf.len()));
        Ok(Datagram {
            src: r.src,
            port: r.port,
            payload: buf,
            dropped: r.dropped,
        })
    }

    /// The next datagram, read into `buf` (NET-SPEC 7.5): `WouldBlock` if none is queued, `Closed` when the stack has gone and nothing is left. The message is
    /// read once, into a buffer on the stack (the header is parsed there), and its payload copied to `buf`: nothing is allocated. What does not fit is dropped,
    /// and [`Received::len`] says how long the datagram was. With `peek` the datagram stays queued (`channel_read`'s PEEK, IPK3), so the next call sees it again.
    /// Notices are skipped.
    pub fn try_recv_into(&self, buf: &mut [u8], peek: bool) -> Result<Received, NetError> {
        const MSG: usize = pn::EP_EVENT_HEADER + proto::net::limits::UDP_MAX;
        let mut msg = [0u8; MSG];
        loop {
            // (looked at before the read: a close seen with nothing queued after it is the end)
            let closed = peer_closed(self.ch);
            let _one = self.reading.lock();
            let rd = if peek {
                sys::channel_peek(self.ch, msg.as_mut_ptr(), msg.len())
            } else {
                sys::channel_read(
                    self.ch,
                    msg.as_mut_ptr(),
                    msg.len(),
                    core::ptr::null_mut(),
                    0,
                )
            };
            if rd.status == Status::ShouldWait.code() {
                return Err(if closed {
                    NetError::Closed
                } else {
                    NetError::WouldBlock
                });
            }
            if rd.status != 0 {
                return Err(NetError::Closed);
            }
            let got = rd.a1.min(msg.len());
            match pn::take_datagram(&msg[..got], buf) {
                pn::Taken::Datagram {
                    dropped,
                    src,
                    port,
                    len,
                } => {
                    return Ok(Received {
                        src,
                        port,
                        len,
                        dropped,
                    })
                }
                // a notice in front of the datagram is taken out of the way (a peek leaves it, so it is read for real here)
                pn::Taken::Notice => {
                    if peek {
                        let _ = sys::channel_read(
                            self.ch,
                            msg.as_mut_ptr(),
                            msg.len(),
                            core::ptr::null_mut(),
                            0,
                        );
                    }
                }
                // (a garbled message is taken out as well, a peek's too: it is never left to fail every later call)
                pn::Taken::Garbled => {
                    if peek {
                        let _ = sys::channel_read(
                            self.ch,
                            msg.as_mut_ptr(),
                            msg.len(),
                            core::ptr::null_mut(),
                            0,
                        );
                    }
                    return Err(NetError::Garbled);
                }
            }
        }
    }

    /// `Query`: the stack's record of the endpoint (a call, answered at once): the binding, the peer if connected and the pending error. With `take_error` the
    /// error is taken, once for every holder of the endpoint, and the error bit goes down ([`Udp::error_pending`]).
    pub fn query(&self, take_error: bool) -> Result<pn::QueryReply, NetError> {
        let (status, body) = ep_call(self.ch, &pn::encode_query(take_error), &[], u64::MAX)?;
        if status != 0 {
            return Err(NetError::Stack(status));
        }
        pn::decode_query_reply(&body).ok_or(NetError::Garbled)
    }

    /// Connect to `peer`, or (`None`) disconnect (a call, answered at once): from then on the stack delivers only the peer's datagrams (NET-SPEC 6.6).
    pub fn connect(&self, peer: Option<([u8; 4], u16)>) -> Result<(), NetError> {
        let (status, _) = ep_call(self.ch, &pn::encode_connect_udp(peer), &[], u64::MAX)?;
        match status {
            0 => Ok(()),
            s => Err(NetError::Stack(s)),
        }
    }

    /// Whether the endpoint's error bit is up: a port unreachable came back from its peer and `Query` has not taken it.
    pub fn error_pending(&self) -> bool {
        let r = sys::object_signals(self.ch);
        r.status == 0 && r.a1 as u32 & pn::udp_bits::ERROR != 0
    }

    pub fn channel(&self) -> u64 {
        self.ch
    }
}

impl Drop for Udp {
    fn drop(&mut self) {
        sys::handle_close(self.ch);
    }
}

/// An ICMP echo endpoint.
pub struct Echo {
    ch: u64,
    cookie: u32,
}

impl Echo {
    /// Send one echo request and wait for its reply (a reply for a different sequence is skipped); `TimedOut` if none comes.
    pub fn ping(
        &mut self,
        dst: [u8; 4],
        seq: u16,
        payload: &[u8],
        deadline: u64,
    ) -> Result<EchoReply, NetError> {
        self.cookie = self.cookie.wrapping_add(1);
        send_msg(
            self.ch,
            &pn::encode_send_echo(self.cookie, dst, seq, payload),
        )?;
        loop {
            let b = next_event(self.ch, deadline)?;
            match pn::decode_ep_event(&b) {
                Some(EpEvent::EchoReply {
                    src,
                    seq: s,
                    ttl,
                    payload,
                    ..
                }) if s == seq => {
                    return Ok(EchoReply {
                        src,
                        seq: s,
                        ttl,
                        payload: FVec::try_from_slice(payload)?,
                    })
                }
                Some(EpEvent::EchoReply { .. }) => continue,
                Some(EpEvent::Notice {
                    code: pn::notice::SEND_FAILED,
                    detail,
                    ..
                }) => return Err(NetError::Stack(detail as i32)),
                Some(EpEvent::Notice { .. }) => continue,
                _ => return Err(NetError::Garbled),
            }
        }
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        sys::handle_close(self.ch);
    }
}

// ---------------------------------------------------------------------------------------------- streams (S9, 8.6)

impl Net {
    /// Open a TCP connection (S9-SPEC 8.6). `snd_buf` and `rcv_buf` of 0 take the stack's defaults; `deadline` bounds the whole
    /// connect (the stack's own SYN limit is 15 s, so a deadline above that sees the stack's answer, not this timeout).
    pub fn connect_stream(
        &self,
        dst: [u8; 4],
        port: u16,
        oflags: u32,
        snd_buf: u32,
        rcv_buf: u32,
        deadline: u64,
    ) -> Result<Stream, NetError> {
        let s = self.begin_connect(dst, port, oflags, snd_buf, rcv_buf, deadline)?;
        s.finish_connect(deadline)?;
        Ok(s)
    }

    /// Start a TCP connection without waiting for it: the stream exists, the `Connect` call was answered (**started**: a refusal is this call's
    /// `Err(Stack(status))`), and `finish_connect` (or `link`, which never waits) says how it ended: a bit of the socket. `deadline` bounds the call
    /// to the stack only.
    pub fn begin_connect(
        &self,
        dst: [u8; 4],
        port: u16,
        oflags: u32,
        snd_buf: u32,
        rcv_buf: u32,
        deadline: u64,
    ) -> Result<Stream, NetError> {
        let (ch, _) = self.open_endpoint(pn::kind::TCP_STREAM, 0, [0; 4], oflags, deadline)?;
        let pair = sys::socket_create();
        if pair.status != 0 {
            sys::handle_close(ch);
            return Err(NetError::Sys(pair.status));
        }
        let (mine, theirs) = (pair.a1 as u64, pair.a2 as u64);
        let msg = pn::encode_connect(dst, port, snd_buf, rcv_buf);
        // (a call: on a failed send the handle is closed here, on a sent one the stack owns it, and says at once whether the connect started)
        let started = ep_call(ch, &msg, &[theirs], deadline);
        match started {
            Ok((0, _)) => Ok(Stream::new(ch, mine)),
            Ok((status, _)) => {
                sys::handle_close(mine);
                sys::handle_close(ch);
                Err(NetError::Stack(status))
            }
            Err(e) => {
                sys::handle_close(mine);
                sys::handle_close(ch);
                Err(e)
            }
        }
    }

    /// Listen on `port` with a backlog of `backlog` connections (the stack clamps it to `[1, SOMAXCONN]`) and post **one** accept: the
    /// connections that arrive wait in the stack's accept queue, and each `accept` posts the next. A `backlog` of 0 posts nothing (the
    /// caller posts by hand with the sizes it wants); the stack's backlog is then 1. The connections are made with the default buffers.
    pub fn listen_stream(
        &self,
        port: u16,
        backlog: usize,
        oflags: u32,
        deadline: u64,
    ) -> Result<Listener, NetError> {
        self.listen_stream_with(port, backlog, oflags, (0, 0), deadline)
    }

    /// `listen_stream` with the listener's buffer sizes (`SO_SNDBUF` and `SO_RCVBUF`; 0 the defaults), which its queued connections have.
    pub fn listen_stream_with(
        &self,
        port: u16,
        backlog: usize,
        oflags: u32,
        (snd_buf, rcv_buf): (u32, u32),
        deadline: u64,
    ) -> Result<Listener, NetError> {
        let asked = backlog.min(pn::limits::SOMAXCONN as usize) as u32;
        let (ch, body) = self.open_endpoint_with(
            pn::kind::TCP_LISTENER,
            port,
            [0; 4],
            oflags,
            (asked, snd_buf, rcv_buf),
            deadline,
        )?;
        let (port, _) = pn::decode_open_reply(&body).ok_or(NetError::Garbled)?;
        let l = Listener {
            ch,
            port,
            bufs: (snd_buf, rcv_buf),
            posted: Mutex::new(Posted {
                list: svc::PostedSet::new(),
                owes_post: false,
            }),
        };
        if backlog > 0 {
            l.post(snd_buf, rcv_buf)?;
        }
        Ok(l)
    }
}

/// A listening endpoint with its posted accepts.
pub struct Listener {
    ch: u64,
    pub port: u16,
    /// The buffer sizes the listener's own accepts ask for (its `SO_SNDBUF` and `SO_RCVBUF`).
    bufs: (u32, u32),
    /// Held while an accept is posted and while an event is taken and matched with its accept (so that no thread sees the answer to
    /// an accept another has not yet noted); never across a wait.
    posted: Mutex<Posted>,
}

struct Posted {
    /// `(cookie, the new stream's channel, its socket end)` for each accept the stack holds.
    list: svc::PostedSet<(u64, u64, u32, u32)>,
    /// No accept is posted, and nothing the stack sends will say that a connection can be taken: the last post failed here (no handle for it,
    /// the channel's refusal), or the stack refused it for a reason its `ROOM` does not cure. Cleared by a post that was made.
    owes_post: bool,
}

impl Listener {
    /// Post one more accept: a fresh channel and socket pair, whose client ends stay here until a SYN takes them.
    pub fn post(&self, snd_buf: u32, rcv_buf: u32) -> Result<(), NetError> {
        self.post_in(&mut self.posted.lock(), snd_buf, rcv_buf)
    }

    fn post_in(&self, p: &mut Posted, snd_buf: u32, rcv_buf: u32) -> Result<(), NetError> {
        // (the room for the accept's row is made before anything is posted: a post that was written cannot be unwritten)
        if p.list.reserve().is_err() {
            p.owes_post = true;
            return Err(NetError::Sys(Status::NoMemory.code()));
        }
        let chan = sys::channel_create();
        if chan.status != 0 {
            p.owes_post = true;
            return Err(NetError::Sys(chan.status));
        }
        let (cmine, ctheirs) = (chan.a1 as u64, chan.a2 as u64);
        let pair = sys::socket_create();
        if pair.status != 0 {
            sys::handle_close(cmine);
            sys::handle_close(ctheirs);
            p.owes_post = true;
            return Err(NetError::Sys(pair.status));
        }
        let (smine, stheirs) = (pair.a1 as u64, pair.a2 as u64);
        // (a cookie is never one of an accept the stack still holds, however many accepts have been posted: the counter wraps past 2^32)
        let cookie = p.list.fresh_cookie();
        let msg = pn::encode_accept(cookie, snd_buf, rcv_buf);
        let hs = [ctheirs, stheirs];
        let w = sys::channel_write(self.ch, msg.as_ptr(), msg.len(), hs.as_ptr(), 2);
        if w.status != 0 {
            for h in [cmine, ctheirs, smine, stheirs] {
                sys::handle_close(h);
            }
            p.owes_post = true;
            return Err(if w.status == Status::PeerClosed.code() {
                NetError::Closed
            } else {
                NetError::Sys(w.status)
            });
        }
        p.list
            .insert(cookie, (cmine, smine, snd_buf, rcv_buf))
            .reserved();
        p.owes_post = false;
        Ok(())
    }

    /// Wait (until `deadline`) for the next connection and post the accept after it: a try and an `object_wait` (the C library waits through its own
    /// wait instead, which hears signals).
    pub fn accept(&self, deadline: u64) -> Result<Stream, NetError> {
        loop {
            match self.try_accept() {
                Err(NetError::WouldBlock) => {
                    let (object, mask) = self.accept_wait();
                    let w = sys::object_wait(object, mask, deadline);
                    if w.status != 0 {
                        return Err(wait_failed(w.status));
                    }
                }
                r => return r,
            }
        }
    }

    /// The object and signals that say a connection may be waiting, or that the stack has gone.
    pub fn accept_wait(&self) -> (u64, u32) {
        (self.ch, signals::READABLE | signals::PEER_CLOSED)
    }

    /// The next connection if one has been accepted, posting the accept after it; `WouldBlock` if none has. With no accept posted (the last one was
    /// refused), post one first: a refusal is this call's error, never a hang.
    pub fn try_accept(&self) -> Result<Stream, NetError> {
        loop {
            {
                let mut p = self.posted.lock();
                if p.list.is_empty() {
                    self.post_in(&mut p, self.bufs.0, self.bufs.1)?;
                }
            }
            let mut p = self.posted.lock();
            // (looked at before the read: a close seen with nothing queued after it is the end)
            let closed = peer_closed(self.ch);
            let Some(b) = try_event(self.ch)? else {
                // (nothing, or another thread took it)
                return Err(if closed {
                    NetError::Closed
                } else {
                    NetError::WouldBlock
                });
            };
            match pn::decode_ep_event(&b) {
                Some(EpEvent::ConnInfo {
                    code: pn::notice::ACCEPTED,
                    cookie,
                    local,
                    remote,
                }) => {
                    let Some((ch, sock, snd, rcv)) = p.list.take(cookie) else {
                        continue;
                    };
                    // (a replacement with the same buffers, so the backlog keeps its size in bytes)
                    let _ = self.post_in(&mut p, snd, rcv);
                    return Ok(Stream::accepted(ch, sock, (local, remote)));
                }
                // a refused post (quota, a bad handle): forget that accept and give its handles back
                Some(EpEvent::Notice {
                    code: pn::notice::CONNECT_FAILED,
                    cookie,
                    detail,
                }) => {
                    if let Some((c, s, _, _)) = p.list.take(cookie) {
                        sys::handle_close(c);
                        sys::handle_close(s);
                        // the last accept the stack held was refused (its account or its heap is full): nothing will ever come, so
                        // say why now. A refusal is a plain failure of this call; the next `accept` posts again.
                        if p.list.is_empty() {
                            // (a refusal `ROOM` follows says so itself; any other is the listener's to try again, and says so by being readable)
                            p.owes_post = detail as i32 != pn::status::NO_BUFFERS
                                && detail as i32 != pn::status::NO_MEMORY;
                            return Err(NetError::Stack(detail as i32));
                        }
                    }
                }
                // (`QUEUED` and `ROOM` are hints for a client that watches the channel: a call reads past them. Nothing here waits for the answer to
                // the accept it posted: a call that was not to wait returns what it has, and the answer is an event the next call or the
                // watcher sees)
                Some(EpEvent::Notice { .. }) => {}
                _ => return Err(NetError::Garbled),
            }
        }
    }

    pub fn channel(&self) -> u64 {
        self.ch
    }

    /// No accept is posted and nothing will say that one can be (the replacement could not be made here, or the stack refused the last for
    /// a reason that `ROOM` does not cure): a connection may wait in the stack's queue with nothing to bring it. A client that watches the listener counts that as a connection waiting (Linux's
    /// listener is readable while its queue is not empty): its next `accept` posts, or fails plainly with the reason.
    pub fn needs_post(&self) -> bool {
        self.posted.lock().owes_post
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        while let Some((c, s, _, _)) = self.posted.get_mut().list.pop_first() {
            sys::handle_close(c);
            sys::handle_close(s);
        }
        sys::handle_close(self.ch);
    }
}

/// (local address and port, remote address and port) of a connection.
type Tuple4 = (([u8; 4], u16), ([u8; 4], u16));

/// Where a stream's connect is, as its socket's bits say (`Stream::link`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    /// The connect is under way (or the stream has not been told).
    Connecting,
    /// The connection was established (it may have ended since: `Stream::ended`).
    Up,
    /// The connect failed, or the stack went before it was established; `Stream::query` (taking the error) says why.
    Failed,
}

/// A TCP connection: its endpoint channel (calls: `Query`, `Connect`) and its socket (the bytes, and the connection's state as user bits).
pub struct Stream {
    ch: u64,
    sock: u64,
    /// The two addresses of the connection, once known (they cannot change): given by an accept, else asked of the stack the first time a caller wants
    /// them. Held only for a copy.
    addrs: Mutex<Option<Tuple4>>,
}

impl Stream {
    fn new(ch: u64, sock: u64) -> Stream {
        Stream {
            ch,
            sock,
            addrs: Mutex::new(None),
        }
    }

    /// A stream the stack accepted for us: connected, with the addresses its notice carried.
    fn accepted(ch: u64, sock: u64, t: Tuple4) -> Stream {
        Stream {
            ch,
            sock,
            addrs: Mutex::new(Some(t)),
        }
    }

    /// A second holder of the same connection: duplicates of both handles (a program that gave a handle to another thread or process, as a fork does).
    /// Every holder sees the same bits and the same record in the stack.
    pub fn duplicate(&self) -> Result<Stream, NetError> {
        let rights = abi::rights::Rights::SAME.0;
        let sock = sys::handle_duplicate(self.sock, rights);
        if sock.status != 0 {
            return Err(NetError::Sys(sock.status));
        }
        let ch = sys::handle_duplicate(self.ch, rights);
        if ch.status != 0 {
            sys::handle_close(sock.a1 as u64);
            return Err(NetError::Sys(ch.status));
        }
        let s = Stream::new(ch.a1 as u64, sock.a1 as u64);
        *s.addrs.lock() = *self.addrs.lock();
        Ok(s)
    }

    /// The socket's signals now (0 if it cannot be looked at).
    fn signals(&self) -> u32 {
        let r = sys::object_signals(self.sock);
        if r.status == 0 {
            r.a1 as u32
        } else {
            0
        }
    }

    /// Where the connect is. A stack that went before the connection was established (the socket peer-closed with neither bit) is a failed connect.
    pub fn link(&self) -> Link {
        Self::link_of(self.signals())
    }

    /// `link` for signals already read.
    pub fn link_of(sig: u32) -> Link {
        if sig & pn::bits::CONNECTED != 0 {
            Link::Up
        } else if sig & (pn::bits::CONNECT_FAILED | signals::PEER_CLOSED) != 0 {
            Link::Failed
        } else {
            Link::Connecting
        }
    }

    /// Whether the connection has been established (it may have ended since).
    pub fn is_connected(&self) -> bool {
        self.link() == Link::Up
    }

    /// The object and signals that say the connect has an outcome (or the stack went).
    pub fn connect_wait(&self) -> (u64, u32) {
        (
            self.sock,
            pn::bits::CONNECTED | pn::bits::CONNECT_FAILED | signals::PEER_CLOSED,
        )
    }

    /// Wait (until `deadline`) for the outcome of `begin_connect`: a wait for a bit. A failed connect is `Err(Stack(status))` with the stack's reason,
    /// which this call **takes** (as a blocking `connect` on Linux consumes `SO_ERROR`).
    pub fn finish_connect(&self, deadline: u64) -> Result<(), NetError> {
        loop {
            match self.link() {
                Link::Up => return Ok(()),
                Link::Failed => return Err(self.connect_error()),
                Link::Connecting => {
                    let (object, mask) = self.connect_wait();
                    let w = sys::object_wait(object, mask, deadline);
                    if w.status != 0 {
                        return Err(wait_failed(w.status));
                    }
                }
            }
        }
    }

    /// Why the connect failed: the pending error of the stack, taken. A stack that is gone is a reset; an error already taken is `ABORTED`.
    pub fn connect_error(&self) -> NetError {
        match self.query(true) {
            Ok(q) if q.error != 0 => NetError::Stack(q.error),
            // (the error was taken before, by another holder or call)
            Ok(_) => NetError::Stack(pn::status::ABORTED),
            Err(NetError::Closed) => NetError::Stack(pn::status::CONN_RESET),
            Err(e) => e,
        }
    }

    /// `Query`: the stack's record of the connection (a call, answered at once). With `take_error` the pending error is taken in the stack, once for every
    /// holder of the socket.
    pub fn query(&self, take_error: bool) -> Result<pn::QueryReply, NetError> {
        let (status, body) = ep_call(self.ch, &pn::encode_query(take_error), &[], u64::MAX)?;
        if status != 0 {
            return Err(NetError::Stack(status));
        }
        let q = pn::decode_query_reply(&body).ok_or(NetError::Garbled)?;
        if (q.state == pn::query_state::ESTABLISHED || q.state == pn::query_state::OVER)
            && q.remote.1 != 0
        {
            *self.addrs.lock() = Some((q.local, q.remote));
        }
        Ok(q)
    }

    /// The two addresses of an established connection, asked of the stack the first time and kept (they cannot change). `None` while it is not up.
    fn tuple(&self) -> Option<Tuple4> {
        if let Some(t) = *self.addrs.lock() {
            return Some(t);
        }
        if self.link() != Link::Up {
            return None;
        }
        self.query(false).ok()?;
        *self.addrs.lock()
    }

    pub fn local(&self) -> Option<([u8; 4], u16)> {
        self.tuple().map(|t| t.0)
    }
    pub fn remote(&self) -> Option<([u8; 4], u16)> {
        self.tuple().map(|t| t.1)
    }
    pub fn socket(&self) -> u64 {
        self.sock
    }
    pub fn channel(&self) -> u64 {
        self.ch
    }

    /// Did a reset, not a clean close, end the connection? The `RESET` bit, or the stack's death (the socket peer-closed with neither `FIN` nor `RESET`).
    pub fn was_reset(&self) -> bool {
        Self::reset_of(self.signals())
    }

    /// `was_reset` for signals already read.
    pub fn reset_of(sig: u32) -> bool {
        pn::bits::is_reset(sig)
    }

    /// The object and signals to wait for before `try_read` can answer (data, or the end of the stream).
    pub fn read_wait(&self) -> (u64, u32) {
        (
            self.sock,
            signals::READABLE | signals::PEER_CLOSED | signals::WRITE_CLOSED,
        )
    }

    /// The object and signals to wait for before `try_write` can take a byte (room, or the end).
    pub fn write_wait(&self) -> (u64, u32) {
        (self.sock, signals::WRITABLE | signals::PEER_CLOSED)
    }

    /// Read up to `buf.len()` bytes if any are there: `WouldBlock` if not. `Ok(0)` is a **clean** end of the stream (the peer's FIN arrived: its bit is up);
    /// a reset, a retransmission give-up or the stack's death is `Err(Stack(CONN_RESET))`, never end-of-file (S9-SPEC 8.5).
    pub fn try_read(&self, buf: &mut [u8]) -> Result<usize, NetError> {
        let r = sys::socket_read(self.sock, buf.as_mut_ptr(), buf.len());
        match r.status() {
            Some(Status::Ok) => Ok(r.a1),
            Some(Status::ShouldWait) => Err(NetError::WouldBlock),
            // (the bit was set before the end of the stream, so it is seen with it: no wait, and no notice that another holder read first)
            Some(Status::PeerClosed) => self.end_of_stream(),
            _ => Err(NetError::Sys(r.status)),
        }
    }

    /// Read up to `buf.len()` bytes, waiting until `deadline`: a try and an `object_wait`.
    pub fn read(&self, buf: &mut [u8], deadline: u64) -> Result<usize, NetError> {
        loop {
            match self.try_read(buf) {
                Err(NetError::WouldBlock) => {
                    let (object, mask) = self.read_wait();
                    let w = sys::object_wait(object, mask, deadline);
                    if w.status != 0 {
                        return Err(wait_failed(w.status));
                    }
                }
                r => return r,
            }
        }
    }

    /// The socket ended: clean only if the peer's FIN was seen first (the stack sets its bit before it shuts down) and no reset followed (T404).
    fn end_of_stream(&self) -> Result<usize, NetError> {
        if pn::bits::is_clean_end(self.signals()) {
            return Ok(0);
        }
        Err(NetError::Stack(pn::status::CONN_RESET))
    }

    /// Write some of `data`, waiting until `deadline` for room (`u64::MAX`: no deadline). A write the kernel refuses for quota or memory fails at once as
    /// `Err(Sys(status))`. `Err(Stack(CONN_RESET))` if the stack closed its end.
    pub fn write(&self, data: &[u8], deadline: u64) -> Result<usize, NetError> {
        if data.is_empty() {
            return Ok(0);
        }
        loop {
            match self.try_write(data) {
                Err(NetError::WouldBlock) => {
                    let (object, mask) = self.write_wait();
                    let w = sys::object_wait(object, mask, deadline);
                    if w.status != 0 {
                        return Err(wait_failed(w.status));
                    }
                }
                r => return r,
            }
        }
    }

    /// One write of what fits now, never waiting. No room is `WouldBlock`; a refusal for memory or quota is the kernel's own status (the socket stays
    /// writable, so a caller that took it for no room would wait for a rise that never comes). The end of the connection is `Stack(CONN_RESET)`.
    pub fn try_write(&self, data: &[u8]) -> Result<usize, NetError> {
        // (one call takes at most the socket's buffer size)
        let n = data.len().min(abi::limits::SOCKET_IO_MAX);
        let w = sys::socket_write(self.sock, data.as_ptr(), n);
        match w.status() {
            Some(Status::Ok) if w.a1 > 0 => Ok(w.a1),
            Some(Status::Ok) | Some(Status::ShouldWait) => Err(NetError::WouldBlock),
            Some(Status::PeerClosed) => Err(NetError::Stack(pn::status::CONN_RESET)),
            _ => Err(NetError::Sys(w.status)),
        }
    }

    /// Write all of `data` (until `deadline`).
    pub fn write_all(&self, mut data: &[u8], deadline: u64) -> Result<(), NetError> {
        while !data.is_empty() {
            let n = self.write(data, deadline)?;
            data = &data[n..];
        }
        Ok(())
    }

    /// Half-close: we send no more; the stack sends a FIN after the data.
    pub fn shutdown_write(&self) {
        sys::socket_shutdown(self.sock);
    }

    /// Reset the connection now.
    pub fn abort(&self) {
        let _ = send_msg(self.ch, &pn::encode_abort());
    }

    /// `SetOption`: `NODELAY`, a buffer size or `LINGER_ABORT`, which the stack keeps for every holder.
    pub fn set_option(&self, option: u16, value: u32) -> Result<(), NetError> {
        send_msg(self.ch, &pn::encode_set_option(option, value))
    }

    /// `WatchDrain`: the stack raises `bits::DRAINED` on the socket once the peer has acknowledged every byte it holds. Nothing is shut down.
    /// A call: the stack clears a bit left by an earlier drain before it answers, so the bit that rises next is this one's.
    pub fn watch_drain(&self) -> Result<(), NetError> {
        match ep_call(self.ch, &pn::encode_watch_drain(), &[], u64::MAX)? {
            (0, _) => Ok(()),
            (status, _) => Err(NetError::Stack(status)),
        }
    }

    /// Has the drain the stack was asked to watch happened, or has the connection ended (so that it never will)?
    pub fn is_drained(&self) -> bool {
        self.signals() & (pn::bits::DRAINED | pn::bits::RESET | signals::PEER_CLOSED) != 0
    }

    /// The object and signals to wait for after `watch_drain`: the bit, or the end of the connection.
    pub fn drain_wait(&self) -> (u64, u32) {
        (
            self.sock,
            pn::bits::DRAINED | pn::bits::RESET | signals::PEER_CLOSED,
        )
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        sys::handle_close(self.sock);
        sys::handle_close(self.ch);
    }
}

/// One call on an endpoint channel (`Connect`, `Query`): the request and its handles, and the answer `(status, body)`. On a failed send every handle is
/// closed here, on a sent request the stack owns them. One call, once (OD421): nothing is sent again.
fn ep_call(ch: u64, req: &[u8], send: &[u64], deadline: u64) -> Result<(i32, FVec<u8>), NetError> {
    let Some(mut rep) = FVec::try_with_capacity(64)
        .ok()
        .and_then(|mut v: FVec<u8>| {
            v.try_resize(64, 0).ok()?;
            Some(v)
        })
    else {
        for &h in send {
            sys::handle_close(h);
        }
        return Err(NetError::Sys(Status::NoMemory.code()));
    };
    match rpc::call(ch, req, send, &mut rep, &mut [], deadline) {
        Ok((len, _)) => {
            let Some((status, body)) = pn::decode_ep_reply(&rep[..len]) else {
                return Err(NetError::Garbled);
            };
            Ok((status, FVec::try_from_slice(body)?))
        }
        Err(e) => {
            for &h in send {
                sys::handle_close(h);
            }
            let s = e.status();
            Err(if s == Status::Interrupted.code() {
                NetError::Interrupted
            } else if s == Status::TimedOut.code() {
                NetError::TimedOut
            } else if s == Status::PeerClosed.code() {
                NetError::Closed
            } else {
                NetError::Sys(s)
            })
        }
    }
}
