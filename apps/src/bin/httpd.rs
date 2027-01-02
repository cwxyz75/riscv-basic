//! `httpd [-p PORT]` (S9-SPEC 10.1): the demo web server. It serves the path `/www` of its namespace (with whatever is mounted below it) on `PORT`
//! (default 8080) on TCP sockets, one thread, one listener and as many connections as its job has room for, each a
//! small state machine. HTTP/1.0 semantics (one request per connection, `Connection: close`), `GET` and `HEAD` only, every failure a
//! status and a close, a file that cannot be finished after its head was sent is **aborted** (a reset), never left looking
//! complete. The parser and the path sanitising are the pure `http1` crate.
//!
//! **Event-driven** (NLIM3): it listens with the largest backlog and waits on one `epoll` set for the listener (a connection waits), each
//! connection's socket (bytes to read, or room to write, only while it has output) and the next deadline, which `http1::Deadlines` indexes. It
//! serves what fired and the connections whose deadline has come, never a scan of every connection and never a nap. A refusal to take
//! an accept (its job is full) stops it accepting until a connection ends. A file is opened refusing a symbolic link anywhere in its path, so nothing outside
//! `/www` is served.
#![no_std]
#![no_main]
extern crate alloc;

#[path = "../common.rs"]
mod common;

use alloc::vec::Vec;
use core::fmt::Write;
use falloc::{FMap, Reserved};
use http1::{
    content_type, parse_request, path_segments, response_head, AcceptPause, Deadlines, Method,
};
use os::{Event, EventSet, File, Interest, Listener, Socket};

/// How long a connection may take to send a complete request head, from its accept. The peer's own retransmission decides how late a head can
/// be on a link that loses frames: a sender's retransmission timer starts at a second or more and doubles (the emulated network's, which the
/// host's clients go through, at six seconds when its handshake itself was repeated), so a head lost once or twice arrives after several
/// seconds, and a server that gave up at five answered a well-formed request with a 408 (soak 2026-11-30, the lossy link, `400 for a body`).
/// Fifteen seconds outlasts four losses in a row at the shortest timer and ends well inside the exchange's thirty.
const HEAD_TIMEOUT: u64 = 15_000;
const EXCHANGE_TIMEOUT: u64 = 30_000;
const DRAIN: u64 = 1000;
const PIECE: usize = 16 * 1024;
/// The listener's key in the set; a connection's is its id plus `KEY_CONNECTIONS`.
const KEY_LISTENER: u64 = 0;
/// The edge registration of the listener (a duplicate of its descriptor).
const KEY_EDGE: u64 = 1;
const KEY_CONNECTIONS: u64 = 2;

const ENOENT: i32 = 2;
const EAGAIN: i32 = 11;
const EISDIR: i32 = 21;
const ENOTDIR: i32 = 20;
const EINTR: i32 = 4;
const EINVAL: i32 = 22;
const ENAMETOOLONG: i32 = 36;
const ELOOP: i32 = 40;
const EILSEQ: i32 = 84;
const EACCES: i32 = 13;
const ENETDOWN: i32 = 100;

/// A line on the debug output, for a server that was given the debug resource.
macro_rules! log {
    ($($arg:tt)*) => {{
        let mut line = os::pure::Fixed::<160>::new();
        let _ = writeln!(line, $($arg)*);
        let _ = os::debug_print(core::str::from_utf8(line.as_bytes()).unwrap_or(""));
    }};
}

enum Phase {
    /// Reading the request head.
    Head,
    /// Sending: `out` holds what remains of the head and the current piece; `file` the source, `off` the next file offset.
    Send {
        out: Vec<u8>,
        file: Option<File>,
        off: u64,
        left: u64,
    },
    /// All sent and our side shut down: read until the peer closes or `DRAIN` ms pass.
    Drain { until: u64 },
}

struct Conn {
    s: Socket,
    started: u64,
    buf: Vec<u8>,
    phase: Phase,
    /// The socket is in the set.
    registered: bool,
    /// Its one-shot registration is armed, for room to write (`Some(true)`) or for bytes to read.
    armed: Option<bool>,
}

fn status_response(status: u16) -> Vec<u8> {
    let body = alloc::format!("{status}\n");
    let mut h = response_head(status, "text/plain; charset=utf-8", body.len() as u64);
    h.extend_from_slice(body.as_bytes());
    h
}

/// The regular file at `path`, and its size, `Err` the status to answer.
fn open_regular(path: &[u8]) -> Result<Option<(File, u64)>, u16> {
    match File::open_confined(path) {
        Ok(f) => match f.metadata() {
            Ok(m) if m.is_file() => Ok(Some((f, m.size))),
            Ok(m) if m.is_dir() => Ok(None),
            Ok(_) => Err(404),
            Err(_) => Err(500),
        },
        Err(os::Error(EISDIR)) => Ok(None),
        Err(os::Error(ENOENT | ENOTDIR | ELOOP | EINVAL | ENAMETOOLONG | EILSEQ)) => Err(404),
        Err(_) => Err(500),
    }
}

