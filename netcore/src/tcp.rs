//! TCP inside the core (S9-SPEC 5.9, 5.11, 5.13, 7.1): the connection table, listeners with posted accepts, TIME-WAIT
//! records, orphans, the loopback queue, initial sequence numbers and ephemeral ports. Each connection is a `nettcp::Conn`;
//! this module is what dispatches segments to it, wraps its segments in IP and gives the application side (`netd`) a small
//! API: bytes in and out, time as an argument. It makes no kernel call and knows nothing about sockets.
//!
//! **A pass costs what has something to do** (T330), never the number of connections: the deadlines of the connections (and of the TIME-WAIT
//! records) are kept in order, so a pass looks at those that are due and the next deadline is the first; the connections a segment, the
//! application or a timer has touched since they last sent are in a queue, and only those are asked for segments; orphans are a set of their own.
use super::*;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use nettcp::conn::{Conn, Event as CEvent, RateLimit, Reason, State, Tuple};
use nettcp::room::{tree_room, trees_room};
use nettcp::siphash;

pub use nettcp::conn::Config as TcpConfig;
pub use nettcp::room::NodeRoom;

/// What a listener's owner is asked at the two points where a passive connection costs memory (OD411): at the SYN (`bytes` is a
/// half-open record, as Linux's request sock) and at the handshake's last ACK (`bytes` is the two buffers the connection then holds).
/// A refusal changes nothing: the SYN is dropped, or the ACK is ignored and the peer's retransmission asks again. The owner charges what it
/// admits to the listener's account, and gets it back with the connection's `Released`.
pub trait Admission {
    /// May listener `l` take `bytes` more, for `what`? `true` means they are charged.
    fn admit(&mut self, l: ListenerId, bytes: usize, what: Admit) -> bool;
    /// Give back `bytes` just admitted (the connection could not be made after all: no heap).
    fn refund(&mut self, l: ListenerId, bytes: usize);
}

/// What an admission is for: the half-open record of a SYN (no buffers: a stack under memory pressure still takes it, as every stack takes a
/// SYN it has room for), or the two buffers of an established connection (which a stack under pressure refuses, as it refuses a growth).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Admit {
    Record,
    Buffers,
}

/// Admits everything (the host tests that do not exercise memory).
pub struct Unlimited;

impl Admission for Unlimited {
    fn admit(&mut self, _: ListenerId, _: usize, _: Admit) -> bool {
        true
    }
    fn refund(&mut self, _: ListenerId, _: usize) {}
}

/// The ceilings of the two sets that outlive their connection (Linux's `tcp_max_orphans` and `tcp_max_tw_buckets`, both `ehash / 2` at boot):
/// the owner sets them from RAM (`Core::set_tcp_limits`); the default is none, for the host tests. Connections themselves have no ceiling
/// here: the owner bounds them by what each charges.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TcpLimits {
    /// Orphans (connections whose owner is gone and that are still draining); one more resets the oldest.
    pub max_orphans: usize,
    /// TIME-WAIT records; past this a connection that would leave one closes at once and keeps none.
    pub max_tw: usize,
}

impl Default for TcpLimits {
    fn default() -> TcpLimits {
        TcpLimits {
            max_orphans: usize::MAX,
            max_tw: usize::MAX,
        }
    }
}

/// The largest backlog (`net.core.somaxconn`, `proto::net::limits::SOMAXCONN`): what `tcp_listen` asks for.
pub const SOMAXCONN: usize = 4096;

pub type ConnId = u32;
pub type ListenerId = u32;

/// What a record in an ordered map or set costs the heap: the node a lone entry of `entry` bytes (key and value) may need (11 entries and 12
/// edges, and its header) is at least 5/11 full, so one record's share is that node over 5, and the nodes above it add at most a fifth;
/// the same figure as `svc::ACCOUNT_BYTES` and `proto::net::btree_slot_bytes`. Rounded up to a multiple of 8.
pub const fn btree_slot_bytes(entry: usize) -> usize {
    let node = 16 + 11 * entry + 12 * 8;
    let share = node / 5;
    (share + share / 5).div_ceil(8) * 8
}

/// The most `Conn::charged_bytes` a connection made with `cfg` can have at the start: both buffers and the window-scale slack the receive
/// buffer carries when scaling is offered (an active open always has it; a passive one only when the peer's SYN offered scaling). The
/// owner of an active open charges this before it connects, and gives back what the connection does not hold.
pub fn tcp_charge_bound(cfg: &TcpConfig) -> usize {
    Conn::charge_bound(cfg)
}

/// What a TCP connection costs the heap apart from its buffers (`Conn::charged_bytes`): its entry and the rows of its indexes (the table,
/// the tuple index, and at once the timers, the orphans, the wants and the segments-arrived sets, and a place in the work queue), so
/// that what the owner charges for a connection is what the stack keeps for it. The owner adds its own state.
pub const fn tcp_record_bytes() -> usize {
    use core::mem::size_of;
    btree_slot_bytes(size_of::<ConnId>() + size_of::<Entry>())
        + btree_slot_bytes(size_of::<Four>() + size_of::<ConnId>())
        + btree_slot_bytes(size_of::<(Instant, ConnId)>())
        + btree_slot_bytes(size_of::<(Instant, ConnId)>())
        + 2 * btree_slot_bytes(size_of::<ConnId>())
        + size_of::<ConnId>()
}

