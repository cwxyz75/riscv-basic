//! The client of the network stack (S8, NET-SPEC 7.5): a typed request/reply connection over a registry-opened channel
//! (`/svc/net`, `/svc/net-priv`, `/svc/net-config`), and UDP and ICMP-echo endpoints on channels of their own. Every call
//! takes a **deadline** (no forever form). `Net::connect` retries `UNAVAILABLE` (a restarting stack) with a bounded
//! back-off: first retry after 100 ms, doubling to 1 s, giving up at 10 s.
//!
//! The threads of a process share these objects: the calls take `&self`. A request is one `channel_call`, so requests of several
//! threads are under way at once on one connection, each getting its own reply. A stream's state from its notices is behind a lock
//! that is held only while queued messages are read and applied, never across a wait (LSC4).

extern crate alloc;

use crate::fs::Fs;
use crate::rpc;
use crate::sync::{Mutex, MutexGuard};
use crate::sys;
use abi::signals;
use abi::status::Status;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use proto::net::{self as pn, EpEvent, Info, Request};

/// The registry's "the service behind this name is gone, try again" (`proto::file::status::UNAVAILABLE`).
const UNAVAILABLE: i32 = -109;

/// The shortest half of a wait (ticks) worth a retry; a deadline closer than twice this is waited for once.
const MIN_HALF: u64 = 50;

/// The largest reply of the stack's service channel: `GetArp` with a full neighbour table (16,388 bytes; `GetStats` is about 1,200 and cannot
/// be more than 341 pairs, which `const _` below holds to).
const REPLY_MAX: usize = 4 + 16 * pn::limits::ARP_MAX;
const _: () = assert!(REPLY_MAX >= 4 + 16 * pn::limits::ARP_MAX && REPLY_MAX >= 4 + 12 * 341);

/// A zeroed buffer for a reply, or `None` when the heap cannot give 16 KiB (the call then fails with the system's `NoMemory`, it does not abort).
fn reply_buffer() -> Option<alloc::vec::Vec<u8>> {
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(REPLY_MAX).ok()?;
    v.resize(REPLY_MAX, 0);
    Some(v)
}

/// How many requests with replies that may still come (given up, or sent twice) are remembered, to drop those replies.
const LATE: usize = 16;

/// How long such a request is remembered (ms). There may be no reply at all (the stack drops a retry of a request it is still
/// serving), so a slot is not kept until one comes.
const LATE_FOR: u64 = 30_000;

/// A retry is sent only while fewer than this many other requests that need an id can have reached the stack after the one it
/// repeats (those under way when it started, and those started since): the stack remembers a connection's 16 last
/// (`svc::ids::MAX_IDS`) and would do a forgotten one again. The threads of a process share a connection, so there can be that
/// many. Half the table is the margin for requests that go between this count and the retry.
const RETRY_WINDOW: u32 = 8;

/// A request/reply connection to the stack.
pub struct Net {
    ch: u64,
    txid: AtomicU32,
    /// Requests that need an id sent so far, and how many of them are under way.
    tracked: AtomicU32,
    in_flight: AtomicU32,
    /// Replies that may still arrive for requests nobody waits for: the id in the low half, above it when to stop looking
    /// (`clock_get` / 1024); 0 is a free slot.
    late: [AtomicU64; LATE],
    next_late: AtomicU32,
}

/// What a datagram receive returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Datagram {
    pub src: [u8; 4],
    pub port: u16,
    pub payload: Vec<u8>,
    /// How many datagrams the stack dropped for this endpoint since the previous one.
    pub dropped: u32,
}

/// An echo reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EchoReply {
    pub src: [u8; 4],
    pub seq: u16,
    pub ttl: u8,
    pub payload: Vec<u8>,
}

/// Why a call failed: a kernel status, the stack's status, or no answer in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    Sys(i32),
    Stack(i32),
    TimedOut,
    Closed,
    Garbled,
}

impl Net {
    /// Wrap a connection (the channel `Fs::open` returned for the name).
    pub fn new(ch: u64) -> Net {
        Net {
            ch,
            txid: AtomicU32::new(0),
            tracked: AtomicU32::new(0),
            in_flight: AtomicU32::new(0),
            late: [const { AtomicU64::new(0) }; LATE],
            next_late: AtomicU32::new(0),
        }
    }

    pub fn channel(&self) -> u64 {
        self.ch
    }

