//! `httpd [-p PORT]` (S9-SPEC 10.1): the demo web server. It serves the directory of its `/www` namespace entry on `PORT`
//! (default 8080) through the network service (`/svc/net`), one thread, one listener and as many connections as its job has room for, each a
//! small state machine. HTTP/1.0 semantics (one request per connection, `Connection: close`), `GET` and `HEAD` only, every failure a
//! status and a close, a file that cannot be finished after its head was sent is **aborted** (a reset), never left looking
//! complete. The parser and the path sanitising are the pure `http1` crate.
//!
//! **Port-driven** (NLIM3): it listens with the largest backlog and waits on one port for the listener's channel (a connection waits), each
//! connection's socket (bytes to read, or room to write, only while it has output) and the next deadline, which `http1::Deadlines` indexes. It
//! serves the keys that fired and the connections whose deadline has come, never a scan of every connection and never a nap. A refusal to post or take
//! an accept (its job is full) stops it accepting until a connection ends.
#![no_std]
#![no_main]
// (the heap-probe API is deprecated by FA4 (OD422); this server converts in its own ticket, FA6-FA13, and keeps the probes until then)
#![allow(deprecated)]

extern crate alloc;

#[path = "../prog.rs"]
mod prog;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use http1::{
    content_type, parse_request, path_segments, response_head, AcceptPause, Deadlines, Method,
};
use proto::file::rights;
use rt::abi::{port_flags, signals};
use rt::fs::Fs;
use rt::net::{Listener, Net, NetError, Stream};
use rt::service::HeapRoom;
use rt::sys;

/// How long a connection may take to send a complete request head, from its accept. The peer's own retransmission decides how late a head can
/// be on a link that loses frames: a sender's retransmission timer starts at a second or more and doubles (the emulated network's, which the
/// host's clients go through, at six seconds when its handshake itself was repeated), so a head lost once or twice arrives after several
/// seconds, and a server that gave up at five answered a well-formed request with a 408 (soak 2026-11-30, the lossy link, `400 for a body`).
/// Fifteen seconds outlasts four losses in a row at the shortest timer and ends well inside the exchange's thirty.
const HEAD_TIMEOUT: u64 = 15_000;
const EXCHANGE_TIMEOUT: u64 = 30_000;
const DRAIN: u64 = 1000;
const PIECE: usize = 16 * 1024;
/// The listener's key on the port; a connection's keys are `id << 1` (its socket readable) and `id << 1 | 1` (room to write).
const KEY_LISTENER: u64 = 0;

/// A file being sent. `Fs` is a bare handle and closes nothing when it is dropped: this closes the file's channel, whichever way the
/// connection ends (a finished one, a reset, a timeout). A file left open for each connection used up the file server's connections
/// and the process's handles.
struct OpenFile(Fs);

impl core::ops::Deref for OpenFile {
    type Target = Fs;
    fn deref(&self) -> &Fs {
        &self.0
    }
}

impl core::ops::DerefMut for OpenFile {
    fn deref_mut(&mut self) -> &mut Fs {
        &mut self.0
    }
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        sys::handle_close(self.0.ch);
    }
}

enum Phase {
    /// Reading the request head.
    Head,
    /// Sending: `out` holds what remains of the head and the current piece; `file` the source, `off` the next file offset.
    Send {
        out: Vec<u8>,
        file: Option<OpenFile>,
        off: u64,
        left: u64,
    },
    /// All sent and our side shut down: read until the peer closes or `DRAIN` ms pass.
    Drain { until: u64 },
}

struct Conn {
    s: Stream,
    started: u64,
    buf: Vec<u8>,
    phase: Phase,
    /// The two one-shot bindings of the socket on the port: made once, armed again when the connection waits for what they say.
    rd_bound: bool,
    rd_armed: bool,
    wr_bound: bool,
    wr_armed: bool,
}

fn status_response(status: u16) -> Vec<u8> {
    let body = alloc::format!("{status}\n");
    let mut h = response_head(status, "text/plain; charset=utf-8", body.len() as u64);
    h.extend_from_slice(body.as_bytes());
    h
}