/// Work out the response for a parsed request: the head (and for a file, the file and its size).
fn respond(method: Method, target: &[u8]) -> (Vec<u8>, Option<(File, u64)>) {
    let segs = match path_segments(target) {
        Ok(s) => s,
        Err(r) => return (status_response(r.status()), None),
    };
    let mut path: Vec<u8> = b"/www".to_vec();
    for s in &segs {
        path.push(b'/');
        path.extend_from_slice(s);
    }
    // a directory (or the root, which is one) serves its index.html
    let mut found = if segs.is_empty() {
        Ok(None)
    } else {
        open_regular(&path)
    };
    if matches!(found, Ok(None)) {
        path.extend_from_slice(b"/index.html");
        found = open_regular(&path);
    }
    let (file, size) = match found {
        Ok(Some(f)) => f,
        Ok(None) => return (status_response(404), None),
        Err(status) => return (status_response(status), None),
    };
    let name = path.rsplit(|&c| c == b'/').next().unwrap_or(&path);
    let head = response_head(200, content_type(name), size);
    if method == Method::Head {
        return (head, None);
    }
    (head, Some((file, size)))
}

/// What a connection's run ends in.
enum Step {
    /// Waiting for an event or its deadline (filed).
    Waits,
    Done,
}

/// Arm the one-shot registration of `c`'s socket in `set` for connection `id` (add it the first time). `false`: it cannot be watched.
fn arm(set: &EventSet, id: u64, c: &mut Conn, write: bool) -> bool {
    if c.armed == Some(write) {
        return true;
    }
    let interest = if write {
        Interest::WRITE
    } else {
        Interest::READ
    }
    .once();
    let key = id + KEY_CONNECTIONS;
    let r = if c.registered {
        set.modify(c.s.number(), interest, key)
    } else {
        set.add(c.s.number(), interest, key)
    };
    if r.is_ok() {
        c.registered = true;
        c.armed = Some(write);
    }
    r.is_ok()
}

/// What a connection's run needs besides the connection: the set and the deadline index (apart from the table of
/// connections, so that a connection is run in place, with no removal and reinsertion of its row).
struct Tables {
    set: EventSet,
    deadlines: Deadlines,
}

impl Tables {
    /// File `id`'s deadline. `false`: the heap has no room for the two rows of the index, and the connection ends (a plain end).
    fn file(&mut self, id: u64, deadline: u64) -> bool {
        if self.deadlines.set(id, deadline).is_err() {
            self.deadlines.remove(id);
            return false;
        }
        true
    }
}

struct Server {
    t: Tables,
    conns: FMap<u64, Conn>,
    next_id: u64,
    finished: u64,
    /// The job refused an accept: no more are asked for until a connection ends.
    pause: AcceptPause,
    /// The listener's one-shot binding is armed.
    listener_armed: bool,
}