    /// Open `name` under the `/svc` directory `svc`, retrying `UNAVAILABLE` until `give_up` (ticks).
    pub fn connect(svc: &mut Fs, name: &[u8], give_up: u64) -> Result<Net, NetError> {
        let mut wait = 100;
        loop {
            match svc.open(name, 0, proto::file::rights::READ) {
                Ok(fs) => return Ok(Net::new(fs.ch)),
                Err(UNAVAILABLE) if sys::clock_get() + wait < give_up => {
                    let gate = sys::event_create();
                    if gate.status == 0 {
                        sys::object_wait(gate.a1 as u64, 1 << 24, sys::clock_get() + wait);
                        sys::handle_close(gate.a1 as u64);
                    }
                    wait = (wait * 2).min(1000);
                }
                Err(e) => return Err(NetError::Sys(e)),
            }
        }
    }

    /// One request and its reply, with an optional handle to send. `(stack status, body)`.
    pub fn call(
        &self,
        r: &Request,
        send: Option<u64>,
        deadline: u64,
    ) -> Result<(i32, Vec<u8>), NetError> {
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
    ) -> Result<(i32, Vec<u8>), NetError> {
        self.drop_late_replies();
        let txid = loop {
            let t = self.txid.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            if t != 0 {
                break t; // (0 marks a free slot of `late`)
            }
        };
        let req = pn::encode_request(txid, 0, r);
        // A request that needs an id is waited for in two halves: unanswered at the middle it is sent again, once, with the same id,
        // the retry mark and no handles (they went with the first): the stack answers one it already did with the first outcome and
        // does nothing twice (OD189). Any other is waited for once.
        let now = sys::clock_get();
        let tracked = pn::request_key(&req).is_some_and(|k| k.track);
        let (mine, before) = if tracked {
            let before = self.in_flight.fetch_add(1, Ordering::Relaxed);
            (self.tracked.fetch_add(1, Ordering::Relaxed), before)
        } else {
            (0, 0)
        };
        // (with that many under way already there will be no retry, so the whole deadline is waited for at once)
        let first = if tracked && before < RETRY_WINDOW && deadline > now + 2 * MIN_HALF {
            now + (deadline - now) / 2
        } else {
            deadline
        };
        let Some(mut rep) = reply_buffer() else {
            for &h in send {
                sys::handle_close(h);
            }
            return Err(NetError::Sys(Status::NoMemory.code()));
        };
        let mut got = rpc::call(self.ch, &req, send, &mut rep, &mut [], first);
        let mut twice = false;
        // (not sent: the call gives up at the middle of its wait; a wait with no send does not exist)
        let after = || {
            before
                + self
                    .tracked
                    .load(Ordering::Relaxed)
                    .wrapping_sub(mine)
                    .wrapping_sub(1)
        };
        if got == Err(Status::TimedOut.code()) && first < deadline && after() < RETRY_WINDOW {
            twice = true;
            let again = proto::retry::marked(&req);
            got = rpc::call(self.ch, &again, &[], &mut rep, &mut [], deadline);
        }
        if tracked {
            self.in_flight.fetch_sub(1, Ordering::Relaxed);
        }
        match got {
            Ok((len, _)) => {
                if twice {
                    self.expect_late(txid); // (the other copy's reply, if there is one)
                }
                let Some((_, status, body)) = pn::decode_reply(&rep[..len]) else {
                    return Err(NetError::Garbled);
                };
                Ok((status, body.to_vec()))
            }
            Err(s) => {
                for &h in send {
                    sys::handle_close(h);
                }
                if rpc::gave_up(s) {
                    self.expect_late(txid);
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

    fn expect_late(&self, txid: u32) {
        let until = (sys::clock_get() + LATE_FOR) >> 10;
        let entry = u64::from(txid) | until << 32;
        for slot in &self.late {
            if slot
                .compare_exchange(0, entry, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
        // (all in use: one is forgotten)
        let i = self.next_late.fetch_add(1, Ordering::Relaxed) as usize % LATE;
        self.late[i].store(entry, Ordering::Relaxed);
    }

    /// Take the replies that nobody waits for any more out of the channel (they count against its queue).
    fn drop_late_replies(&self) {
        for slot in &self.late {
            let entry = slot.load(Ordering::Relaxed);
            if entry == 0 {
                continue;
            }
            let expired = sys::clock_get() >> 10 > entry >> 32;
            // (no room for the buffer: the late reply stays in the channel until the next call)
            let Some(mut buf) = reply_buffer() else {
                return;
            };
            loop {
                let r = sys::channel_read_txid(
                    self.ch,
                    entry as u32,
                    buf.as_mut_ptr(),
                    buf.len(),
                    core::ptr::null_mut(),
                    0,
                );
                if r.status != 0 && r.status != Status::Retry.code() {
                    break;
                }
            }
            if expired {
                let _ = slot.compare_exchange(entry, 0, Ordering::Relaxed, Ordering::Relaxed);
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

    fn ok(&self, r: &Request, send: Option<u64>, deadline: u64) -> Result<Vec<u8>, NetError> {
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

    pub fn arp(&self, deadline: u64) -> Result<Vec<pn::ArpRow>, NetError> {
        let b = self.ok(&Request::GetArp, None, deadline)?;
        pn::decode_arp(&b).ok_or(NetError::Garbled)
    }

    pub fn stats(&self, deadline: u64) -> Result<Vec<(u16, u64)>, NetError> {
        let b = self.ok(&Request::GetStats, None, deadline)?;
        pn::decode_stats(&b).ok_or(NetError::Garbled)
    }

    fn open_endpoint(
        &self,
        kind: u16,
        port: u16,
        addr: [u8; 4],
        oflags: u32,
        deadline: u64,
    ) -> Result<(u64, Vec<u8>), NetError> {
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
    ) -> Result<(u64, Vec<u8>), NetError> {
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
fn try_event(ch: u64) -> Result<Option<Vec<u8>>, NetError> {
    let mut buf = alloc::vec![0u8; 2048];
    loop {
        let rd = sys::channel_read(ch, buf.as_mut_ptr(), buf.len(), core::ptr::null_mut(), 0);
        if rd.status == Status::Retry.code() {
            continue; // (AC6: a page a pager owed arrived; nothing was taken: read again)
        }
        if rd.status == Status::ShouldWait.code() {
            return Ok(None);
        }
        if rd.status != 0 {
            return Err(NetError::Closed);
        }
        buf.truncate(rd.a1);
        return Ok(Some(buf));
    }
}

/// Wait until an endpoint's channel has something (or its peer is gone): whether the peer is gone.
fn wait_event(ch: u64, deadline: u64) -> Result<bool, NetError> {
    let wait = sys::object_wait(ch, signals::READABLE | signals::PEER_CLOSED, deadline);
    if wait.status != 0 {
        return Err(NetError::TimedOut);
    }
    Ok(wait.a1 as u32 & signals::PEER_CLOSED != 0)
}

/// Read the next endpoint event, waiting until `deadline`.
fn next_event(ch: u64, deadline: u64) -> Result<Vec<u8>, NetError> {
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

    /// The next datagram; notices are returned as `Err(Stack(code))` is not used: they are skipped here (`recv_event` sees them).
    pub fn recv(&self, deadline: u64) -> Result<Datagram, NetError> {
        loop {
            let closed = wait_event(self.ch, deadline)?;
            let taken = {
                let _one = self.reading.lock();
                try_event(self.ch)?
            };
            let Some(b) = taken else {
                if closed {
                    return Err(NetError::Closed);
                }
                continue;
            };
            match pn::decode_ep_event(&b) {
                Some(EpEvent::Recv {
                    dropped,
                    src,
                    port,
                    payload,
                }) => {
                    return Ok(Datagram {
                        src,
                        port,
                        payload: payload.to_vec(),
                        dropped,
                    })
                }
                Some(EpEvent::Notice { .. }) => continue,
                _ => return Err(NetError::Garbled),
            }
        }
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
                        payload: payload.to_vec(),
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

    /// Start a TCP connection without waiting for it: the stream exists, `Connect` has been sent, and `finish_connect` (or
    /// `connect_outcome`, which never waits) says how it ended. `deadline` bounds the request to the stack only.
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
        let msg = pn::encode_connect(1, dst, port, snd_buf, rcv_buf);
        let w = sys::channel_write(ch, msg.as_ptr(), msg.len(), [theirs].as_ptr(), 1);
        if w.status != 0 {
            sys::handle_close(theirs);
            sys::handle_close(mine);
            sys::handle_close(ch);
            return Err(NetError::Sys(w.status));
        }
        Ok(Stream::new(ch, mine))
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
        p.list.insert(cookie, (cmine, smine, snd_buf, rcv_buf));
        p.owes_post = false;
        Ok(())
    }

    /// Wait for the next connection and post the accept after it (one accept is posted at a time; the stack queues the rest). With no
    /// accept posted (the last one was refused), post one first: a refusal is this call's error, never a hang.
    pub fn accept(&self, deadline: u64) -> Result<Stream, NetError> {
        loop {
            {
                let mut p = self.posted.lock();
                if p.list.is_empty() {
                    self.post_in(&mut p, self.bufs.0, self.bufs.1)?;
                }
            }
            let closed = wait_event(self.ch, deadline)?;
            let mut p = self.posted.lock();
            let Some(b) = try_event(self.ch)? else {
                // (another thread took it)
                if closed {
                    return Err(NetError::Closed);
                }
                continue;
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
                    let s = Stream::new(ch, sock);
                    s.set_connected(&mut s.notes.lock(), (local, remote));
                    return Ok(s);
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
        for (c, s, _, _) in self.posted.get_mut().list.drain() {
            sys::handle_close(c);
            sys::handle_close(s);
        }
        sys::handle_close(self.ch);
    }
}

/// (local address and port, remote address and port) of a connection.
type Tuple4 = (([u8; 4], u16), ([u8; 4], u16));

/// The signals of a stream's `event`: the outcome of the connect is known; the end of the byte stream is known. Both are facts that
/// stay true, so neither is ever cleared.
const CONNECT_KNOWN: u32 = 1 << 24;
const END_KNOWN: u32 = 1 << 25;

/// A TCP connection: its endpoint channel (control and the end-of-file rule) and its socket (the bytes).
pub struct Stream {
    ch: u64,
    sock: u64,
    /// `notes.connected` is set (read without the lock by every data call).
    up: AtomicBool,
    /// What the channel's notices have said. Held while queued notices are read and applied (none of which blocks), never across a
    /// wait.
    notes: Mutex<Notes>,
}

#[derive(Default)]
struct Notes {
    connected: Option<Tuple4>,
    connect_failed: Option<i32>,
    peer_fin: bool,
    reset: Option<u32>,
    chan_closed: bool,
    /// Made when a thread first has to wait for a notice (0: none): whoever reads a notice another waits for tells it there, the
    /// message itself being gone.
    event: u64,
    /// The signals `event` has been given.
    told: u32,
}

impl Notes {
    fn known(&self) -> u32 {
        let mut k = 0;
        if self.connected.is_some() || self.connect_failed.is_some() || self.chan_closed {
            k |= CONNECT_KNOWN;
        }
        if self.peer_fin || self.reset.is_some() || self.chan_closed {
            k |= END_KNOWN;
        }
        k
    }

    fn tell(&mut self) {
        let new = self.known() & !self.told;
        if self.event != 0 && new != 0 {
            sys::event_signal(self.event, 0, new);
            self.told |= new;
        }
    }

    /// The outcome of the connect, once known.
    fn outcome(&self) -> Option<Result<(), i32>> {
        if let Some(st) = self.connect_failed {
            return Some(Err(st));
        }
        if self.connected.is_some() {
            return Some(Ok(()));
        }
        if self.chan_closed {
            return Some(Err(pn::status::CONN_RESET));
        }
        None
    }

    fn reset_seen(&self) -> bool {
        self.reset.is_some() || (self.chan_closed && !self.peer_fin)
    }
}

impl Stream {
    fn new(ch: u64, sock: u64) -> Stream {
        Stream {
            ch,
            sock,
            up: AtomicBool::new(false),
            notes: Mutex::new(Notes::default()),
        }
    }

    fn set_connected(&self, n: &mut Notes, t: Tuple4) {
        n.connected = Some(t);
        self.up.store(true, Ordering::Release);
    }

    fn apply(&self, n: &mut Notes, b: &[u8]) {
        match pn::decode_ep_event(b) {
            Some(EpEvent::ConnInfo {
                code: pn::notice::CONNECTED,
                local,
                remote,
                ..
            }) => self.set_connected(n, (local, remote)),
            Some(EpEvent::Notice {
                code: pn::notice::CONNECT_FAILED,
                detail,
                ..
            }) => n.connect_failed = Some(detail as i32),
            Some(EpEvent::Notice {
                code: pn::notice::PEER_FIN,
                ..
            }) => n.peer_fin = true,
            Some(EpEvent::Notice {
                code: pn::notice::RESET,
                detail,
                ..
            }) => n.reset = Some(detail),
            _ => {}
        }
    }

    /// Apply whatever is waiting on the channel, without blocking.
    fn read_notices(&self) -> MutexGuard<'_, Notes> {
        let mut n = self.notes.lock();
        let mut buf = [0u8; 256];
        let mut gone = false;
        loop {
            let rd = sys::channel_read(
                self.ch,
                buf.as_mut_ptr(),
                buf.len(),
                core::ptr::null_mut(),
                0,
            );
            if rd.status == Status::Retry.code() {
                continue; // (AC6: nothing was taken: read again)
            }
            if rd.status == Status::ShouldWait.code() {
                if !gone && sys::object_signals(self.ch).a1 as u32 & signals::PEER_CLOSED != 0 {
                    // the peer may have written its last notice between the read and the look: read again
                    gone = true;
                    continue;
                }
                n.chan_closed |= gone;
                break;
            }
            if rd.status != 0 {
                n.chan_closed = true;
                break;
            }
            self.apply(&mut n, &buf[..rd.a1]);
        }
        n.tell();
        n
    }

    /// The stream's event, made at the first need of it.
    fn event_of(n: &mut Notes) -> Result<u64, NetError> {
        if n.event == 0 {
            let e = sys::event_create();
            if e.status != 0 {
                return Err(NetError::Sys(e.status));
            }
            n.event = e.a1 as u64;
            n.tell();
        }
        Ok(n.event)
    }

    /// Wait (until `deadline`) until the notices have said `want`, holding no lock while waiting: the wait is for a message on the
    /// channel or for the word of a thread that read it first.
    fn wait_known(&self, want: u32, deadline: u64) -> Result<(), NetError> {
        loop {
            let event = {
                let mut n = self.read_notices();
                if n.known() & want != 0 {
                    return Ok(());
                }
                Self::event_of(&mut n)?
            };
            let p = sys::port_create();
            if p.status != 0 {
                return Err(NetError::Sys(p.status));
            }
            let port = p.a1 as u64;
            let mut st = 0;
            for (key, object, mask) in [
                (0, self.ch, signals::READABLE | signals::PEER_CLOSED),
                (1, event, want),
            ] {
                let b = sys::port_bind_flags(port, object, mask, key, abi::port_flags::ONESHOT);
                if b.status != 0 {
                    st = b.status;
                }
            }
            let w = if st == 0 {
                sys::port_wait(port, deadline).status
            } else {
                st
            };
            sys::handle_close(port);
            if st != 0 {
                return Err(NetError::Sys(st));
            }
            if w != 0 {
                return Err(NetError::TimedOut);
            }
        }
    }

    /// Whether the connection has been established (as far as the notices read so far say).
    pub fn is_connected(&self) -> bool {
        self.up.load(Ordering::Acquire)
    }

    /// While the outcome of the connect is unknown, the object and signal that say it has become known (for a `poll`, beside the
    /// channel): another thread may read the notice that carries it.
    pub fn connect_watch(&self) -> Result<Option<(u64, u32)>, NetError> {
        let mut n = self.read_notices();
        if n.known() & CONNECT_KNOWN != 0 {
            return Ok(None);
        }
        Ok(Some((Self::event_of(&mut n)?, CONNECT_KNOWN)))
    }

    /// Wait (until `deadline`) for the outcome of `begin_connect`.
    pub fn finish_connect(&self, deadline: u64) -> Result<(), NetError> {
        self.wait_known(CONNECT_KNOWN, deadline)?;
        let n = self.notes.lock();
        if let Some(st) = n.connect_failed {
            return Err(NetError::Stack(st));
        }
        if n.connected.is_some() {
            return Ok(());
        }
        Err(NetError::Closed)
    }

    /// The outcome of a connect in progress, without waiting: `None` while it is still going on.
    pub fn connect_outcome(&self) -> Option<Result<(), i32>> {
        self.read_notices().outcome()
    }

    /// Has the connection failed (a reset arrived, or the channel closed without a clean end)?
    pub fn failed(&self) -> bool {
        self.read_notices().reset_seen()
    }

    /// Did a reset (not a clean close) end the connection?
    pub fn was_reset(&self) -> bool {
        self.notes.lock().reset_seen()
    }

    pub fn local(&self) -> Option<([u8; 4], u16)> {
        self.notes.lock().connected.map(|c| c.0)
    }
    pub fn remote(&self) -> Option<([u8; 4], u16)> {
        self.notes.lock().connected.map(|c| c.1)
    }
    pub fn socket(&self) -> u64 {
        self.sock
    }
    pub fn channel(&self) -> u64 {
        self.ch
    }

    /// Read up to `buf.len()` bytes, waiting until `deadline`. `Ok(0)` is a **clean** end of the stream (the peer's FIN
    /// arrived); a reset, a retransmission give-up or the stack's death is `Err(Stack(CONN_RESET))`, never end-of-file
    /// (S9-SPEC 8.5).
    pub fn read(&self, buf: &mut [u8], deadline: u64) -> Result<usize, NetError> {
        loop {
            let r = sys::socket_read(self.sock, buf.as_mut_ptr(), buf.len());
            match r.status() {
                Some(Status::Ok) if r.a1 > 0 => return Ok(r.a1),
                Some(Status::Ok) => return Ok(0),
                // (AC6: nothing was taken: call again now)
                Some(Status::Retry) => {}
                Some(Status::ShouldWait) => {
                    let w = sys::object_wait(
                        self.sock,
                        signals::READABLE | signals::PEER_CLOSED | signals::WRITE_CLOSED,
                        deadline,
                    );
                    if w.status != 0 {
                        return Err(NetError::TimedOut);
                    }
                }
                Some(Status::PeerClosed) => return self.end_of_stream(deadline),
                _ => return Err(NetError::Sys(r.status)),
            }
        }
    }

    /// The socket ended: clean only if `PeerFin` arrived on the channel (the stack sends it before it shuts the socket).
    fn end_of_stream(&self, deadline: u64) -> Result<usize, NetError> {
        // (neither yet: the notice may still be on its way)
        self.wait_known(END_KNOWN, deadline)?;
        let n = self.notes.lock();
        if n.reset.is_none() && n.peer_fin {
            return Ok(0);
        }
        Err(NetError::Stack(pn::status::CONN_RESET))
    }

    /// Write some of `data`, waiting until `deadline` for room. `Err(Stack(CONN_RESET))` if the stack closed its end.
    pub fn write(&self, data: &[u8], deadline: u64) -> Result<usize, NetError> {
        if data.is_empty() {
            return Ok(0);
        }
        loop {
            // (one call takes at most the socket's buffer size)
            let n = data.len().min(abi::limits::SOCKET_BUFFER);
            let w = sys::socket_write(self.sock, data.as_ptr(), n);
            match w.status() {
                Some(Status::Ok) if w.a1 > 0 => return Ok(w.a1),
                // (AC6: nothing was written: call again now)
                Some(Status::Retry) => {}
                Some(Status::Ok) | Some(Status::ShouldWait) => {
                    let o = sys::object_wait(
                        self.sock,
                        signals::WRITABLE | signals::PEER_CLOSED,
                        deadline,
                    );
                    if o.status != 0 {
                        return Err(NetError::TimedOut);
                    }
                }
                // our own job's quota is spent: wait a little for the stack to drain what is queued
                Some(Status::NoMemory) | Some(Status::Quota) => {
                    if sys::clock_get() >= deadline {
                        return Err(NetError::TimedOut);
                    }
                    crate::io::nap(2);
                }
                Some(Status::PeerClosed) => {
                    drop(self.read_notices());
                    return Err(NetError::Stack(pn::status::CONN_RESET));
                }
                _ => return Err(NetError::Sys(w.status)),
            }
        }
    }

    /// One write of what fits now, never waiting. No room is `TimedOut`; a refusal for memory or quota is the kernel's own status
    /// (the socket stays writable, so a caller that took it for no room would wait for a rise that never comes).
    pub fn try_write(&self, data: &[u8]) -> Result<usize, NetError> {
        let n = data.len().min(abi::limits::SOCKET_BUFFER);
        loop {
            let w = sys::socket_write(self.sock, data.as_ptr(), n);
            match w.status() {
                // (AC6: nothing was written: call again now)
                Some(Status::Retry) => {}
                Some(Status::Ok) if w.a1 > 0 => return Ok(w.a1),
                Some(Status::Ok) | Some(Status::ShouldWait) => return Err(NetError::TimedOut),
                Some(Status::PeerClosed) => {
                    drop(self.read_notices());
                    return Err(NetError::Stack(pn::status::CONN_RESET));
                }
                _ => return Err(NetError::Sys(w.status)),
            }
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
}

impl Drop for Stream {
    fn drop(&mut self) {
        sys::handle_close(self.sock);
        sys::handle_close(self.ch);
        let event = self.notes.get_mut().event;
        if event != 0 {
            sys::handle_close(event);
        }
    }
}