/// Work out the response for a parsed request: the head (and for a file, its handle and size).
fn respond(www: &mut Fs, method: Method, target: &[u8]) -> (Vec<u8>, Option<(OpenFile, u64)>) {
    let segs = match path_segments(target) {
        Ok(s) => s,
        Err(r) => return (status_response(r.status()), None),
    };
    let mut rel: Vec<u8> = Vec::new();
    for s in &segs {
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(s);
    }
    // a directory (or the root) serves its index.html
    let st = if rel.is_empty() {
        Some(rt::fs::Stat::basic(true, 0))
    } else {
        www.stat(&rel).ok()
    };
    let Some(st) = st else {
        return (status_response(404), None);
    };
    if st.is_dir {
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(b"index.html");
    }
    let Ok(stat) = www.stat(&rel) else {
        return (status_response(404), None);
    };
    if stat.is_dir {
        return (status_response(404), None);
    }
    let name = rel.rsplit(|&c| c == b'/').next().unwrap_or(&rel);
    let head = response_head(200, content_type(name), stat.size);
    if method == Method::Head {
        return (head, None);
    }
    match www.open(&rel, 0, rights::READ) {
        Ok(f) => (head, Some((OpenFile(f), stat.size))),
        Err(_) => (status_response(500), None),
    }
}

/// What a connection's run ends in.
enum Step {
    /// Waiting for an event or its deadline (filed).
    Waits,
    Done,
}

/// Arm a one-shot binding on `c`'s socket on `port` for connection `id` (bind it the first time). `false`: it cannot be watched.
fn arm(port: u64, id: u64, c: &mut Conn, write: bool) -> bool {
    let key = (id << 1) | u64::from(write);
    let (bound, armed, mask) = if write {
        (
            &mut c.wr_bound,
            &mut c.wr_armed,
            signals::WRITABLE | signals::PEER_CLOSED,
        )
    } else {
        (
            &mut c.rd_bound,
            &mut c.rd_armed,
            signals::READABLE | signals::PEER_CLOSED | signals::WRITE_CLOSED,
        )
    };
    if *armed {
        return true;
    }
    let r = if *bound {
        sys::port_rearm(port, key)
    } else {
        sys::port_bind_flags(port, c.s.socket(), mask, key, port_flags::ONESHOT)
    };
    if r.status == 0 {
        *bound = true;
        *armed = true;
    }
    r.status == 0
}

/// What a connection's run needs besides the connection: the port, the files and the deadline index (apart from the table of
/// connections, so that a connection is run in place, with no removal and reinsertion of its row).
struct Tables {
    port: u64,
    www: Fs,
    deadlines: Deadlines,
}

impl Tables {
    /// File `id`'s deadline. `false`: the heap has no room for the two rows of the index, and the connection ends (a plain end).
    fn file(&mut self, id: u64, deadline: u64) -> bool {
        let len = self.deadlines.len();
        if !(svc::tree_ask(&mut HeapRoom, 16, len) && svc::tree_ask(&mut HeapRoom, 16, len)) {
            self.deadlines.remove(id);
            return false;
        }
        self.deadlines.set(id, deadline);
        true
    }
}

struct Server {
    t: Tables,
    conns: BTreeMap<u64, Conn>,
    next_id: u64,
    finished: u64,
    /// The job refused an accept: no more are asked for until a connection ends.
    pause: AcceptPause,
    /// The listener's one-shot binding is armed.
    listener_armed: bool,
    /// How the listener is bound on the port now.
    listener_watch: Watch,
    /// The next report of an edge binding is the one it makes when it is bound, not an arrival.
    edge_skip: bool,
}

impl Server {
    /// Is there room in the heap for one more connection's rows: its entry and its two rows of the deadline index?
    fn room(&self) -> bool {
        let len = self.conns.len();
        svc::tree_ask(&mut HeapRoom, 8 + core::mem::size_of::<Conn>(), len)
            && svc::tree_ask(&mut HeapRoom, 16, len)
            && svc::tree_ask(&mut HeapRoom, 16, len)
    }