impl Server {
    /// Make room for one more connection's entry (its rows of the deadline index are made as they are filed). `false`: no memory.
    fn room(&mut self) -> bool {
        self.conns.reserve(1).is_ok()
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
                // (the connection's socket closes with it, and its registration with it)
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
                        match c.s.stream().read(&mut tmp) {
                            Ok(0) => return Step::Done,
                            Ok(n) => {
                                c.buf.extend_from_slice(&tmp[..n]);
                                if http1::head_end(&c.buf).is_some()
                                    || c.buf.len() > http1::MAX_HEAD
                                {
                                    break;
                                }
                            }
                            Err(os::Error(EAGAIN)) => break,
                            Err(_) => return Step::Done,
                        }
                    }
                    let have_head =
                        http1::head_end(&c.buf).is_some() || c.buf.len() > http1::MAX_HEAD;
                    if have_head {
                        let (head, file) = match parse_request(&c.buf) {
                            Ok(r) => respond(r.method, &r.target),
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
                        log!(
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
                    if !arm(&t.set, id, c, false) {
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
                        if let Some(f) = file.as_ref() {
                            let mut piece = alloc::vec![0u8; PIECE.min(*left as usize)];
                            match f.read_at(&mut piece, *off) {
                                Ok(n) if n > 0 => {
                                    piece.truncate(n);
                                    *off += n as u64;
                                    *left -= n as u64;
                                    *out = piece;
                                }
                                _ => {
                                    // the file cannot be finished: a reset, so the body is never taken for complete
                                    let _ = c.s.abort_on_close();
                                    return Step::Done;
                                }
                            }
                        }
                    }
                    if !out.is_empty() {
                        match c.s.send(out) {
                            Ok(n) => {
                                out.drain(..n);
                                continue;
                            }
                            // no room: wait for the socket to say there is, or for the exchange's end
                            Err(os::Error(EAGAIN)) => {
                                if !arm(&t.set, id, c, true) {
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
                        let _ = c.s.shutdown_write();
                        c.phase = Phase::Drain { until: now + DRAIN };
                    }
                }
                Phase::Drain { until } => {
                    let until = *until;
                    let mut tmp = [0u8; 512];
                    loop {
                        match c.s.stream().read(&mut tmp) {
                            Ok(0) => return Step::Done,
                            Ok(_) => {}
                            Err(os::Error(EAGAIN)) => break,
                            Err(_) => return Step::Done,
                        }
                    }
                    if now >= until {
                        return Step::Done;
                    }
                    if !arm(&t.set, id, c, false) {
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
            match listener.accept() {
                Ok(s) => {
                    let id = self.next_id;
                    self.next_id += 1;
                    // (room was made before the accept)
                    self.conns
                        .insert_reserved(
                            id,
                            Conn {
                                s,
                                started: now,
                                buf: Vec::new(),
                                phase: Phase::Head,
                                registered: false,
                                armed: None,
                            },
                        )
                        .reserved();
                    self.serve(id, now);
                }
                // none waits: the set says when one does
                Err(os::Error(EAGAIN | EINTR | EINVAL)) => break,
                Err(os::Error(ENETDOWN)) => return Err(6), // the stack died: the supervisor restarts us
                // a refused accept (the stack's pool, its heap, our account) is a plain failure of that call: stop asking until one of our connections
                // ends, which gives back what we may have been refused for
                Err(e) => {
                    log!("httpd: an accept was refused ({e}): waiting for a connection of ours to end or the next to arrive");
                    self.pause.refused();
                }
            }
        }
        // The listener, which is readable while a connection waits: watched by level while the server asks. While it is paused for a refusal it is readable
        // for the connection that was refused, so the level is not watched (it would wake the server at once, for nothing): the edge registration
        // `KEY_EDGE` made at the start hears each arrival then.
        if !self.listener_armed && self.pause.watch_listener() {
            self.listener_armed = self
                .t
                .set
                .modify(listener.number(), Interest::READ.once(), KEY_LISTENER)
                .is_ok();
        }
        Ok(())
    }
}

os::entry!(run);

fn run(argv: os::Args) -> i32 {
    let mut port = 8080u16;
    // `--quit-after N` (the tests): exit 0 once N connections have finished
    let mut quit_after = u64::MAX;
    let mut args = common::operands(argv).into_iter();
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
    let no_view = || {
        let _ = common::complain(argv, b"", "needs /svc and /www in its view");
        3
    };
    if !os::symlink_metadata(b"/www").is_ok_and(|m| m.is_dir()) {
        return no_view();
    }
    // (as many connections as the job has room for, not as the table's soft limit)
    let _ = os::raise_descriptor_limit();
    // the largest backlog: the stack queues the connections
    let listener = match Listener::bind(port) {
        Ok(l) => l,
        // (below 1024 the refusal is the stack's, of a view that has no `net-priv`)
        Err(os::Error(EACCES)) if port == 0 || port >= 1024 => return no_view(),
        Err(os::Error(ENETDOWN)) => return 4,
        Err(e) => {
            let _ = common::out(alloc::format!("httpd: cannot listen on {port}: {e}\n").as_bytes());
            return 5;
        }
    };
    let (Ok(port), Ok(edge), Ok(set)) = (listener.port(), listener.duplicate(), EventSet::new())
    else {
        return 8;
    };
    log!("httpd: listening on {port}");
    let mut srv = Server {
        t: Tables {
            set,
            deadlines: Deadlines::new(),
        },
        conns: FMap::new(),
        next_id: 1,
        finished: 0,
        pause: AcceptPause::new(),
        listener_armed: false,
    };
    // The listener by edge, for good: it is listed once for any number of arrivals until the set reports it, so no arrival is missed between a report
    // and the next look, and it is heard only by a paused server (see `accept_all`). The level registration is armed there.
    if let Err(e) = srv
        .t
        .set
        .add(edge.number(), Interest::READ.edge(), KEY_EDGE)
        .and_then(|()| {
            srv.t
                .set
                .add(listener.number(), Interest::READ.once(), KEY_LISTENER)
        })
    {
        log!("httpd: cannot watch the listener ({e})");
        return 8;
    }
    srv.listener_armed = true;
    // (connections that came before the registrations existed are taken first)
    if let Err(code) = srv.accept_all(&listener, os::millis()) {
        return code;
    }
    let mut events = [Event::EMPTY; 32];
    loop {
        if srv.finished >= quit_after && srv.conns.is_empty() {
            log!("httpd: served {} connections, quitting", srv.finished);
            return 0;
        }
        // wait for an event, or until the first deadline (none: for ever)
        let until = srv.t.deadlines.next();
        let n = srv
            .t
            .set
            .wait(&mut events, until.map(|t| t.saturating_sub(os::millis())));
        let now = os::millis();
        let mut listener_fired = false;
        for e in &events[..n] {
            if e.key() == KEY_LISTENER {
                srv.listener_armed = false;
                listener_fired = true;
                continue;
            }
            if e.key() == KEY_EDGE {
                // (an arrival, or the report the registration made when it was added: heard by a paused server, and taken for nothing by one that is asking)
                srv.pause.arrival();
                listener_fired = true;
                continue;
            }
            let id = e.key() - KEY_CONNECTIONS;
            if let Some(c) = srv.conns.get_mut(&id) {
                c.armed = None;
                srv.serve(id, now);
            }
        }
        // the connections whose deadline has come
        while let Some(id) = srv.t.deadlines.pop_due(now) {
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