pub const ORPHAN_LIFE: Instant = 20 * SEC;
pub const LOOPBACK_QUEUE: usize = 1000;
/// Segments one connection may emit per `poll`, so a bulk sender cannot take every transmit slot.
pub const SEGMENTS_PER_CONN: usize = 8;
const AMOUNT_RST_PER_SEC: u32 = 100;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConnectError {
    NotConfigured,
    NoRoute,
    NoPorts,
    AddrInUse,
    /// The heap has no room for the connection's buffers: nothing was kept.
    NoMemory,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ListenError {
    AddrInUse,
    NotConfigured,
    /// The heap has no room for the listener's rows: nothing was kept.
    NoMemory,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AcceptError {
    NoSuchListener,
    /// The heap has no room for the accept's rows: nothing was kept.
    NoMemory,
    /// An accept with this cookie is already posted.
    Duplicate,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResetReason {
    PeerReset,
    TimedOut,
    Aborted,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FailReason {
    Refused,
    TimedOut,
    Unreachable,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum TcpEvent {
    /// An active open completed.
    Connected {
        conn: ConnId,
        local: (Ip, u16),
        remote: (Ip, u16),
    },
    /// A connection was established and no accept is posted: it waits in the listener's queue. Said once for each, so that a client that
    /// watches the listener hears of every arrival (an edge for each connection, as Linux's wake-up on each one added to the accept queue).
    Queued { listener: ListenerId },
    /// A posted accept became an established connection.
    Accepted {
        listener: ListenerId,
        cookie: u32,
        conn: ConnId,
        local: (Ip, u16),
        remote: (Ip, u16),
    },
    /// An active open failed (nothing was ever established).
    ConnectFailed { conn: ConnId, reason: FailReason },
    /// The peer's FIN arrived in order: every byte before it is in the receive buffer.
    PeerFin { conn: ConnId },
    /// An established connection ended abnormally.
    Reset { conn: ConnId, reason: ResetReason },
    /// A clean end (or TIME-WAIT began): the connection is gone from the table.
    Closed { conn: ConnId },
    /// SYNs are being dropped because the listener's backlog is full or its owner refused the bytes (at most one a second per listener).
    AcceptStarved { listener: ListenerId },
    /// The listener's owner admitted `bytes` for a passive connection (its half-open record at the SYN, its buffers at the handshake's last
    /// ACK): they are charged to the listener until the connection is `Released`, or until an accept takes the connection.
    Admitted {
        listener: ListenerId,
        conn: ConnId,
        bytes: usize,
    },
    /// The connection left the table, whatever the reason and whether or not anybody was told (an orphan's end, a failed
    /// open, a TIME-WAIT conversion, a half-open one dropped): exactly once per connection, last. `admitted` is the sum of what the
    /// listener's owner admitted for it (0 for an active open). The adapter releases what it charged for it.
    Released { conn: ConnId, admitted: usize },
}

struct Entry {
    conn: Conn,
    /// The listener of a passive connection that no accept has taken yet (half-open, or established and waiting in the accept queue).
    from: Option<ListenerId>,
    /// It is in its listener's accept queue.
    in_queue: bool,
    /// Its place in that queue (the order it was established in).
    qseq: u64,
    /// What the listener's owner has admitted for this connection (`Admission::admit`).
    admitted: usize,
    established: bool,
    /// The owner's channel closed; the connection drains until this long after `Some(t)`.
    orphan_since: Option<Instant>,
    soft_unreach: bool,
    /// Both FINs are done but the owner has not read everything yet: the entry stays until it has.
    closed_pending: bool,
    /// The deadline this connection is filed under in `Tcp::timers`.
    timer: Option<Instant>,
    /// It is in `Tcp::work`.
    queued: bool,
    /// The orphan has been reset (its life is over, its data will never be read, or there were too many): it is not reset again.
    orphan_reset: bool,
    /// The buffer sizes last reported by `take_tcp_buffer_wants` (what is wanted again is reported only when it rises).
    want_seen: (usize, usize),
    /// It is in `Tcp::wants`.
    want_queued: bool,
    /// It is in `Tcp::arrived`.
    arrived: bool,
}

/// The entry of a connection that has just been made.
fn entry(conn: Conn, from: Option<ListenerId>) -> Entry {
    Entry {
        conn,
        from,
        in_queue: false,
        qseq: 0,
        admitted: 0,
        established: false,
        orphan_since: None,
        soft_unreach: false,
        closed_pending: false,
        timer: None,
        queued: false,
        orphan_reset: false,
        want_seen: (0, 0),
        want_queued: false,
        arrived: false,
    }
}

/// The next time `e` needs a pass for itself: a timer of its connection, or the end of its life as an orphan.
fn deadline_of(e: &Entry) -> Option<Instant> {
    let conn = if e.conn.is_closed() {
        None
    } else {
        e.conn.next_deadline()
    };
    let orphan = e
        .orphan_since
        .filter(|_| !e.orphan_reset)
        .map(|t| t + ORPHAN_LIFE);
    [conn, orphan].into_iter().flatten().min()
}

struct Listener {
    addr: Option<Ip>,
    port: u16,
    /// The most connections it holds, half-open and established, that no accept has taken (`listen`'s argument, clamped by the owner).
    backlog: usize,
    /// The buffers its connections are made with (the listener's own sizes; an accept's are adopted when it takes one).
    cfg: TcpConfig,
    /// The posted accepts by the order they were posted (`next_seq`, which only grows): the oldest is the first row. A cancel removes a row
    /// from both maps, each a lookup.
    posted: BTreeMap<u64, (u32, TcpConfig)>,
    /// The sequence number of the accept posted with a cookie.
    posted_seq: BTreeMap<u32, u64>,
    next_seq: u64,
    /// The established connections no accept has taken, oldest first.
    queue: BTreeMap<u64, ConnId>,
    next_qseq: u64,
    /// The connections in SYN-RECEIVED.
    half_open: BTreeSet<ConnId>,
    last_starved: Option<Instant>,
}

/// `(local, local port, remote, remote port)`: a connection, or what remains of it.
type Four = (Ip, u16, Ip, u16);

fn four(t: Tuple) -> Four {
    (t.local, t.lport, t.remote, t.rport)
}

/// A queue of connection ids, each at most once (the connection's own flag says it is in), whose memory is made before a connection exists so
/// that putting one in never allocates: `reserve(live)` has room for every live connection that is not in it already. An id whose
/// connection has gone stays until it is taken out (the owner of the queue skips it).
struct Marked {
    items: VecDeque<ConnId>,
    /// How many live connections are in it (their flag is set).
    flagged: usize,
}

impl Marked {
    fn new() -> Marked {
        Marked {
            items: VecDeque::new(),
            flagged: 0,
        }
    }
    /// Room for every one of `live` connections not in the queue to be put in. `false`, and nothing changed, when the heap has none.
    fn reserve(&mut self, live: usize) -> bool {
        self.items
            .try_reserve(live.saturating_sub(self.flagged))
            .is_ok()
    }
    fn push(&mut self, id: ConnId) {
        debug_assert!(self.items.capacity() > self.items.len());
        self.items.push_back(id);
        self.flagged += 1;
    }
}

struct TimeWaitRec {
    tuple: Tuple,
    snd_nxt: u32,
    rcv_nxt: u32,
    until: Instant,
}

pub struct Tcp {
    conns: BTreeMap<ConnId, Entry>,
    by_tuple: BTreeMap<(Ip, u16, Ip, u16), ConnId>,
    listeners: BTreeMap<ListenerId, Listener>,
    /// The listener of a port.
    listen_ports: BTreeMap<u16, ListenerId>,
    /// The TIME-WAIT records by their four-tuple: what a segment, a connect or a timer asks is one lookup.
    time_wait: BTreeMap<Four, TimeWaitRec>,
    /// The TIME-WAIT records by the time they end.
    time_wait_timers: BTreeSet<(Instant, Four)>,
    /// The connections by their deadline (`deadline_of`).
    timers: BTreeSet<(Instant, ConnId)>,
    /// Connections that may have something to send or to report, in the order they were touched; each once.
    work: Marked,
    /// The live orphans, oldest first: one that has been reset leaves the set at once (it stays in the table until its reset is seen).
    orphans: BTreeSet<(Instant, ConnId)>,
    /// Connections whose autotuning want rose since `take_tcp_buffer_wants`, each once.
    wants: Marked,
    /// The connections a segment has arrived for since `take_tcp_ready`, each once.
    arrived: Marked,
    secret: [u8; 16],
    next_id: u32,
    rst_limiter: RateLimit,
    challenge_limiter: RateLimit,
    events: Vec<TcpEvent>,
    /// Packets to ourselves: `(src, dst, tcp bytes)`.
    loopback: VecDeque<(Ip, Ip, Vec<u8>)>,
    /// UDP datagrams to ourselves: `(src, dst, udp bytes)`, delivered on the next poll, never through the device.
    pub(crate) udp_loop: VecDeque<(Ip, Ip, Vec<u8>)>,
    port_counter: u32,
    /// Per-connection visits made (timers run, segments polled): what the cost of a pass is counted in (T330).
    visits: u64,
    limits: TcpLimits,
    /// Orphan rows read to choose the one to reset (what the step-count test reads).
    orphan_visits: u64,
    /// What the owner charges for a passive connection's record (its half-open SYN: what `Admission::admit` is asked at the SYN).
    conn_bytes: usize,
    /// The probe of the heap asked before a table grows (none: the host tests that do not exercise memory).
    pub(crate) room: Option<NodeRoom>,
}

impl Tcp {
    pub fn new() -> Tcp {
        Tcp {
            conns: BTreeMap::new(),
            by_tuple: BTreeMap::new(),
            listeners: BTreeMap::new(),
            listen_ports: BTreeMap::new(),
            time_wait: BTreeMap::new(),
            time_wait_timers: BTreeSet::new(),
            timers: BTreeSet::new(),
            work: Marked::new(),
            orphans: BTreeSet::new(),
            wants: Marked::new(),
            arrived: Marked::new(),
            secret: [0; 16],
            next_id: 1,
            rst_limiter: RateLimit::new(AMOUNT_RST_PER_SEC),
            challenge_limiter: RateLimit::new(AMOUNT_RST_PER_SEC),
            events: Vec::new(),
            loopback: VecDeque::new(),
            udp_loop: VecDeque::new(),
            port_counter: 0,
            visits: 0,
            limits: TcpLimits::default(),
            orphan_visits: 0,
            conn_bytes: tcp_record_bytes(),
            room: None,
        }
    }
}

impl Default for Tcp {
    fn default() -> Tcp {
        Tcp::new()
    }
}

fn is_loopback(a: Ip) -> bool {
    a[0] == 127
}

/// What the application learns about a connection.
#[derive(Clone, Copy, Debug)]
pub struct ConnInfo {
    pub state: State,
    pub tuple: Tuple,
    pub cwnd: u32,
    pub ssthresh: u32,
    pub rto_ns: u64,
    pub unacked: usize,
    /// Bytes sent and not yet acknowledged (`SND.NXT - SND.UNA`).
    pub in_flight: u32,
    pub readable: usize,
    /// The window scale shifts in force (0 and 0 unless both sides offered the option).
    pub snd_wscale: u8,
    pub rcv_wscale: u8,
    /// The buffers' current sizes.
    pub snd_buf: usize,
    pub rcv_buf: usize,
}

impl Core {
    // ------------------------------------------------------------------ setup and queries

    /// The 16-byte boot secret that keys initial sequence numbers and ephemeral ports (S9-SPEC 5.10).
    pub fn set_tcp_secret(&mut self, secret: [u8; 16]) {
        self.tcp.secret = secret;
    }

    pub fn tcp_conn_count(&self) -> usize {
        self.tcp.conns.len()
    }
    /// How many times a connection has been looked at by the passes so far.
    pub fn tcp_visits(&self) -> u64 {
        self.tcp.visits
    }
    pub fn tcp_listener_count(&self) -> usize {
        self.tcp.listeners.len()
    }
    pub fn tcp_time_wait_count(&self) -> usize {
        self.tcp.time_wait.len()
    }
    /// The live orphans (those not reset yet).
    pub fn tcp_orphan_count(&self) -> usize {
        self.tcp.orphans.len()
    }
    /// The ceilings of orphans and TIME-WAIT records (see [`TcpLimits`]). Lowering one does not end what is kept: the next orphan or record
    /// meets it.
    pub fn set_tcp_limits(&mut self, limits: TcpLimits) {
        self.tcp.limits = limits;
    }
    /// What the owner charges for a passive connection's record: what `Admission::admit` is asked at a SYN, and what the SYN's connection is
    /// counted as holding until its buffers come (the owner's own figure, which includes the core's `tcp_record_bytes`).
    pub fn set_conn_bytes(&mut self, bytes: usize) {
        self.tcp.conn_bytes = bytes;
    }
    /// Ask this probe of the heap before a table of the stack grows (a connection's rows, an accept's, a TIME-WAIT record, an out-of-order
    /// range): a refusal is a dropped SYN, a refused open or accept, or a dropped segment, never an abort. The default is no probe.
    pub fn set_node_room(&mut self, room: Option<NodeRoom>) {
        self.tcp.room = room;
    }
    /// The next id a connection or listener is given (a test's way to start near the wrap of the counter).
    #[doc(hidden)]
    pub fn tcp_set_next_id(&mut self, next: u32) {
        self.tcp.next_id = next.max(1);
    }
    /// The orphan rows read so far to choose one to reset: one for each reset (a test's step count).
    #[doc(hidden)]
    pub fn tcp_orphan_visits(&self) -> u64 {
        self.tcp.orphan_visits
    }
    /// The oldest live orphan (a test's view of what the next reset takes).
    #[doc(hidden)]
    pub fn tcp_orphan_oldest(&self) -> Option<ConnId> {
        self.tcp.orphans.first().map(|&(_, id)| id)
    }
    pub fn tcp_posted_accepts(&self, l: ListenerId) -> usize {
        self.tcp.listeners.get(&l).map_or(0, |l| l.posted.len())
    }
    /// The established connections of listener `l` that no accept has taken yet.
    pub fn tcp_queued(&self, l: ListenerId) -> usize {
        self.tcp.listeners.get(&l).map_or(0, |l| l.queue.len())
    }
    /// Reset the connection that has waited the shortest time in listener `l`'s accept queue, if there is one (a step in the queue's map and the
    /// reset's own): what the stack gives back when memory is gone and a post cannot be made, so that it can be made after it. Returns whether
    /// one was reset. The connection's memory comes back with its `Released` event, as for any reset.
    pub fn tcp_drop_newest_queued(&mut self, l: ListenerId) -> bool {
        let Some(id) = self
            .tcp
            .listeners
            .get(&l)
            .and_then(|l| l.queue.last_key_value().map(|(_, &id)| id))
        else {
            return false;
        };
        self.tcp_abort(id);
        true
    }
    /// The connections of listener `l` in SYN-RECEIVED.
    pub fn tcp_half_open(&self, l: ListenerId) -> usize {
        self.tcp.listeners.get(&l).map_or(0, |l| l.half_open.len())
    }

    /// Everything that happened to connections since the last call.
    pub fn take_tcp_events(&mut self) -> Vec<TcpEvent> {
        core::mem::take(&mut self.tcp.events)
    }

    /// The connections a segment has arrived for since the last call: those whose bytes, room or end of stream may be new to the application.
    pub fn take_tcp_ready(&mut self) -> Vec<ConnId> {
        let mut out = Vec::with_capacity(self.tcp.arrived.flagged);
        while let Some(id) = self.tcp.arrived.items.pop_front() {
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                if e.arrived {
                    e.arrived = false;
                    self.tcp.arrived.flagged -= 1;
                    out.push(id);
                }
            }
        }
        out
    }

    /// A segment has arrived for `id`: the owner will be told on its next `take_tcp_ready`.
    fn tcp_arrived(&mut self, id: ConnId) {
        if let Some(e) = self.tcp.conns.get_mut(&id) {
            if !e.arrived {
                e.arrived = true;
                self.tcp.arrived.push(id);
            }
        }
    }

    /// File `id` under its deadline as it is now.
    fn tcp_reindex(&mut self, id: ConnId) {
        let Some(e) = self.tcp.conns.get_mut(&id) else {
            return;
        };
        let mut d = deadline_of(e);
        if d != e.timer {
            if let Some(t) = e.timer {
                self.tcp.timers.remove(&(t, id));
            }
            if let Some(t) = d {
                // (a row of the set of timers may need a node, which the heap may refuse: the connection is reset then, a plain end that
                // needs no row, and the reset is sent by the next pass; never an abort of the stack)
                if tree_room(
                    self.tcp.room,
                    core::mem::size_of::<(Instant, ConnId)>(),
                    self.tcp.timers.len(),
                ) {
                    self.tcp.timers.insert((t, id));
                } else {
                    e.conn.abort();
                    if let Some(since) = e.orphan_since {
                        if !e.orphan_reset {
                            e.orphan_reset = true;
                            self.tcp.orphans.remove(&(since, id));
                        }
                    }
                    self.counters.tcp_no_memory += 1;
                    d = None;
                    if !e.queued {
                        e.queued = true;
                        self.tcp.work.push(id);
                    }
                }
            }
            e.timer = d;
        }
    }

    /// Something has happened to `id` (a segment, a call, a timer): file its deadline, and have the next pass ask it for segments.
    fn tcp_touch(&mut self, id: ConnId) {
        self.tcp_reindex(id);
        if let Some(e) = self.tcp.conns.get_mut(&id) {
            if !e.queued {
                e.queued = true;
                self.tcp.work.push(id);
            }
        }
    }

    /// Every index against a scan of what it indexes (a test's oracle).
    #[doc(hidden)]
    pub fn tcp_check_indices(&self) -> Result<(), String> {
        let t = &self.tcp;
        // (written out again, not by `deadline_of`, so that an error there shows)
        let mut timers = BTreeSet::new();
        for (&id, e) in &t.conns {
            let mut first: Option<Instant> = None;
            if e.conn.state() != State::Closed {
                first = e.conn.next_deadline();
            }
            if let Some(since) = e.orphan_since {
                if !e.orphan_reset && first.is_none_or(|d| since + ORPHAN_LIFE < d) {
                    first = Some(since + ORPHAN_LIFE);
                }
            }
            if e.timer != first {
                return Err(alloc::format!(
                    "connection {id} is filed under {:?}, its deadline is {first:?}",
                    e.timer
                ));
            }
            timers.extend(first.map(|d| (d, id)));
        }
        if timers != t.timers {
            return Err(alloc::format!("timers {:?}, a scan {timers:?}", t.timers));
        }
        let orphans: BTreeSet<(Instant, ConnId)> = t
            .conns
            .iter()
            .filter_map(|(&id, e)| e.orphan_since.filter(|_| !e.orphan_reset).map(|d| (d, id)))
            .collect();
        if orphans != t.orphans {
            return Err(alloc::format!(
                "orphans {:?}, a scan {orphans:?}",
                t.orphans
            ));
        }
        let wait: BTreeSet<(Instant, Four)> =
            t.time_wait.iter().map(|(k, r)| (r.until, *k)).collect();
        if t.time_wait.iter().any(|(k, r)| *k != four(r.tuple)) {
            return Err(String::from("a TIME-WAIT record under another four-tuple"));
        }
        if wait != t.time_wait_timers {
            return Err(String::from("the TIME-WAIT timers"));
        }
        // the listeners' sets of the connections no accept has taken, against a scan
        for (&lid, l) in &t.listeners {
            let half: BTreeSet<ConnId> = t
                .conns
                .iter()
                .filter(|(_, e)| e.from == Some(lid) && !e.established)
                .map(|(&id, _)| id)
                .collect();
            if half != l.half_open {
                return Err(alloc::format!(
                    "listener {lid}: half-open {:?}, a scan {half:?}",
                    l.half_open
                ));
            }
            let queue: Vec<ConnId> = l.queue.values().copied().collect();
            let mut scan: Vec<ConnId> = t
                .conns
                .iter()
                .filter(|(_, e)| e.from == Some(lid) && e.established)
                .map(|(&id, _)| id)
                .collect();
            let mut sorted = queue.clone();
            sorted.sort_unstable();
            scan.sort_unstable();
            if sorted != scan
                || t.conns
                    .iter()
                    .any(|(id, e)| e.from == Some(lid) && e.in_queue != queue.contains(id))
            {
                return Err(alloc::format!(
                    "listener {lid}: queue {queue:?}, a scan {scan:?}"
                ));
            }
            let posted: BTreeSet<u32> = l.posted.values().map(|p| p.0).collect();
            let seqs: BTreeSet<u32> = l.posted_seq.keys().copied().collect();
            if posted != seqs || l.posted.len() != l.posted_seq.len() {
                return Err(alloc::format!(
                    "listener {lid}: the posted accepts' two maps"
                ));
            }
        }
        if t.conns
            .values()
            .any(|e| e.from.is_some_and(|l| !t.listeners.contains_key(&l)))
        {
            return Err(String::from(
                "a connection waits for a listener that is gone",
            ));
        }
        for (name, q, flag) in [
            ("work", &t.work, 0usize),
            ("arrived", &t.arrived, 1),
            ("wants", &t.wants, 2),
        ] {
            let flagged = t
                .conns
                .values()
                .filter(|e| [e.queued, e.arrived, e.want_queued][flag])
                .count();
            // (an id may be in the queue twice: one left by a connection that went, and its number given again)
            let held = q
                .items
                .iter()
                .filter(|id| {
                    t.conns
                        .get(id)
                        .is_some_and(|e| [e.queued, e.arrived, e.want_queued][flag])
                })
                .collect::<BTreeSet<_>>()
                .len();
            if flagged != held || flagged != q.flagged {
                return Err(alloc::format!(
                    "{name}: {flagged} marked, {held} in the queue, counted {}",
                    q.flagged
                ));
            }
        }
        let ports: BTreeMap<u16, ListenerId> =
            t.listeners.iter().map(|(&id, l)| (l.port, id)).collect();
        if ports != t.listen_ports {
            return Err(String::from("the listeners' ports"));
        }
        Ok(())
    }

    /// Put every connection in the queue (a test's oracle: a pass over all of them must send nothing the queue had not).
    #[doc(hidden)]
    pub fn tcp_queue_all(&mut self) {
        let live = self.tcp.conns.len();
        let _ = self.tcp.work.reserve(live);
        for (&id, e) in &mut self.tcp.conns {
            if !e.queued {
                e.queued = true;
                self.tcp.work.push(id);
            }
        }
    }

    pub fn tcp_info(&self, id: ConnId) -> Option<ConnInfo> {
        let e = self.tcp.conns.get(&id)?;
        Some(ConnInfo {
            state: e.conn.state(),
            tuple: e.conn.tuple,
            cwnd: e.conn.cwnd(),
            ssthresh: e.conn.ssthresh(),
            rto_ns: e.conn.rto().rto(),
            unacked: e.conn.unacked(),
            in_flight: nettcp::seq::dist(e.conn.snd_una(), e.conn.snd_nxt()),
            readable: e.conn.readable(),
            snd_wscale: e.conn.snd_wscale(),
            rcv_wscale: e.conn.rcv_wscale(),
            snd_buf: e.conn.snd_buf_size(),
            rcv_buf: e.conn.rcv_buf_size(),
        })
    }

    /// What the connection's buffers hold in memory (S, R and R's window-scale slack): what the owner charges for it.
    pub fn tcp_charged_bytes(&self, id: ConnId) -> usize {
        self.tcp
            .conns
            .get(&id)
            .map_or(0, |e| e.conn.charged_bytes())
    }

    /// The connections whose autotuned buffer wants rose since the last call, each once, with the sizes now wanted
    /// `(connection, send, receive)` (a size is the current one when that direction wants no more). A want that was not granted
    /// is reported again only after it rises further. The core grants nothing: the owner decides and answers with `tcp_grow`.
    pub fn take_tcp_buffer_wants(&mut self) -> Vec<(ConnId, usize, usize)> {
        let mut out = Vec::with_capacity(self.tcp.wants.flagged);
        while let Some(id) = self.tcp.wants.items.pop_front() {
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                if !e.want_queued {
                    continue;
                }
                e.want_queued = false;
                self.tcp.wants.flagged -= 1;
                if let Some((s, r)) = e.conn.buffer_want() {
                    e.want_seen = (s, r);
                    out.push((id, s, r));
                }
            }
        }
        out
    }

    /// What `tcp_grow(id, snd, rcv)` would add to `tcp_charged_bytes(id)`: the owner charges it before it grants (0 for a connection that is not
    /// here, or a size that is no bigger than the current one).
    pub fn tcp_grow_cost(&self, id: ConnId, snd: usize, rcv: usize) -> usize {
        self.tcp
            .conns
            .get(&id)
            .map_or(0, |e| e.conn.grow_cost(snd, rcv))
    }

    /// Apply a grant: the connection's buffers become `snd` and `rcv` bytes (never smaller, never above the connection's own
    /// maxima). The receive window may open at once.
    pub fn tcp_grow(&mut self, id: ConnId, snd: usize, rcv: usize) -> (usize, bool) {
        let mut added = (0, false);
        if let Some(e) = self.tcp.conns.get_mut(&id) {
            let (s0, r0) = (e.conn.snd_buf_size(), e.conn.rcv_buf_size());
            added = e.conn.grow(snd, rcv);
            let (s1, r1) = (e.conn.snd_buf_size(), e.conn.rcv_buf_size());
            self.counters.tcp_sndbuf_grown += u64::from(s1 > s0);
            self.counters.tcp_rcvbuf_grown += u64::from(r1 > r0);
            self.tcp_touch(id);
        }
        added
    }

    /// The owner would not grant a want (the pool is under pressure, or has no room): counted, and the connection is left as it is.
    pub fn tcp_note_grow_refused(&mut self) {
        self.counters.tcp_grow_refused += 1;
    }

    /// The sizes `id` wants now `(send, receive)`, when either is above the current one (what `take_tcp_buffer_wants` reported, asked again:
    /// the owner asks when a want it could not grant may be granted).
    pub fn tcp_buffer_want(&self, id: ConnId) -> Option<(usize, usize)> {
        self.tcp.conns.get(&id)?.conn.buffer_want()
    }

    /// Is a want waiting for `take_tcp_buffer_wants`? (The owner's pass has something to do.)
    pub fn tcp_has_wants(&self) -> bool {
        self.tcp.wants.flagged > 0
    }

    /// File `id` in the want queue if its autotuned want has risen above what was last reported.
    fn tcp_note_want(&mut self, id: ConnId) {
        let Some(e) = self.tcp.conns.get_mut(&id) else {
            return;
        };
        if e.want_queued {
            return;
        }
        if let Some((s, r)) = e.conn.buffer_want() {
            if s > e.want_seen.0 || r > e.want_seen.1 {
                e.want_queued = true;
                self.tcp.wants.push(id);
            }
        }
    }

    /// Is `(local, port, remote, rport)` taken: a connection, a listener on the port, or a TIME-WAIT record of exactly this four-tuple (what
    /// RFC 9293 reserves)? Three lookups, whatever is kept.
    fn tcp_port_in_use(&self, local: Ip, port: u16, remote: Ip, rport: u16) -> bool {
        let four = (local, port, remote, rport);
        self.tcp.by_tuple.contains_key(&four)
            || self.tcp.listen_ports.contains_key(&port)
            || self.tcp.time_wait.contains_key(&four)
    }

    // ------------------------------------------------------------------ the application side

    /// The next id for a connection or a listener: never one that is live (the counter wraps after 2^32 opens, and an old connection may
    /// still hold its number).
    fn tcp_alloc_id(&mut self) -> ConnId {
        loop {
            let id = self.tcp.next_id;
            self.tcp.next_id = id.wrapping_add(1).max(1);
            if !self.tcp.conns.contains_key(&id) && !self.tcp.listeners.contains_key(&id) {
                return id;
            }
        }
    }

    /// Room, before anything changes, for the rows a new connection puts in the tables of the stack (its entry, its four-tuple, its timer)
    /// and for it to be put in each of the three queues. `false`: the heap has none.
    fn tcp_room_for_conn(&mut self) -> bool {
        use core::mem::size_of;
        let t = &self.tcp;
        let rows = [
            (size_of::<ConnId>() + size_of::<Entry>(), t.conns.len()),
            (size_of::<Four>() + size_of::<ConnId>(), t.by_tuple.len()),
            (size_of::<(Instant, ConnId)>(), t.timers.len()),
        ];
        if !trees_room(t.room, &rows) {
            return false;
        }
        let live = t.conns.len() + 1;
        self.tcp.work.reserve(live)
            && self.tcp.arrived.reserve(live)
            && self.tcp.wants.reserve(live)
    }

    /// Open a listener on `port` (and `addr`, or any address) with the largest backlog and the default buffers (the host tests'). A port
    /// already listened on is `AddrInUse`.
    pub fn tcp_listen(&mut self, addr: Option<Ip>, port: u16) -> Result<ListenerId, ListenError> {
        self.tcp_listen_with(addr, port, SOMAXCONN, TcpConfig::default())
    }

    /// Open a listener that holds at most `backlog` connections (half-open and established) that no accept has taken (Linux's `listen`
    /// argument, clamped by the owner to `[1, SOMAXCONN]`; here at least 1), made with the buffers of `cfg`.
    pub fn tcp_listen_with(
        &mut self,
        addr: Option<Ip>,
        port: u16,
        backlog: usize,
        cfg: TcpConfig,
    ) -> Result<ListenerId, ListenError> {
        use core::mem::size_of;
        if self.tcp.listen_ports.contains_key(&port) {
            return Err(ListenError::AddrInUse);
        }
        if !trees_room(
            self.tcp.room,
            &[
                (
                    size_of::<ListenerId>() + size_of::<Listener>(),
                    self.tcp.listeners.len(),
                ),
                (
                    size_of::<u16>() + size_of::<ListenerId>(),
                    self.tcp.listen_ports.len(),
                ),
            ],
        ) {
            return Err(ListenError::NoMemory);
        }
        let id = self.tcp_alloc_id();
        self.tcp.listeners.insert(
            id,
            Listener {
                addr,
                port,
                backlog: backlog.max(1),
                cfg,
                posted: BTreeMap::new(),
                posted_seq: BTreeMap::new(),
                next_seq: 0,
                queue: BTreeMap::new(),
                next_qseq: 0,
                half_open: BTreeSet::new(),
                last_starved: None,
            },
        );
        self.tcp.listen_ports.insert(port, id);
        Ok(id)
    }

    /// Post one accept: the oldest connection waiting for one takes it at once, or the next to be established does. There is no count: the
    /// owner charges each, and a heap with no room for its rows refuses it (`NoMemory`).
    pub fn tcp_post_accept(
        &mut self,
        l: ListenerId,
        cookie: u32,
        cfg: TcpConfig,
    ) -> Result<(), AcceptError> {
        use core::mem::size_of;
        let room = self.tcp.room;
        let lst = self
            .tcp
            .listeners
            .get_mut(&l)
            .ok_or(AcceptError::NoSuchListener)?;
        if lst.posted_seq.contains_key(&cookie) {
            return Err(AcceptError::Duplicate);
        }
        if let Some((_, id)) = lst.queue.pop_first() {
            self.tcp_hand_over(l, cookie, &cfg, id, true);
            return Ok(());
        }
        if !trees_room(
            room,
            &[
                (
                    size_of::<u64>() + size_of::<(u32, TcpConfig)>(),
                    lst.posted.len(),
                ),
                (size_of::<u32>() + size_of::<u64>(), lst.posted_seq.len()),
            ],
        ) {
            return Err(AcceptError::NoMemory);
        }
        let seq = lst.next_seq;
        lst.next_seq += 1;
        lst.posted.insert(seq, (cookie, cfg));
        lst.posted_seq.insert(cookie, seq);
        Ok(())
    }

    /// An established connection of listener `l` goes to the accept `cookie`: the owner is told, and the accept's limits are the
    /// connection's (the sizes it asked for are wanted at once). `queued`: it waited in the queue, so a FIN that came meanwhile (held back
    /// until now) is reported after the accept.
    fn tcp_hand_over(
        &mut self,
        l: ListenerId,
        cookie: u32,
        cfg: &TcpConfig,
        id: ConnId,
        queued: bool,
    ) {
        let Some(e) = self.tcp.conns.get_mut(&id) else {
            return;
        };
        e.from = None;
        e.in_queue = false;
        e.conn.adopt(cfg);
        let tuple = e.conn.tuple;
        let fin = queued && e.conn.peer_closed();
        self.tcp.events.push(TcpEvent::Accepted {
            listener: l,
            cookie,
            conn: id,
            local: (tuple.local, tuple.lport),
            remote: (tuple.remote, tuple.rport),
        });
        if fin {
            self.tcp.events.push(TcpEvent::PeerFin { conn: id });
        }
        self.tcp_note_want(id);
        self.tcp_arrived(id);
        self.tcp_touch(id);
    }

    /// Close a listener: its posted accepts vanish, and the connections it holds that no accept has taken (half-open and in the queue) are
    /// reset, as Linux does; established ones an accept took are the owner's and stay. It reads its own connections and no other.
    pub fn tcp_close_listener(&mut self, l: ListenerId) {
        let Some(gone) = self.tcp.listeners.remove(&l) else {
            return;
        };
        self.tcp.listen_ports.remove(&gone.port);
        for id in gone.half_open.iter().chain(gone.queue.values()).copied() {
            self.tcp.visits += 1;
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                e.from = None;
                e.in_queue = false;
                e.conn.abort();
                // (the reset is sent by the next pass, which then removes the connection)
            }
            self.tcp_touch(id);
        }
    }

    /// An active open to `remote:rport`. The local port comes from the keyed hash of RFC 6056 unless `local_port` is given.
    pub fn tcp_connect(
        &mut self,
        remote: Ip,
        rport: u16,
        local_port: Option<u16>,
        cfg: TcpConfig,
        now: Instant,
    ) -> Result<ConnId, ConnectError> {
        let net = self.cfg.ok_or(ConnectError::NotConfigured)?;
        let local = if is_loopback(remote) || remote == net.addr {
            remote
        } else if net.on_link(remote) || net.gateway != [0; 4] {
            net.addr
        } else {
            return Err(ConnectError::NoRoute);
        };
        let lport = match local_port {
            Some(p) => {
                if self.tcp_port_in_use(local, p, remote, rport) {
                    return Err(ConnectError::AddrInUse);
                }
                p
            }
            None => {
                self.tcp.port_counter = self.tcp.port_counter.wrapping_add(1);
                let counter = self.tcp.port_counter;
                let (lo, hi) = EPHEMERAL;
                let key = self.tcp.secret;
                siphash::ephemeral_port(&key, local, remote, rport, lo, hi, counter, |p| {
                    self.tcp_port_in_use(local, p, remote, rport)
                })
                .ok_or(ConnectError::NoPorts)?
            }
        };
        let tuple = Tuple {
            local,
            lport,
            remote,
            rport,
        };
        let iss = siphash::isn(&self.tcp.secret, local, lport, remote, rport, now);
        if !self.tcp_room_for_conn() {
            self.counters.tcp_no_memory += 1;
            return Err(ConnectError::NoMemory);
        }
        let Some(mut conn) = Conn::try_connect(tuple, iss, cfg, now) else {
            self.counters.tcp_no_memory += 1;
            return Err(ConnectError::NoMemory);
        };
        conn.set_room(self.tcp.room);
        let id = self.tcp_alloc_id();
        self.tcp.by_tuple.insert((local, lport, remote, rport), id);
        self.tcp.conns.insert(id, entry(conn, None));
        self.tcp_touch(id);
        Ok(id)
    }

    /// Bytes the connection can take now.
    pub fn tcp_send_space(&self, id: ConnId) -> usize {
        self.tcp.conns.get(&id).map_or(0, |e| e.conn.send_space())
    }
    pub fn tcp_write(&mut self, id: ConnId, data: &[u8]) -> usize {
        let n = self
            .tcp
            .conns
            .get_mut(&id)
            .map_or(0, |e| e.conn.write(data));
        if n > 0 {
            self.tcp_touch(id);
        }
        n
    }
    pub fn tcp_readable(&self, id: ConnId) -> usize {
        self.tcp.conns.get(&id).map_or(0, |e| e.conn.readable())
    }
    /// The bytes `tcp_read` would return, without taking them (the adapter writes them into a socket that may take less).
    pub fn tcp_peek(&self, id: ConnId, out: &mut [u8]) -> usize {
        self.tcp.conns.get(&id).map_or(0, |e| e.conn.peek(out))
    }
    pub fn tcp_consume(&mut self, id: ConnId, n: usize) {
        if let Some(e) = self.tcp.conns.get_mut(&id) {
            e.conn.consume(n);
            // (a window update may be owed, and a connection that was only kept for these bytes may go)
            self.tcp_touch(id);
        }
    }
    pub fn tcp_read(&mut self, id: ConnId, out: &mut [u8]) -> usize {
        let n = self.tcp.conns.get_mut(&id).map_or(0, |e| e.conn.read(out));
        if n > 0 {
            self.tcp_touch(id);
        }
        n
    }
    /// The peer's FIN has arrived and everything before it has been read.
    pub fn tcp_eof(&self, id: ConnId) -> bool {
        self.tcp.conns.get(&id).is_some_and(|e| e.conn.eof())
    }
    pub fn tcp_shutdown_write(&mut self, id: ConnId) {
        if let Some(e) = self.tcp.conns.get_mut(&id) {
            e.conn.shutdown_write();
            self.tcp_touch(id);
        }
    }
    pub fn tcp_set_nodelay(&mut self, id: ConnId, on: bool) {
        if let Some(e) = self.tcp.conns.get_mut(&id) {
            e.conn.set_nodelay(on);
            self.tcp_touch(id);
        }
    }

    /// Withdraw a posted accept no connection has taken yet (its owner closed it). Returns whether it was still posted. Two lookups: it reads
    /// no connection.
    pub fn tcp_cancel_accept(&mut self, lid: ListenerId, cookie: u32) -> bool {
        let Some(l) = self.tcp.listeners.get_mut(&lid) else {
            return false;
        };
        let Some(seq) = l.posted_seq.remove(&cookie) else {
            return false;
        };
        l.posted.remove(&seq);
        true
    }

    /// Reset the connection now (the client's abort, or `SO_LINGER` zero).
    pub fn tcp_abort(&mut self, id: ConnId) {
        if let Some(e) = self.tcp.conns.get_mut(&id) {
            e.conn.abort();
            self.tcp_touch(id);
        }
    }

    /// The client's channel is gone. Unread data resets the connection; otherwise the connection finishes what it was sending
    /// as an orphan (at most 20 s, and at most `max_orphans` of them: the oldest is reset when a new one would be one too many).
    pub fn tcp_release(&mut self, id: ConnId, now: Instant) {
        let Some(e) = self.tcp.conns.get_mut(&id) else {
            return;
        };
        let draining = e.established
            && e.conn.readable() == 0
            && (e.conn.unacked() > 0
                || matches!(e.conn.state(), State::Established | State::CloseWait));
        if !draining {
            e.conn.abort();
            self.tcp_touch(id);
            return;
        }
        // (an orphan is a row in the set of orphans: with no heap room for it the connection is reset instead, a plain end)
        if e.orphan_since.is_none()
            && !tree_room(
                self.tcp.room,
                core::mem::size_of::<(Instant, ConnId)>(),
                self.tcp.orphans.len(),
            )
        {
            e.conn.abort();
            self.tcp_touch(id);
            return;
        }
        e.conn.shutdown_write();
        if let Some(t) = e.orphan_since.replace(now) {
            self.tcp.orphans.remove(&(t, id));
        }
        // (an orphan that has been reset is over: it stays out of the set)
        if !e.orphan_reset {
            self.tcp.orphans.insert((now, id));
        }
        self.tcp_touch(id);
        // too many orphans: reset the oldest live one. The set holds only live orphans, so it is the first row: no walk past reset ones.
        if self.tcp.orphans.len() > self.tcp.limits.max_orphans {
            if let Some(&(_, i)) = self.tcp.orphans.first() {
                self.tcp.orphan_visits += 1;
                self.tcp_reset_orphan(i);
            }
        }
    }

    /// Reset an orphan, once, and take it out of the set of live orphans (its row stays on the entry as `orphan_since`).
    fn tcp_reset_orphan(&mut self, id: ConnId) {
        let Some(e) = self.tcp.conns.get_mut(&id) else {
            return;
        };
        if e.orphan_reset {
            return;
        }
        e.orphan_reset = true;
        if let Some(t) = e.orphan_since {
            self.tcp.orphans.remove(&(t, id));
        }
        e.conn.abort();
        self.counters.tcp_orphan_reset += 1;
        self.tcp_touch(id);
    }

    fn tcp_remove(&mut self, id: ConnId) {
        if let Some(e) = self.tcp.conns.remove(&id) {
            // a passive connection no accept has taken leaves its listener's sets (a RST, the SYN-ACK timing out, a reset in the queue)
            if let Some(lid) = e.from {
                if let Some(l) = self.tcp.listeners.get_mut(&lid) {
                    l.half_open.remove(&id);
                    if e.in_queue {
                        l.queue.remove(&e.qseq);
                    }
                }
            }
            self.tcp.by_tuple.remove(&four(e.conn.tuple));
            if let Some(t) = e.timer {
                self.tcp.timers.remove(&(t, id));
            }
            if let Some(t) = e.orphan_since {
                self.tcp.orphans.remove(&(t, id));
            }
            // (a flagged connection's id stays in its queue until it is taken out: the count says it is no longer live)
            if e.queued {
                self.tcp.work.flagged -= 1;
            }
            if e.arrived {
                self.tcp.arrived.flagged -= 1;
            }
            if e.want_queued {
                self.tcp.wants.flagged -= 1;
            }
            self.tcp.events.push(TcpEvent::Released {
                conn: id,
                admitted: e.admitted,
            });
        }
    }

    // ------------------------------------------------------------------ segments arriving

    /// A TCP segment addressed to us (the IP checks have passed).
    pub(crate) fn rx_tcp_segment(
        &mut self,
        h: &ipv4::Header,
        payload: &[u8],
        now: Instant,
        adm: &mut dyn Admission,
    ) {
        let cfg = self.cfg;
        let for_us = cfg.is_some_and(|c| h.dst == c.addr) || is_loopback(h.dst);
        if !for_us {
            // broadcast and subnet-broadcast TCP is never answered (RFC 1122 4.2.3.10)
            self.counters.tcp_bad_header += 1;
            return;
        }
        match netwire::tcp::parse(payload, h.src, h.dst) {
            Ok(seg) => self.tcp_input(h.src, h.dst, &seg, now, adm),
            Err(netwire::WireError::BadChecksum) => self.counters.tcp_checksum += 1,
            Err(_) => self.counters.tcp_bad_header += 1,
        }
    }

    fn tcp_input(
        &mut self,
        src: Ip,
        dst: Ip,
        seg: &netwire::tcp::Tcp<'_>,
        now: Instant,
        adm: &mut dyn Admission,
    ) {
        use netwire::tcp::{ACK, RST, SYN};
        let key = (dst, seg.dst_port, src, seg.src_port);
        if let Some(&id) = self.tcp.by_tuple.get(&key) {
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                // the last ACK of a handshake gives a connection its buffers, which its listener's owner admits first (a refusal
                // leaves the connection in SYN-RECEIVED and the segment unheard: the peer's retransmission asks again)
                if e.conn.is_unbuffered() && e.conn.establishes_on(seg) {
                    let bytes = e.conn.provide_bytes();
                    let Some(lid) = e.from else {
                        return;
                    };
                    if !adm.admit(lid, bytes, Admit::Buffers) {
                        self.counters.tcp_listen_overflow += 1;
                        return;
                    }
                    if !e.conn.provide_buffers() {
                        adm.refund(lid, bytes);
                        self.counters.tcp_no_memory += 1;
                        return;
                    }
                    e.admitted += bytes;
                    self.tcp.events.push(TcpEvent::Admitted {
                        listener: lid,
                        conn: id,
                        bytes,
                    });
                }
                if let Some(e) = self.tcp.conns.get_mut(&id) {
                    e.conn.on_segment(seg, now, &mut self.tcp.challenge_limiter);
                }
                self.tcp_arrived(id);
            }
            self.tcp_collect(id, now);
            self.tcp_touch(id);
            return;
        }
        // a connection in TIME-WAIT: one lookup by the segment's four-tuple
        if let Some(rec_rcv) = self.tcp.time_wait.get(&key).map(|r| r.rcv_nxt) {
            let reuse = seg.has(SYN) && !seg.has(ACK) && nettcp::seq::gt(seg.seq, rec_rcv);
            if reuse {
                self.tcp_forget_time_wait(&key);
            } else {
                if seg.has(RST) {
                    // RFC 5961 (S9-SPEC 5.2): only a reset at exactly RCV.NXT is acted on; the record's window is empty
                    if seg.seq == rec_rcv {
                        self.tcp_forget_time_wait(&key);
                    }
                } else {
                    let mut kept = true;
                    let (t, snd, rcv) = {
                        let r = self.tcp.time_wait.get_mut(&key).expect("looked up above");
                        // a retransmitted FIN starts the wait again (RFC 9293 3.10.7.4, S9-SPEC 5.8)
                        if seg.has(netwire::tcp::FIN) {
                            let key = four(r.tuple);
                            self.tcp.time_wait_timers.remove(&(r.until, key));
                            r.until = now + nettcp::conn::TIME_WAIT;
                            // (the row goes back, which may need a node: with no room in the heap the record is not kept)
                            if tree_room(
                                self.tcp.room,
                                core::mem::size_of::<(Instant, Four)>(),
                                self.tcp.time_wait_timers.len(),
                            ) {
                                self.tcp.time_wait_timers.insert((r.until, key));
                            } else {
                                self.counters.tcp_no_memory += 1;
                                kept = false;
                            }
                        }
                        (r.tuple, r.snd_nxt, r.rcv_nxt)
                    };
                    if !kept {
                        self.tcp_forget_time_wait(&key);
                    }
                    // What takes sequence space (that FIN, a probe's byte) is answered. A pure ACK where one is expected is
                    // not: two records, after a close from both ends at once, would answer each other for ever. A SYN, and
                    // an ACK that is somewhere else, are answered a limited number of times (the challenge ACK).
                    let answer = if seg.has(SYN) || (seg.seg_len() == 0 && seg.seq != rcv) {
                        self.tcp.challenge_limiter.allow(now)
                    } else {
                        seg.seg_len() > 0
                    };
                    if answer {
                        self.tcp_send_raw(t.local, t.remote, t.lport, t.rport, snd, rcv, ACK, now);
                    }
                }
                return;
            }
        }
        // a SYN for a listener
        if seg.has(SYN) && !seg.has(ACK) && !seg.has(RST) {
            let lid = self
                .tcp
                .listen_ports
                .get(&seg.dst_port)
                .copied()
                .filter(|l| {
                    self.tcp
                        .listeners
                        .get(l)
                        .is_some_and(|l| l.addr.is_none_or(|a| a == dst))
                });
            if let Some(lid) = lid {
                self.tcp_syn(lid, src, dst, seg, now, adm);
                return;
            }
        }
        // no connection: the reset of RFC 9293 3.10.7.1, limited
        self.counters.tcp_no_connection += 1;
        if let Some((seq, ack, has_ack)) = nettcp::conn::reset_for(seg) {
            if self.tcp.rst_limiter.allow(now) {
                let flags = RST | if has_ack { ACK } else { 0 };
                self.counters.tcp_rst_sent += 1;
                self.tcp_send_raw(dst, src, seg.dst_port, seg.src_port, seq, ack, flags, now);
            } else {
                self.counters.tcp_rst_rate_limited += 1;
            }
        }
    }

    /// A SYN for listener `lid`: a connection in SYN-RECEIVED with no buffers, a half-open record the listener's owner admits, if the
    /// listener's backlog has room (Linux's request sock). Otherwise the SYN is dropped silently and counted, and the listener is told at
    /// most once a second; the peer's retransmission asks again.
    fn tcp_syn(
        &mut self,
        lid: ListenerId,
        src: Ip,
        dst: Ip,
        seg: &netwire::tcp::Tcp<'_>,
        now: Instant,
        adm: &mut dyn Admission,
    ) {
        use core::mem::size_of;
        let key = (dst, seg.dst_port, src, seg.src_port);
        let Some(l) = self.tcp.listeners.get(&lid) else {
            return;
        };
        let full = l.half_open.len() + l.queue.len() >= l.backlog;
        let cfg = l.cfg;
        let half_rows = (size_of::<ConnId>(), l.half_open.len());
        let starve = |this: &mut Self| {
            this.counters.tcp_listen_overflow += 1;
            if let Some(l) = this.tcp.listeners.get_mut(&lid) {
                if l.last_starved.is_none_or(|t| now.saturating_sub(t) >= SEC) {
                    l.last_starved = Some(now);
                    this.tcp
                        .events
                        .push(TcpEvent::AcceptStarved { listener: lid });
                }
            }
        };
        if full {
            return starve(self);
        }
        // the heap must have room for everything the record puts in the stack's tables, before the owner is asked or anything is made
        if !self.tcp_room_for_conn() || !trees_room(self.tcp.room, &[half_rows]) {
            self.counters.tcp_no_memory += 1;
            return;
        }
        let bytes = self.tcp.conn_bytes;
        if !adm.admit(lid, bytes, Admit::Record) {
            return starve(self);
        }
        let tuple = Tuple {
            local: dst,
            lport: seg.dst_port,
            remote: src,
            rport: seg.src_port,
        };
        let iss = siphash::isn(&self.tcp.secret, dst, seg.dst_port, src, seg.src_port, now);
        let made = Conn::try_accept_unbuffered(tuple, seg, iss, cfg, now);
        let Some(mut conn) = made else {
            adm.refund(lid, bytes);
            self.counters.tcp_no_memory += 1;
            return;
        };
        conn.set_room(self.tcp.room);
        let id = self.tcp_alloc_id();
        self.tcp
            .listeners
            .get_mut(&lid)
            .expect("looked up above")
            .half_open
            .insert(id);
        self.tcp.by_tuple.insert(key, id);
        let mut e = entry(conn, Some(lid));
        e.admitted = bytes;
        self.tcp.conns.insert(id, e);
        self.tcp_touch(id);
        self.tcp.events.push(TcpEvent::Admitted {
            listener: lid,
            conn: id,
            bytes,
        });
    }

    /// The soft error of RFC 5927's advice: an unreachable for a connection still in SYN-SENT is remembered and reported if
    /// the connect then times out. Never a reset.
    pub(crate) fn tcp_soft_error(&mut self, src_port: u16, dst: Ip, dst_port: u16) {
        let Some(c) = self.cfg else { return };
        for local in [c.addr, dst] {
            if let Some(&id) = self.tcp.by_tuple.get(&(local, src_port, dst, dst_port)) {
                if let Some(e) = self.tcp.conns.get_mut(&id) {
                    if e.conn.state() == State::SynSent {
                        e.soft_unreach = true;
                    }
                }
                return;
            }
        }
    }

    // ------------------------------------------------------------------ segments leaving

    #[allow(clippy::too_many_arguments)]
    fn tcp_send_raw(
        &mut self,
        src: Ip,
        dst: Ip,
        sport: u16,
        dport: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        now: Instant,
    ) {
        let h = netwire::tcp::Header {
            src_port: sport,
            dst_port: dport,
            seq,
            ack,
            flags,
            window: 0,
        };
        let mut b = [0u8; netwire::tcp::HEADER];
        if let Ok(n) = netwire::tcp::write(&mut b, src, dst, &h, &[], &[]) {
            self.tcp_emit(src, dst, b[..n].to_vec(), now);
        }
    }

    /// Wrap TCP bytes in IP and route them: to the loopback queue, or toward the next hop.
    fn tcp_emit(&mut self, src: Ip, dst: Ip, bytes: Vec<u8>, now: Instant) {
        let Some(c) = self.cfg else { return };
        if is_loopback(dst) || dst == c.addr {
            if self.tcp.loopback.len() >= LOOPBACK_QUEUE {
                self.counters.tcp_loopback_dropped += 1;
            } else if !self.frame_room(bytes.len()) {
                self.counters.frame_budget_drops += 1;
            } else {
                self.frame_bytes += bytes.len();
                self.tcp.loopback.push_back((src, dst, bytes));
            }
            return;
        }
        let next_hop = if c.on_link(dst) {
            dst
        } else if c.gateway != [0; 4] {
            c.gateway
        } else {
            self.counters.tcp_tx_no_route += 1;
            return;
        };
        let packet = self.ip_packet(src, dst, ipv4::PROTO_TCP, 64, &bytes);
        // (a refusal is a segment the peer's retransmission sends again)
        let _ = self.route(next_hop, packet, None, now);
    }

    /// Translate what a connection reported into events for the application, and free it if it is over.
    fn tcp_collect(&mut self, id: ConnId, now: Instant) {
        if let Some(e) = self.tcp.conns.get_mut(&id) {
            let notes = e.conn.take_notes();
            self.counters.tcp_wscale_on += notes.wscale_on;
            self.counters.tcp_wscale_clamped += notes.wscale_clamped;
            self.counters.tcp_ooo_pruned += notes.ooo_pruned;
            self.counters.tcp_ooo_dropped += notes.ooo_dropped;
        }
        if let Some(e) = self.tcp.conns.get(&id) {
            if e.closed_pending && e.conn.readable() == 0 {
                self.tcp.events.push(TcpEvent::Closed { conn: id });
                self.tcp_remove(id);
                return;
            }
        }
        self.tcp_note_want(id);
        let Some(e) = self.tcp.conns.get_mut(&id) else {
            return;
        };
        let evs = e.conn.take_events();
        let tuple = e.conn.tuple;
        let mut gone = false;
        for ev in evs {
            let Some(e) = self.tcp.conns.get_mut(&id) else {
                return;
            };
            match ev {
                CEvent::Connected => {
                    e.established = true;
                    let (local, remote) = ((tuple.local, tuple.lport), (tuple.remote, tuple.rport));
                    match e.from {
                        // a passive connection is established: the oldest posted accept takes it, or it waits in the queue (the
                        // queue has a place for it: `tcp_syn` made it)
                        Some(listener) => {
                            let Some(l) = self.tcp.listeners.get_mut(&listener) else {
                                continue;
                            };
                            l.half_open.remove(&id);
                            match l.posted.pop_first() {
                                Some((_, (cookie, cfg))) => {
                                    l.posted_seq.remove(&cookie);
                                    self.tcp_hand_over(listener, cookie, &cfg, id, false);
                                }
                                None => {
                                    // (a row of the queue may need a node, which the heap may refuse: the connection is reset then)
                                    if tree_room(
                                        self.tcp.room,
                                        core::mem::size_of::<(u64, ConnId)>(),
                                        l.queue.len(),
                                    ) {
                                        let q = l.next_qseq;
                                        l.next_qseq += 1;
                                        l.queue.insert(q, id);
                                        e.qseq = q;
                                        e.in_queue = true;
                                        self.tcp.events.push(TcpEvent::Queued { listener });
                                    } else {
                                        self.counters.tcp_no_memory += 1;
                                        e.conn.abort();
                                        if !e.queued {
                                            e.queued = true;
                                            self.tcp.work.push(id);
                                        }
                                    }
                                }
                            }
                        }
                        None => self.tcp.events.push(TcpEvent::Connected {
                            conn: id,
                            local,
                            remote,
                        }),
                    }
                }
                CEvent::PeerFin => {
                    // (a connection no accept has taken keeps its FIN for after the accept)
                    if e.orphan_since.is_none() && e.from.is_none() {
                        self.tcp.events.push(TcpEvent::PeerFin { conn: id });
                    }
                }
                CEvent::Reset(why) => {
                    let ev = if !e.established {
                        if e.from.is_some() {
                            None // a half-open passive connection timing out: the listener never knew it
                        } else {
                            Some(TcpEvent::ConnectFailed {
                                conn: id,
                                reason: match why {
                                    Reason::Refused | Reason::PeerReset => FailReason::Refused,
                                    Reason::TimedOut if e.soft_unreach => FailReason::Unreachable,
                                    Reason::TimedOut => FailReason::TimedOut,
                                    Reason::Aborted => FailReason::Refused,
                                },
                            })
                        }
                    } else if e.orphan_since.is_some() || e.from.is_some() {
                        None // (no owner: an orphan, or a connection waiting in a listener's queue)
                    } else {
                        Some(TcpEvent::Reset {
                            conn: id,
                            reason: match why {
                                Reason::PeerReset | Reason::Refused => ResetReason::PeerReset,
                                Reason::TimedOut => ResetReason::TimedOut,
                                Reason::Aborted => ResetReason::Aborted,
                            },
                        })
                    };
                    self.tcp.events.extend(ev);
                    gone = true;
                }
                CEvent::Closed => {
                    if e.orphan_since.is_none() && e.conn.readable() > 0 {
                        // the owner has not read everything yet: keep the entry until it has
                        e.closed_pending = true;
                    } else {
                        if e.orphan_since.is_none() {
                            self.tcp.events.push(TcpEvent::Closed { conn: id });
                        }
                        gone = true;
                    }
                }
            }
        }
        if gone {
            self.tcp_remove(id);
            return;
        }
        // TIME-WAIT keeps no buffers and no owner: a small record replaces the connection
        if let Some(e) = self.tcp.conns.get(&id) {
            if e.conn.state() == State::TimeWait
                && (e.orphan_since.is_some() || e.conn.readable() == 0)
            {
                let rec = TimeWaitRec {
                    tuple: e.conn.tuple,
                    snd_nxt: e.conn.snd_nxt(),
                    rcv_nxt: e.conn.rcv_nxt(),
                    until: now + nettcp::conn::TIME_WAIT,
                };
                let announce = e.orphan_since.is_none();
                // the ACK of the peer's FIN is still owed: send it now, the record answers any later retransmission
                let t = rec.tuple;
                self.tcp_send_raw(
                    t.local,
                    t.remote,
                    t.lport,
                    t.rport,
                    rec.snd_nxt,
                    rec.rcv_nxt,
                    netwire::tcp::ACK,
                    now,
                );
                if announce {
                    self.tcp.events.push(TcpEvent::Closed { conn: id });
                }
                // the port stays reserved through the record; the connection's own entry goes
                self.tcp_remove(id);
                // (a record is two rows; with no room for them the connection closes at once and keeps none)
                let room = trees_room(
                    self.tcp.room,
                    &[
                        (
                            core::mem::size_of::<Four>() + core::mem::size_of::<TimeWaitRec>(),
                            self.tcp.time_wait.len(),
                        ),
                        (
                            core::mem::size_of::<(Instant, Four)>(),
                            self.tcp.time_wait_timers.len(),
                        ),
                    ],
                );
                if !room {
                    self.counters.tcp_no_memory += 1;
                } else if self.tcp.time_wait.len() >= self.tcp.limits.max_tw {
                    // no room for a record: the connection closes at once and keeps none (Linux's "time wait bucket table overflow"); the
                    // oldest is not forgotten to make room, for it is still doing its work
                    self.counters.tcp_tw_overflow += 1;
                } else {
                    self.tcp.time_wait_timers.insert((rec.until, four(t)));
                    self.tcp.time_wait.insert(four(t), rec);
                }
            } else if e.conn.state() == State::Closed && !e.closed_pending {
                self.tcp_remove(id);
            }
        }
    }

    /// Timers, loopback delivery and segment output. Called from the core's `poll`.
    pub(crate) fn tcp_poll(&mut self, now: Instant, adm: &mut dyn Admission) -> Vec<Event> {
        let mut events = Vec::new();
        // datagrams we sent to ourselves
        let n = self.tcp.udp_loop.len();
        for _ in 0..n {
            let Some((src, dst, bytes)) = self.tcp.udp_loop.pop_front() else {
                break;
            };
            self.frame_bytes -= bytes.len();
            let h = ipv4::Header {
                tos: 0,
                id: 0,
                flags_frag: 0,
                ttl: 64,
                proto: ipv4::PROTO_UDP,
                src,
                dst,
            };
            let mut whole = vec![0u8; ipv4::HEADER + bytes.len()];
            if ipv4::write_header(&mut whole, &h, bytes.len()).is_ok() {
                whole[ipv4::HEADER..].copy_from_slice(&bytes);
                events.extend(self.rx_udp(self.mac, &h, &whole, ipv4::HEADER, now));
            }
        }
        // loopback packets queued before this call: deliver (anything they cause is queued for the next call)
        let n = self.tcp.loopback.len();
        for _ in 0..n {
            let Some((src, dst, bytes)) = self.tcp.loopback.pop_front() else {
                break;
            };
            self.frame_bytes -= bytes.len();
            match netwire::tcp::parse(&bytes, src, dst) {
                Ok(seg) => self.tcp_input(src, dst, &seg, now, adm),
                Err(netwire::WireError::BadChecksum) => self.counters.tcp_checksum += 1,
                Err(_) => self.counters.tcp_bad_header += 1,
            }
        }
        // (the loopback queues give their room back when they have been emptied)
        if self.tcp.loopback.is_empty() && self.tcp.loopback.capacity() > 64 {
            self.tcp.loopback = VecDeque::new();
        }
        if self.tcp.udp_loop.is_empty() && self.tcp.udp_loop.capacity() > 64 {
            self.tcp.udp_loop = VecDeque::new();
        }
        // TIME-WAIT expiry
        while let Some(&(t, key)) = self.tcp.time_wait_timers.first() {
            if t > now {
                break;
            }
            // (the timer's own row goes either way: a record that was forgotten earlier took its row, so this one is found)
            self.tcp.time_wait_timers.pop_first();
            self.tcp.time_wait.remove(&key);
        }
        // the connections whose timer is due (all taken first: one that sets a timer in the past waits for the next pass)
        let mut due = Vec::new();
        while let Some(&(t, id)) = self.tcp.timers.first() {
            if t > now {
                break;
            }
            self.tcp.timers.pop_first();
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                e.timer = None;
                due.push(id);
            }
        }
        for id in due {
            self.tcp.visits += 1;
            let Some(e) = self.tcp.conns.get_mut(&id) else {
                continue;
            };
            // an orphan out of time
            if !e.orphan_reset
                && e.orphan_since
                    .is_some_and(|t| now.saturating_sub(t) >= ORPHAN_LIFE)
            {
                self.tcp_reset_orphan(id);
            }
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                e.conn.on_timer(now);
            }
            self.tcp_touch(id);
        }
        // each connection that was touched, while there is room for what it sends: up to 8 segments; one with more to send goes to the back.
        // The room is looked for before a connection is taken: with none, the rest stay queued, in order, unvisited.
        let mut left = self.tcp.work.items.len();
        while left > 0 {
            if !self.tcp_room() {
                break;
            }
            left -= 1;
            let Some(id) = self.tcp.work.items.pop_front() else {
                break;
            };
            let Some(e) = self.tcp.conns.get_mut(&id) else {
                continue; // (gone since it was queued)
            };
            if !e.queued {
                continue; // (an id left behind by a connection that went and whose number was taken again)
            }
            e.queued = false;
            self.tcp.work.flagged -= 1;
            self.tcp.visits += 1;
            // an orphan holding data nobody will read
            if !e.orphan_reset && e.orphan_since.is_some() && e.conn.readable() > 0 {
                self.tcp_reset_orphan(id);
            }
            let mut more = true;
            for _ in 0..SEGMENTS_PER_CONN {
                if !self.tcp_room() {
                    self.counters.tx_queue_full += 1;
                    break;
                }
                let Some(e) = self.tcp.conns.get_mut(&id) else {
                    break;
                };
                let mut buf = [0u8; 1500];
                let Some(n) = e.conn.poll(now, &mut buf) else {
                    more = false;
                    break;
                };
                let t = e.conn.tuple;
                self.tcp_emit(t.local, t.remote, buf[..n].to_vec(), now);
            }
            self.tcp_collect(id, now);
            if more {
                self.tcp_touch(id);
            } else {
                self.tcp_reindex(id);
            }
        }
        events
    }

    /// Is there room for a connection to send a frame: the transmit queue and the loopback queue each have a place, and the frame budget
    /// has room for the largest thing a segment becomes (a frame, or a packet queued for a neighbour with its overhead)?
    fn tcp_room(&self) -> bool {
        self.outq.len() < TX_QUEUE_MAX
            && self.tcp.loopback.len() < LOOPBACK_QUEUE
            && self.frame_room(netwire::eth::FRAME_MAX.max(MTU + PENDING_OVERHEAD))
    }

    /// The bytes of the two loopback queues, by a scan (the frame counts' oracle).
    pub(crate) fn tcp_loopback_bytes(&self) -> usize {
        let sum = |q: &VecDeque<(Ip, Ip, Vec<u8>)>| q.iter().map(|e| e.2.len()).sum::<usize>();
        sum(&self.tcp.loopback) + sum(&self.tcp.udp_loop)
    }

    fn tcp_forget_time_wait(&mut self, key: &Four) {
        if let Some(r) = self.tcp.time_wait.remove(key) {
            self.tcp.time_wait_timers.remove(&(r.until, *key));
        }
    }

    /// The earliest TCP deadline (connection timers, TIME-WAIT, orphans), or `now` when something waits for a pass that can act on it:
    /// a loopback packet, or a queued connection while the transmit queue has room (with no room, the next pass is the one that finds some).
    pub(crate) fn tcp_next_deadline(&self) -> Option<Instant> {
        if !self.tcp.loopback.is_empty()
            || !self.tcp.udp_loop.is_empty()
            || (self.tcp.work.flagged > 0 && self.tcp_room())
        {
            return Some(0);
        }
        self.tcp_next_timer()
    }

    /// The first of the timers alone.
    pub(crate) fn tcp_next_timer(&self) -> Option<Instant> {
        [
            self.tcp.timers.first().map(|t| t.0),
            self.tcp.time_wait_timers.first().map(|t| t.0),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}