    /// Run connection `id` as far as it can go (it does what it can do now, never waits) and leave it waiting for an event, with its
    /// deadline filed; or finished (`true`), and gone.
    fn serve(&mut self, id: u64, now: u64) -> bool {
        let Some(c) = self.conns.get_mut(&id) else {
            return false;
        };
        match Server::run(&mut self.t, id, c, now) {
            Step::Waits => false,
            Step::Done => {
                self.t.deadlines.remove(id);
                self.finished += 1;
                // (the connection's socket and channel close with it, and its bindings with them)
                self.conns.remove(&id);
                self.pause.connection_ended();
                true
            }
        }
    }

    fn run(t: &mut Tables, id: u64, c: &mut Conn, now: u64) -> Step {
        let exchange_end = c.started + EXCHANGE_TIMEOUT;
        loop {
            if now >= exchange_end {
                return Step::Done;
            }
            match &mut c.phase {
                Phase::Head => {
                    let mut tmp = [0u8; 1024];
                    loop {
                        match c.s.read(&mut tmp, now) {
                            Ok(0) => return Step::Done,
                            Ok(n) => {
                                c.buf.extend_from_slice(&tmp[..n]);
                                if http1::head_end(&c.buf).is_some()
                                    || c.buf.len() > http1::MAX_HEAD
                                {
                                    break;
                                }
                            }
                            Err(NetError::TimedOut) => break,
                            Err(_) => return Step::Done,
                        }
                    }
                    let have_head =
                        http1::head_end(&c.buf).is_some() || c.buf.len() > http1::MAX_HEAD;
                    if have_head {
                        let (head, file) = match parse_request(&c.buf) {
                            Ok(r) => respond(&mut t.www, r.method, &r.target),
                            Err(r) => (status_response(r.status()), None),
                        };
                        let (f, left) = match file {
                            Some((f, size)) => (Some(f), size),
                            None => (None, 0),
                        };
                        c.phase = Phase::Send {
                            out: head,
                            file: f,
                            off: 0,
                            left,
                        };
                        continue;
                    }
                    let head_end = c.started + HEAD_TIMEOUT;
                    if now >= head_end {
                        rt::println!(
                            "httpd: no complete head after {} ms ({} bytes so far): 408",
                            now.saturating_sub(c.started),
                            c.buf.len()
                        );
                        c.phase = Phase::Send {
                            out: status_response(408),
                            file: None,
                            off: 0,
                            left: 0,
                        };
                        continue;
                    }
                    // waiting for the rest of the head: its bytes, or the head's deadline
                    if !arm(t.port, id, c, false) {
                        return Step::Done;
                    }
                    if !t.file(id, head_end.min(exchange_end)) {
                        return Step::Done;
                    }
                    return Step::Waits;
                }
                Phase::Send {
                    out,
                    file,
                    off,
                    left,
                } => {
                    // refill from the file when the piece is gone
                    if out.is_empty() && *left > 0 {
                        if let Some(f) = file.as_mut() {
                            match f.read(*off, PIECE.min(*left as usize)) {
                                Ok(d) if !d.is_empty() => {
                                    *off += d.len() as u64;
                                    *left -= d.len() as u64;
                                    *out = d.to_vec();
                                }
                                _ => {
                                    // the file cannot be finished: a reset, so the body is never taken for complete
                                    c.s.abort();
                                    return Step::Done;
                                }
                            }
                        }
                    }
                    if !out.is_empty() {
                        match c.s.try_write(out) {
                            Ok(n) => {
                                out.drain(..n);
                                continue;
                            }
                            // no room: wait for the socket to say there is, or for the exchange's end
                            Err(NetError::WouldBlock) => {
                                if !arm(t.port, id, c, true) {
                                    return Step::Done;
                                }
                                if !t.file(id, exchange_end) {
                                    return Step::Done;
                                }
                                return Step::Waits;
                            }
                            Err(_) => return Step::Done,
                        }
                    }
                    if *left == 0 {
                        c.s.shutdown_write();
                        c.phase = Phase::Drain { until: now + DRAIN };
                    }
                }
                Phase::Drain { until } => {
                    let until = *until;
                    let mut tmp = [0u8; 512];
                    loop {
                        match c.s.read(&mut tmp, now) {
                            Ok(0) | Err(NetError::Stack(_)) => return Step::Done,
                            Ok(_) => {}
                            Err(NetError::TimedOut) => break,
                            Err(_) => return Step::Done,
                        }
                    }
                    if now >= until {
                        return Step::Done;
                    }
                    if !arm(t.port, id, c, false) {
                        return Step::Done;
                    }
                    if !t.file(id, until.min(exchange_end)) {
                        return Step::Done;
                    }
                    return Step::Waits;
                }
            }
        }
    }

    /// Take every connection that is waiting (until the job has no room for one more, or the stack has none), serving each as it comes.
    /// `Err(code)`: the stack is gone, or nothing can be accepted and nothing is running to end and make room.
    fn accept_all(&mut self, listener: &Listener, now: u64) -> Result<(), i32> {
        while self.pause.may_accept() {
            if !self.room() {
                self.pause.refused();
                break;
            }
            match listener.try_accept() {
                Ok(s) => {
                    let id = self.next_id;
                    self.next_id += 1;
                    self.conns.insert(
                        id,
                        Conn {
                            s,
                            started: now,
                            buf: Vec::new(),
                            phase: Phase::Head,
                            rd_bound: false,
                            rd_armed: false,
                            wr_bound: false,
                            wr_armed: false,
                        },
                    );
                    self.serve(id, now);
                }
                // none waits (the bit is down): the port says when one does
                Err(NetError::WouldBlock) => break,
                Err(NetError::Closed) => return Err(6), // the stack died: the supervisor restarts us
                // a refused accept (the stack's pool, its heap, our account) is a plain failure of that call: stop asking until one of our connections
                // ends, which gives back what we may have been refused for
                Err(NetError::Stack(d)) => {
                    rt::println!("httpd: the stack refused an accept (status {d}): waiting for a connection of ours to end or the next to arrive");
                    self.pause.refused();
                }
                Err(NetError::Sys(e)) => {
                    rt::println!("httpd: a channel or socket could not be made for an accept (status {e}): waiting for a connection of ours to end or the next to arrive");
                    self.pause.refused();
                }
                Err(_) => break,
            }
        }
        // The stack's bit on the listener's channel, which it raises at every arrival and holds up while a connection waits: watched by level while the server
        // asks, and by edge while it is paused for a refusal (it is up for the connection that was refused, so a level watch would wake at once and for nothing).
        let want = if self.pause.watch_listener() {
            Watch::Level
        } else {
            Watch::Edge
        };
        if self.listener_watch != want && self.listener_watch != Watch::None {
            sys::port_unbind(self.t.port, KEY_LISTENER);
            self.listener_watch = Watch::None;
            self.listener_armed = false;
        }
        if !self.listener_armed {
            // (what an edge binding reports when it is made: the bit if it is up, and a closed peer, which is no arrival to skip)
            let sigs = sys::object_signals(listener.channel()).a1 as u32;
            let skip = sigs & proto::net::LISTENER_WAITING != 0 && sigs & signals::PEER_CLOSED == 0;
            let r = if self.listener_watch == want {
                // (already bound the right way: arm it again)
                sys::port_rearm(self.t.port, KEY_LISTENER)
            } else {
                sys::port_bind_flags(
                    self.t.port,
                    listener.channel(),
                    proto::net::LISTENER_WAITING | signals::PEER_CLOSED,
                    KEY_LISTENER,
                    match want {
                        Watch::Level => port_flags::ONESHOT,
                        _ => port_flags::ONESHOT | port_flags::EDGE,
                    },
                )
            };
            if r.status == 0 {
                if self.listener_watch != want {
                    // (an edge binding reports what is up when it is made, once: that report is no arrival)
                    self.edge_skip = want == Watch::Edge && skip;
                }
                self.listener_watch = want;
                self.listener_armed = true;
            }
        }
        Ok(())
    }
}

/// How the listener's bit is bound on the port.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Watch {
    None,
    Level,
    Edge,
}

#[no_mangle]
pub fn app_main() -> i32 {
    let p = match prog::start() {
        Ok(p) => p,
        Err(c) => return c,
    };
    let mut port = 8080u16;
    // `--quit-after N` (the tests): exit 0 once N connections have finished
    let mut quit_after = u64::MAX;
    let mut args = p.args().iter();
    while let Some(a) = args.next() {
        if a == b"-p" {
            port = args
                .next()
                .and_then(|n| core::str::from_utf8(n).ok())
                .and_then(|n| n.parse().ok())
                .unwrap_or(8080);
        } else if a == b"--quit-after" {
            quit_after = args
                .next()
                .and_then(|n| core::str::from_utf8(n).ok())
                .and_then(|n| n.parse().ok())
                .unwrap_or(u64::MAX);
        }
    }
    let (Some(svc), Some(www_h)) = (p.env.namespace(b"/svc"), p.env.namespace(b"/www")) else {
        let _ = p.complain(b"", "needs /svc and /www in its view");
        return 3;
    };
    let www = Fs::new(www_h);
    let net = match Net::connect(&mut Fs::new(svc), b"net") {
        Ok(n) => n,
        Err(_) => return 4,
    };
    // the largest backlog: the stack queues the connections, one accept is posted at a time
    let listener = match net.listen_stream(
        port,
        proto::net::limits::SOMAXCONN as usize,
        0,
        sys::clock_get() + 5000,
    ) {
        Ok(l) => l,
        Err(e) => {
            let _ = p.out(alloc::format!("httpd: cannot listen on {port}: {e:?}\n").as_bytes());
            return 5;
        }
    };
    rt::println!("httpd: listening on {}", listener.port);
    let port_h = sys::port_create();
    if port_h.status != 0 {
        return 8;
    }
    let mut srv = Server {
        t: Tables {
            port: port_h.a1 as u64,
            www,
            deadlines: Deadlines::new(),
        },
        conns: BTreeMap::new(),
        next_id: 1,
        finished: 0,
        pause: AcceptPause::new(),
        listener_armed: false,
        listener_watch: Watch::None,
        edge_skip: false,
    };
    // (connections that came before the binding existed are taken first)
    if let Err(code) = srv.accept_all(&listener, sys::clock_get()) {
        return code;
    }
    let mut packets = [rt::PortPacket::default(); 32];
    loop {
        if srv.finished >= quit_after && srv.conns.is_empty() {
            rt::println!("httpd: served {} connections, quitting", srv.finished);
            return 0;
        }
        // wait for an event, or until the first deadline (none: for ever)
        let until = srv.t.deadlines.next().unwrap_or(u64::MAX);
        let w = sys::port_wait_many(srv.t.port, &mut packets, until);
        let now = sys::clock_get();
        let n = if w.status == 0 { w.a1 } else { 0 };
        let mut listener_fired = false;
        for pk in &packets[..n.min(packets.len())] {
            if pk.key == KEY_LISTENER {
                srv.listener_armed = false;
                if srv.listener_watch == Watch::Edge {
                    if srv.edge_skip {
                        // (the report of the binding itself: arm again, which does not report the level)
                        srv.edge_skip = false;
                    } else {
                        srv.pause.arrival();
                    }
                }
                listener_fired = true;
                continue;
            }
            let (id, write) = (pk.key >> 1, pk.key & 1 == 1);
            if let Some(c) = srv.conns.get_mut(&id) {
                if write {
                    c.wr_armed = false;
                } else {
                    c.rd_armed = false;
                }
                srv.serve(id, now);
            }
        }
        // the connections whose deadline has come
        for id in srv.t.deadlines.pop_due(now) {
            srv.serve(id, now);
        }
        // (a connection that ended makes room; the listener's event, or an unpaused server, takes what waits)
        if listener_fired || !srv.listener_armed {
            if let Err(code) = srv.accept_all(&listener, now) {
                return code;
            }
        }
    }
}
