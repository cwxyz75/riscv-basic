//! TCP inside the core (S9-SPEC 5.9, 5.11, 5.13, 7.1): the connection table, listeners with their accept queues, TIME-WAIT
//! records, orphans, the loopback queue, initial sequence numbers and ephemeral ports. Each connection is a `nettcp::Conn`;
//! this module is what dispatches segments to it, wraps its segments in IP and gives the application side (`netd`) a small
//! API: bytes in and out, time as an argument. It makes no kernel call and knows nothing about sockets.
//!
//! **A pass costs what has something to do** (T330), never the number of connections: the deadlines of the connections (and of the TIME-WAIT
//! records) are kept in order, so a pass looks at those that are due and the next deadline is the first; the connections a segment, the
//! application or a timer has touched since they last sent are in a queue, and only those are asked for segments; orphans are a set of their own.
//!
//! **Tables are `falloc`'s** (FA12): an operation that puts rows in several of them reserves in all of them first and then makes changes that
//! cannot fail. What a connection needs for its whole life (its timer and orphan rows, its places in the queues and the events it will report)
//! is reserved when it is made, so nothing that happens to it later, and no release, asks the heap.
use super::*;
use falloc::{FDeque, FVec};
use nettcp::conn::{Conn, Event as CEvent, RateLimit, Reason, State, Tuple};
use nettcp::siphash;

pub use nettcp::conn::Config as TcpConfig;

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

impl EventSink for Unlimited {
    fn event(&mut self, _: Event<'_>) {}
}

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

/// The most `Conn::charged_bytes` a connection made with `cfg` can have at the start: both buffers and the window-scale slack the receive
/// buffer carries when scaling is offered (an active open always has it; a passive one only when the peer's SYN offered scaling). The
/// owner of an active open charges this before it connects, and gives back what the connection does not hold.
pub fn tcp_charge_bound(cfg: &TcpConfig) -> usize {
    Conn::charge_bound(cfg)
}

/// The most events one connection reports over its life: the two `Admitted`, then `Queued`, `Accepted` or `Dequeued`, `Connected`, `PeerFin`,
/// one end (`ConnectFailed`, `Reset` or `Closed`) and `Released`. Room for them all is made when the connection is, so reporting one never
/// allocates and never drops it.
pub const EVENTS_PER_CONN: usize = 8;

/// What a TCP connection costs the heap apart from its buffers (`Conn::charged_bytes`): its entry and the rows of its indexes (the table,
/// the tuple index, the timers, the orphans, and its listener's half-open set and accept queue), its places in the four queues and the room
/// for its events (each queue may hold twice what was asked, as it grows by doubling), so that what the owner charges for a connection is
/// what the stack keeps for it. The owner adds its own state.
pub const fn tcp_record_bytes() -> usize {
    use core::mem::size_of;
    svc::fmap_entry_bytes(size_of::<(ConnId, Entry)>())
        + svc::fmap_entry_bytes(size_of::<(Four, ConnId)>())
        + 2 * svc::fmap_entry_bytes(size_of::<((Instant, ConnId), ())>())
        + svc::fmap_entry_bytes(size_of::<(ConnId, ())>())
        + svc::fmap_entry_bytes(size_of::<(u64, ConnId)>())
        + 2 * 4 * size_of::<ConnId>()
        + 2 * EVENTS_PER_CONN * size_of::<TcpEvent>()
}

/// What a listener costs the heap: its record and the rows that name it, and the first block of its two tables.
pub const fn listener_record_bytes() -> usize {
    use core::mem::size_of;
    svc::fmap_entry_bytes(size_of::<(ListenerId, Listener)>())
        + svc::fmap_entry_bytes(size_of::<(u16, ListenerId)>())
        + falloc::fmap::chunk_block_bytes(size_of::<(u64, ConnId)>())
        + falloc::fmap::chunk_block_bytes(size_of::<(ConnId, ())>())
}

/// Say what happened, in the room made with the connection ([`EVENTS_PER_CONN`]): finding none is a bug (a debug build stops at it).
fn report(events: &mut FDeque<TcpEvent>, e: TcpEvent) {
    let _ = events.push_back_reserved(e);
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
    /// A connection was established and waits in the listener's accept queue. Said once for each, so that a client that watches the listener
    /// hears of every arrival (an edge for each connection, as Linux's wake-up on each one added to the accept queue).
    Queued { listener: ListenerId },
    /// A connection left a listener's accept queue otherwise than by `tcp_accept` (the peer reset it while it waited): the owner looks at whether the queue
    /// is empty now (`AcceptBit::settle`).
    Dequeued { listener: ListenerId },
    /// A queued connection was taken off the head of the queue (`tcp_accept`): said for an adapter that watches events, as the call's own answer says it too.
    Accepted {
        listener: ListenerId,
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

/// What the owner does to the bit that says a connection waits on a listener's channel (SKT2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BitAction {
    /// Raise it. Done at **every** arrival, even with the bit already up, so that a watcher that wants each edge (EPOLLET) hears each one.
    Set,
    /// Lower it: the queue is empty. Done **before** the answer of the call that emptied it, so that no caller wakes for a connection that was taken.
    Clear,
}

/// The owner's record of the bit on one listener's channel: it is up exactly when the listener's accept queue is not empty. The owner feeds it the core's
/// events and the queue's length, and does what it says; `tests/tcp.rs` holds the rule over random runs.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct AcceptBit {
    up: bool,
}

impl AcceptBit {
    pub fn new() -> AcceptBit {
        AcceptBit::default()
    }

    /// Is the bit up (as far as the owner has done what this said)?
    pub fn is_up(&self) -> bool {
        self.up
    }

    /// A connection arrived in the queue (`TcpEvent::Queued`), or one was put back at its head: always `Set`.
    pub fn arrival(&mut self) -> BitAction {
        self.up = true;
        BitAction::Set
    }

    /// The queue holds `queued` connections now (after a take, a `Dequeued`, or before an answer): `Clear` if it is empty and the bit is up.
    pub fn settle(&mut self, queued: usize) -> Option<BitAction> {
        if queued == 0 && self.up {
            self.up = false;
            Some(BitAction::Clear)
        } else {
            None
        }
    }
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
    /// The established connections no accept has taken, oldest first.
    queue: FMap<u64, ConnId>,
    next_qseq: u64,
    /// The connections in SYN-RECEIVED.
    half_open: FSet<ConnId>,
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
    items: FDeque<ConnId>,
    /// How many live connections are in it (their flag is set).
    flagged: usize,
    /// Every connection left in it by the last pass waits for room in the neighbour queues' share (`Core::waits_for_share`): nothing put in
    /// since. Only the work queue's is read.
    parked: bool,
}

impl Marked {
    fn new() -> Marked {
        Marked {
            items: FDeque::new(),
            flagged: 0,
            parked: false,
        }
    }
    /// Room for every one of `live` connections not in the queue to be put in. `false`, and nothing changed, when the heap has none.
    fn reserve(&mut self, live: usize) -> bool {
        self.items
            .try_reserve(live.saturating_sub(self.flagged))
            .is_ok()
    }
    fn push(&mut self, id: ConnId) {
        let pushed = self.items.push_back_reserved(id);
        debug_assert!(pushed.is_ok(), "no room was made for a connection");
        self.flagged += 1;
        self.parked = false;
    }
}

struct TimeWaitRec {
    tuple: Tuple,
    snd_nxt: u32,
    rcv_nxt: u32,
    until: Instant,
    /// The connection's reply limit, which the record goes on with.
    replies: RateLimit,
}

pub struct Tcp {
    conns: FMap<ConnId, Entry>,
    by_tuple: FMap<Four, ConnId>,
    listeners: FMap<ListenerId, Listener>,
    /// The listener of a port.
    listen_ports: FMap<u16, ListenerId>,
    /// The TIME-WAIT records by their four-tuple: what a segment, a connect or a timer asks is one lookup.
    time_wait: FMap<Four, TimeWaitRec>,
    /// The TIME-WAIT records by the time they end.
    time_wait_timers: FSet<(Instant, Four)>,
    /// The connections by their deadline (`deadline_of`). Kept able to hold one row for every connection.
    timers: FSet<(Instant, ConnId)>,
    /// Connections that may have something to send or to report, in the order they were touched; each once.
    work: Marked,
    /// The live orphans, oldest first: one that has been reset leaves the set at once (it stays in the table until its reset is seen). Kept
    /// able to hold one row for every connection, so that a release never asks the heap.
    orphans: FSet<(Instant, ConnId)>,
    /// Connections whose autotuning want rose since `next_tcp_buffer_want`, each once.
    wants: Marked,
    /// The connections a segment has arrived for since `next_tcp_ready`, each once.
    arrived: Marked,
    /// The connections whose timer is due, while a pass runs them (empty between passes, with room for every connection).
    due: FVec<ConnId>,
    secret: [u8; 16],
    next_id: u32,
    rst_limiter: RateLimit,
    /// What has happened and the owner has not taken: room for [`EVENTS_PER_CONN`] of every live connection.
    events: FDeque<TcpEvent>,
    /// Segments to ourselves.
    pub(crate) loopback: Queue,
    /// UDP datagrams to ourselves, delivered on the next poll, never through the device.
    pub(crate) udp_loop: Queue,
    port_counter: u32,
    /// Per-connection visits made (timers run, segments polled): what the cost of a pass is counted in (T330).
    visits: u64,
    limits: TcpLimits,
    /// Orphan rows read to choose the one to reset (what the step-count test reads).
    orphan_visits: u64,
    /// What the owner charges for a passive connection's record (its half-open SYN: what `Admission::admit` is asked at the SYN).
    conn_bytes: usize,
}

impl Tcp {
    pub fn new() -> Tcp {
        Tcp {
            conns: FMap::new(),
            by_tuple: FMap::new(),
            listeners: FMap::new(),
            listen_ports: FMap::new(),
            time_wait: FMap::new(),
            time_wait_timers: FSet::new(),
            timers: FSet::new(),
            work: Marked::new(),
            orphans: FSet::new(),
            wants: Marked::new(),
            arrived: Marked::new(),
            due: FVec::new(),
            secret: [0; 16],
            next_id: 1,
            rst_limiter: RateLimit::new(AMOUNT_RST_PER_SEC),
            events: FDeque::new(),
            loopback: Queue::new(),
            udp_loop: Queue::new(),
            port_counter: 0,
            visits: 0,
            limits: TcpLimits::default(),
            orphan_visits: 0,
            conn_bytes: tcp_record_bytes(),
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

/// A connection taken from a listener's accept queue: its id, its local address and the peer's.
pub type Taken = (ConnId, (Ip, u16), (Ip, u16));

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
        self.tcp.orphans.iter().next().map(|&(_, id)| id)
    }
    /// The established connections of listener `l` that no accept has taken yet.
    pub fn tcp_queued(&self, l: ListenerId) -> usize {
        self.tcp.listeners.get(&l).map_or(0, |l| l.queue.len())
    }
    /// The connections of listener `l` in SYN-RECEIVED.
    pub fn tcp_half_open(&self, l: ListenerId) -> usize {
        self.tcp.listeners.get(&l).map_or(0, |l| l.half_open.len())
    }

    /// The next thing that happened to a connection, oldest first (`None`: nothing more).
    pub fn next_tcp_event(&mut self) -> Option<TcpEvent> {
        let e = self.tcp.events.pop_front();
        // (with no connection left the room made for their reports goes back)
        if self.tcp.conns.is_empty() {
            self.tcp.events.release_if_empty();
        }
        e
    }

    /// The next connection a segment has arrived for since it was last told: its bytes, room or end of stream may be new to the application.
    pub fn next_tcp_ready(&mut self) -> Option<ConnId> {
        while let Some(id) = self.tcp.arrived.items.pop_front() {
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                if e.arrived {
                    e.arrived = false;
                    self.tcp.arrived.flagged -= 1;
                    return Some(id);
                }
            }
        }
        None
    }

    /// Report `e`: the room was made with the connection ([`EVENTS_PER_CONN`]).
    fn tcp_report(&mut self, e: TcpEvent) {
        report(&mut self.tcp.events, e);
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

    /// File `id` under its deadline as it is now. Allocates nothing: the set holds a row for every connection.
    fn tcp_reindex(&mut self, id: ConnId) {
        let Some(e) = self.tcp.conns.get_mut(&id) else {
            return;
        };
        let d = deadline_of(e);
        if d != e.timer {
            if let Some(t) = e.timer {
                self.tcp.timers.remove(&(t, id));
            }
            if let Some(t) = d {
                self.tcp.timers.insert_reserved((t, id)).reserved();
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

    /// Put every connection in the queue (a test's oracle: a pass over all of them must send nothing the queue had not).
    #[doc(hidden)]
    #[cfg(any(test, feature = "oracle"))]
    pub fn tcp_queue_all(&mut self) {
        let live = self.tcp.conns.len();
        let _ = self.tcp.work.reserve(live);
        for (&id, e) in self.tcp.conns.iter_mut() {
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

    /// The next connection whose autotuned buffer wants rose since it was last told, with the sizes now wanted
    /// `(connection, send, receive)` (a size is the current one when that direction wants no more). A want that was not granted
    /// is reported again only after it rises further. The core grants nothing: the owner decides and answers with `tcp_grow`.
    pub fn next_tcp_buffer_want(&mut self) -> Option<(ConnId, usize, usize)> {
        while let Some(id) = self.tcp.wants.items.pop_front() {
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                if !e.want_queued {
                    continue;
                }
                e.want_queued = false;
                self.tcp.wants.flagged -= 1;
                if let Some((s, r)) = e.conn.buffer_want() {
                    e.want_seen = (s, r);
                    return Some((id, s, r));
                }
            }
        }
        None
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

    /// Is a want waiting for `next_tcp_buffer_want`? (The owner's pass has something to do.)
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

    /// Room, before anything changes, for everything a new connection puts in the tables of the stack for as long as it lives: its entry
    /// and its four-tuple, a timer row and an orphan row, a place in each of the queues and its events. `false`: the heap has none (what was
    /// made stays as room).
    fn tcp_room_for_conn(&mut self) -> bool {
        let live = self.tcp.conns.len() + 1;
        let t = &mut self.tcp;
        let due = live.saturating_sub(t.due.len());
        t.conns.reserve(1).is_ok()
            && t.by_tuple.reserve(1).is_ok()
            && t.timers.fit_for(live).is_ok()
            && t.orphans.fit_for(live).is_ok()
            && t.work.reserve(live)
            && t.arrived.reserve(live)
            && t.wants.reserve(live)
            && t.due.try_reserve(due).is_ok()
            && t.events.try_reserve(EVENTS_PER_CONN * live).is_ok()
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
        if self.tcp.listen_ports.contains_key(&port) {
            return Err(ListenError::AddrInUse);
        }
        if self.tcp.listeners.reserve(1).is_err() || self.tcp.listen_ports.reserve(1).is_err() {
            return Err(ListenError::NoMemory);
        }
        let id = self.tcp_alloc_id();
        self.tcp
            .listeners
            .insert_reserved(
                id,
                Listener {
                    addr,
                    port,
                    backlog: backlog.max(1),
                    cfg,
                    queue: FMap::new(),
                    next_qseq: 0,
                    half_open: FSet::new(),
                },
            )
            .reserved();
        self.tcp.listen_ports.insert_reserved(port, id).reserved();
        Ok(id)
    }

    /// The oldest connection waiting in listener `l`'s accept queue, without taking it (a step in the queue's map). `netd` looks, charges the caller, and
    /// only then takes it with `tcp_accept`: a charge that is refused leaves the queue as it was.
    pub fn tcp_queue_head(&self, l: ListenerId) -> Option<ConnId> {
        self.tcp
            .listeners
            .get(&l)?
            .queue
            .first_key_value()
            .map(|(_, &id)| id)
    }

    /// Take the oldest connection of listener `l`'s accept queue (`None`: none waits). The connection is the owner's now, with the limits of `cfg` (the sizes
    /// the caller asked for are wanted at once); a FIN that came while it waited (held back until now) is reported after the accept. Nothing waits for a
    /// connection: a call that finds none is answered so.
    pub fn tcp_accept(&mut self, l: ListenerId, cfg: &TcpConfig) -> Option<Taken> {
        let queue = &mut self.tcp.listeners.get_mut(&l)?.queue;
        let (&seq, &id) = queue.first_key_value()?;
        queue.remove(&seq);
        let e = self.tcp.conns.get_mut(&id)?;
        e.from = None;
        e.in_queue = false;
        e.conn.adopt(cfg);
        let tuple = e.conn.tuple;
        let fin = e.conn.peer_closed();
        let (local, remote) = ((tuple.local, tuple.lport), (tuple.remote, tuple.rport));
        self.tcp_report(TcpEvent::Accepted {
            listener: l,
            conn: id,
            local,
            remote,
        });
        if fin {
            self.tcp_report(TcpEvent::PeerFin { conn: id });
        }
        self.tcp_note_want(id);
        self.tcp_arrived(id);
        self.tcp_touch(id);
        Some((id, local, remote))
    }

    /// Close a listener: the connections it holds that no accept has taken (half-open and in the queue) are
    /// reset, as Linux does; established ones an accept took are the owner's and stay. It reads its own connections and no other.
    pub fn tcp_close_listener(&mut self, l: ListenerId) {
        let Some(gone) = self.tcp.listeners.remove(&l) else {
            return;
        };
        self.tcp.listen_ports.remove(&gone.port);
        for &id in gone.half_open.iter().chain(gone.queue.values()) {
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
        let Some(conn) = Conn::try_connect(tuple, iss, cfg, now) else {
            self.counters.tcp_no_memory += 1;
            return Err(ConnectError::NoMemory);
        };
        let id = self.tcp_alloc_id();
        self.tcp
            .by_tuple
            .insert_reserved((local, lport, remote, rport), id)
            .reserved();
        self.tcp
            .conns
            .insert_reserved(id, entry(conn, None))
            .reserved();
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
        // (a connection whose write side is shut already, its FIN acknowledged or not, still has the peer's FIN to wait for: the stack shuts the write side when the
        // client's socket closes, and the owner's channel closes after, so the release often finds FIN-WAIT-2 with nothing unacknowledged. Resetting it
        // would send the peer a RST that discards what it has not read, a connection it has not accepted yet included)
        let draining = e.established
            && e.conn.readable() == 0
            && (e.conn.unacked() > 0
                || matches!(
                    e.conn.state(),
                    State::Established
                        | State::CloseWait
                        | State::FinWait1
                        | State::FinWait2
                        | State::Closing
                        | State::LastAck
                ));
        if !draining {
            e.conn.abort();
            self.tcp_touch(id);
            return;
        }
        e.conn.shutdown_write();
        match e.orphan_since.replace(now) {
            Some(t) => {
                self.tcp.orphans.remove(&(t, id));
            }
            None => self.counters.tcp_orphans += 1,
        }
        // (an orphan that has been reset is over: it stays out of the set)
        if !e.orphan_reset {
            // (the set holds a row for every connection: no allocation)
            self.tcp.orphans.insert_reserved((now, id)).reserved();
        }
        self.tcp_touch(id);
        // too many orphans: reset the oldest live one. The set holds only live orphans, so it is the first row: no walk past reset ones.
        if self.tcp.orphans.len() > self.tcp.limits.max_orphans {
            if let Some((_, i)) = first(&self.tcp.orphans) {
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
                        report(&mut self.tcp.events, TcpEvent::Dequeued { listener: lid });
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
            // (the two sets hold room for the live connections, so that what the stack keeps goes down with them; lowering allocates nothing)
            let live = self.tcp.conns.len();
            self.tcp.timers.fit_for(live).reserved();
            self.tcp.orphans.fit_for(live).reserved();
            self.tcp_report(TcpEvent::Released {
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
        adm: &mut dyn Owner,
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
        adm: &mut dyn Owner,
    ) {
        use netwire::tcp::{ACK, RST, SYN};
        self.counters.tcp_segs_in += 1;
        let key = (dst, seg.dst_port, src, seg.src_port);
        if let Some(&id) = self.tcp.by_tuple.get(&key) {
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                // the last ACK of a handshake gives a connection its buffers, which its listener's owner admits first (a refusal
                // leaves the connection in SYN-RECEIVED and the segment unheard: the peer's retransmission asks again)
                // (the row the established connection takes in its listener's accept queue is made here, before anything: with no room the
                // segment is unheard and the connection stays in SYN-RECEIVED, as with no room for its buffers)
                if let Some(lid) = e
                    .from
                    .filter(|_| !e.established && e.conn.establishes_on(seg))
                {
                    if let Some(l) = self.tcp.listeners.get_mut(&lid) {
                        if l.queue.reserve(1).is_err() {
                            self.counters.tcp_no_memory += 1;
                            return;
                        }
                    }
                }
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
                    report(
                        &mut self.tcp.events,
                        TcpEvent::Admitted {
                            listener: lid,
                            conn: id,
                            bytes,
                        },
                    );
                }
                if let Some(e) = self.tcp.conns.get_mut(&id) {
                    let owed = e.conn.owes_rst_reply();
                    let limited = e.conn.stats.rst_limited;
                    e.conn.on_segment(seg, now);
                    // (a reset for a bad ACK is under the connection's own reply limit)
                    if !owed && e.conn.owes_rst_reply() {
                        self.counters.tcp_rst_sent += 1;
                    }
                    self.counters.tcp_rst_rate_limited += e.conn.stats.rst_limited - limited;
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
                        self.counters.tcp_reset_received += 1;
                        self.tcp_forget_time_wait(&key);
                    }
                } else {
                    let (t, snd, rcv, answer) = {
                        let r = self.tcp.time_wait.get_mut(&key).expect("looked up above");
                        // a retransmitted FIN starts the wait again (RFC 9293 3.10.7.4, S9-SPEC 5.8)
                        if seg.has(netwire::tcp::FIN) {
                            let key = four(r.tuple);
                            self.tcp.time_wait_timers.remove(&(r.until, key));
                            r.until = now + nettcp::conn::TIME_WAIT;
                            // (the set holds a row for every record: the one taken out leaves room)
                            self.tcp
                                .time_wait_timers
                                .insert_reserved((r.until, key))
                                .reserved();
                        }
                        // What takes sequence space (that FIN, a probe's byte) is answered. A pure ACK where one is expected is
                        // not: two records, after a close from both ends at once, would answer each other for ever. A SYN, and
                        // an ACK that is somewhere else, are answered a limited number of times (the challenge ACK), under the
                        // record's limit.
                        let answer = if seg.has(SYN) || (seg.seg_len() == 0 && seg.seq != r.rcv_nxt)
                        {
                            let allowed = r.replies.allow(now);
                            self.counters.tcp_challenge_ack += u64::from(allowed);
                            allowed
                        } else {
                            seg.seg_len() > 0
                        };
                        (r.tuple, r.snd_nxt, r.rcv_nxt, answer)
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
    /// listener's backlog has room (Linux's request sock). Otherwise the SYN is dropped silently and counted; the peer's retransmission asks again.
    fn tcp_syn(
        &mut self,
        lid: ListenerId,
        src: Ip,
        dst: Ip,
        seg: &netwire::tcp::Tcp<'_>,
        now: Instant,
        adm: &mut dyn Owner,
    ) {
        let key = (dst, seg.dst_port, src, seg.src_port);
        let Some(l) = self.tcp.listeners.get(&lid) else {
            return;
        };
        let full = l.half_open.len() + l.queue.len() >= l.backlog;
        let cfg = l.cfg;
        if full {
            self.counters.tcp_listen_overflow += 1;
            return;
        }
        // the heap must have room for everything the record puts in the stack's tables, before the owner is asked or anything is made
        let half = self
            .tcp
            .listeners
            .get_mut(&lid)
            .is_some_and(|l| l.half_open.reserve(1).is_ok());
        if !half || !self.tcp_room_for_conn() {
            self.counters.tcp_no_memory += 1;
            return;
        }
        let bytes = self.tcp.conn_bytes;
        if !adm.admit(lid, bytes, Admit::Record) {
            self.counters.tcp_listen_overflow += 1;
            return;
        }
        let tuple = Tuple {
            local: dst,
            lport: seg.dst_port,
            remote: src,
            rport: seg.src_port,
        };
        let iss = siphash::isn(&self.tcp.secret, dst, seg.dst_port, src, seg.src_port, now);
        let made = Conn::try_accept_unbuffered(tuple, seg, iss, cfg, now);
        let Some(conn) = made else {
            adm.refund(lid, bytes);
            self.counters.tcp_no_memory += 1;
            return;
        };
        let id = self.tcp_alloc_id();
        if let Some(l) = self.tcp.listeners.get_mut(&lid) {
            l.half_open.insert_reserved(id).reserved();
        }
        self.tcp.by_tuple.insert_reserved(key, id).reserved();
        let mut e = entry(conn, Some(lid));
        e.admitted = bytes;
        self.tcp.conns.insert_reserved(id, e).reserved();
        self.tcp_take_notes(id);
        self.tcp_touch(id);
        self.tcp_report(TcpEvent::Admitted {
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
            self.tcp_emit(src, dst, &b[..n], now);
        }
    }

    /// Wrap TCP bytes in IP in a frame slot and route it: to the loopback queue, or toward the next hop. One copy, of `bytes` into the slot.
    fn tcp_emit(&mut self, src: Ip, dst: Ip, bytes: &[u8], now: Instant) {
        let Some(c) = self.cfg else { return };
        // (every segment handed to IP, one a full queue or a missing route then drops included: those have counters of their own)
        self.counters.tcp_segs_out += 1;
        if is_loopback(dst) || dst == c.addr {
            if self.tcp.loopback.len() >= LOOPBACK_QUEUE {
                self.counters.tcp_loopback_dropped += 1;
                return;
            }
            match self.packet_slot(src, dst, ipv4::PROTO_TCP, bytes.len(), |b| {
                b.copy_from_slice(bytes)
            }) {
                Some(i) => self.slab.push_back(&mut self.tcp.loopback, i),
                None => self.counters.frame_budget_drops += 1,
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
        // (a refusal is a segment the peer's retransmission sends again)
        let _ = self.route(
            next_hop,
            src,
            dst,
            ipv4::PROTO_TCP,
            bytes.len(),
            |b| b.copy_from_slice(bytes),
            None,
            now,
        );
    }

    /// Add what connection `id` noted since it was last asked to the stack's counters.
    fn tcp_take_notes(&mut self, id: ConnId) {
        let Some(e) = self.tcp.conns.get_mut(&id) else {
            return;
        };
        let notes = e.conn.take_notes();
        let k = &mut self.counters;
        k.tcp_wscale_on += notes.wscale_on;
        k.tcp_wscale_clamped += notes.wscale_clamped;
        k.tcp_ooo_pruned += notes.ooo_pruned;
        k.tcp_ooo_dropped += notes.ooo_dropped;
        k.tcp_challenge_ack += notes.challenge_acks;
        k.tcp_retransmit_timeout += notes.retransmit_timeouts;
        k.tcp_fast_retransmit += notes.fast_retransmits;
        k.tcp_partial_ack += notes.partial_acks;
        k.tcp_persist_probe += notes.persist_probes;
        k.tcp_delayed_ack += notes.delayed_acks;
        k.tcp_reset_received += notes.rst_received;
        k.tcp_options_seen += notes.options_seen;
    }

    /// Translate what a connection reported into events for the application, and free it if it is over.
    fn tcp_collect(&mut self, id: ConnId, now: Instant) {
        self.tcp_take_notes(id);
        if let Some(e) = self.tcp.conns.get(&id) {
            // an abort's reset not yet taken: the connection stays until it is (the pass that takes it comes back here)
            if e.conn.owes_reset() {
                return;
            }
            if e.closed_pending && e.conn.readable() == 0 {
                self.tcp_report(TcpEvent::Closed { conn: id });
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
                        // a passive connection is established: it waits in the queue (it has a place: `tcp_syn` made it)
                        Some(listener) => {
                            let Some(l) = self.tcp.listeners.get_mut(&listener) else {
                                continue;
                            };
                            l.half_open.remove(&id);
                            // (the row was reserved before the segment was heard: `tcp_input`)
                            let q = l.next_qseq;
                            if l.queue.insert_reserved(q, id).is_ok() {
                                l.next_qseq += 1;
                                e.qseq = q;
                                e.in_queue = true;
                                report(&mut self.tcp.events, TcpEvent::Queued { listener });
                            } else {
                                self.counters.tcp_no_memory += 1;
                                e.conn.abort();
                                if !e.queued {
                                    e.queued = true;
                                    self.tcp.work.push(id);
                                }
                            }
                        }
                        None => report(
                            &mut self.tcp.events,
                            TcpEvent::Connected {
                                conn: id,
                                local,
                                remote,
                            },
                        ),
                    }
                }
                CEvent::PeerFin => {
                    // (a connection no accept has taken keeps its FIN for after the accept)
                    if e.orphan_since.is_none() && e.from.is_none() {
                        report(&mut self.tcp.events, TcpEvent::PeerFin { conn: id });
                    }
                }
                CEvent::Reset(why) => {
                    self.counters.tcp_timed_out += u64::from(why == Reason::TimedOut);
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
                    if let Some(ev) = ev {
                        report(&mut self.tcp.events, ev);
                    }
                    gone = true;
                }
                CEvent::Closed => {
                    if e.orphan_since.is_none() && e.conn.readable() > 0 {
                        // the owner has not read everything yet: keep the entry until it has
                        e.closed_pending = true;
                    } else {
                        if e.orphan_since.is_none() {
                            report(&mut self.tcp.events, TcpEvent::Closed { conn: id });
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
                    replies: e.conn.reply_limit(),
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
                    self.tcp_report(TcpEvent::Closed { conn: id });
                }
                // the port stays reserved through the record; the connection's own entry goes
                self.tcp_remove(id);
                if self.tcp.time_wait.len() >= self.tcp.limits.max_tw {
                    // no room for a record: the connection closes at once and keeps none (Linux's "time wait bucket table overflow"); the
                    // oldest is not forgotten to make room, for it is still doing its work
                    self.counters.tcp_tw_overflow += 1;
                } else {
                    // (a record is two rows; with no room for them the connection closes at once and keeps none)
                    self.tcp_forget_time_wait(&four(t));
                    let n = self.tcp.time_wait.len() + 1;
                    if self.tcp.time_wait.reserve(1).is_err()
                        || self.tcp.time_wait_timers.fit_for(n).is_err()
                    {
                        self.counters.tcp_no_memory += 1;
                    } else {
                        self.tcp
                            .time_wait_timers
                            .insert_reserved((rec.until, four(t)))
                            .reserved();
                        self.tcp.time_wait.insert_reserved(four(t), rec).reserved();
                    }
                }
            } else if e.conn.state() == State::Closed && !e.closed_pending {
                self.tcp_remove(id);
            }
        }
    }

    /// Timers, loopback delivery and segment output. Called from the core's `poll`.
    pub(crate) fn tcp_poll(&mut self, now: Instant, owner: &mut dyn Owner) {
        // (a loopback frame is copied to the stack and its slot freed before it is heard, which may queue more)
        let mut frame = [0u8; eth::FRAME_MAX];
        // datagrams we sent to ourselves
        let n = self.tcp.udp_loop.len();
        for _ in 0..n {
            let Some(i) = self.slab.pop_front(&mut self.tcp.udp_loop) else {
                break;
            };
            let (len, src, dst) = self.take_loop_frame(i, &mut frame);
            let h = ipv4::Header {
                tos: 0,
                id: 0,
                flags_frag: 0,
                ttl: 64,
                proto: ipv4::PROTO_UDP,
                src,
                dst,
            };
            self.rx_udp(self.mac, &h, &frame[ETH..len], ipv4::HEADER, now, owner);
        }
        // loopback packets queued before this call: deliver (anything they cause is queued for the next call)
        let n = self.tcp.loopback.len();
        for _ in 0..n {
            let Some(i) = self.slab.pop_front(&mut self.tcp.loopback) else {
                break;
            };
            let (len, src, dst) = self.take_loop_frame(i, &mut frame);
            match netwire::tcp::parse(&frame[L4..len], src, dst) {
                Ok(seg) => self.tcp_input(src, dst, &seg, now, owner),
                Err(netwire::WireError::BadChecksum) => self.counters.tcp_checksum += 1,
                Err(_) => self.counters.tcp_bad_header += 1,
            }
        }
        // TIME-WAIT expiry
        while let Some((t, key)) = first(&self.tcp.time_wait_timers) {
            if t > now {
                break;
            }
            // (the timer's own row goes either way: a record that was forgotten earlier took its row, so this one is found)
            self.tcp.time_wait_timers.remove(&(t, key));
            self.tcp.time_wait.remove(&key);
            let n = self.tcp.time_wait.len();
            self.tcp.time_wait_timers.fit_for(n).reserved();
        }
        // the connections whose timer is due (all taken first: one that sets a timer in the past waits for the next pass)
        while let Some((t, id)) = first(&self.tcp.timers) {
            if t > now {
                break;
            }
            self.tcp.timers.remove(&(t, id));
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                e.timer = None;
                // (room for every connection was made with them)
                self.tcp.due.try_push(id).reserved();
            }
        }
        for k in 0..self.tcp.due.len() {
            let Some(&id) = self.tcp.due.get(k) else {
                break;
            };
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
            self.tcp_take_notes(id);
            self.tcp_touch(id);
        }
        self.tcp.due.clear();
        // each connection that was touched, while there is room for what it sends: up to 8 segments; one with more to send goes to the back.
        // The room is looked for before a connection is taken: with none, the rest stay queued, in order, unvisited.
        // (one whose neighbour is unresolved while the neighbour queues' share is full is not polled: it goes to the back and waits)
        let mut left = self.tcp.work.items.len();
        let mut waiting = 0;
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
            let remote = e.conn.tuple.remote;
            // (a reset is not waited for: its connection goes now, and a reset there is no room for is dropped and counted)
            let mut waits = !e.conn.owes_reset() && self.waits_for_share(remote, now);
            if !waits {
                self.tcp.visits += 1;
            }
            let Some(e) = self.tcp.conns.get_mut(&id) else {
                continue;
            };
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
                // (the share may have filled with this connection's own segments)
                let full = self.waits_for_share(remote, now);
                let Some(e) = self.tcp.conns.get_mut(&id) else {
                    break;
                };
                waits = full && !e.conn.owes_reset();
                if waits {
                    break;
                }
                let mut buf = [0u8; 1500];
                let Some(n) = e.conn.poll(now, &mut buf) else {
                    more = false;
                    break;
                };
                let t = e.conn.tuple;
                self.tcp_emit(t.local, t.remote, &buf[..n], now);
            }
            self.tcp_collect(id, now);
            if more {
                self.tcp_touch(id);
                waiting += usize::from(waits && self.tcp.conns.contains_key(&id));
            } else {
                self.tcp_reindex(id);
            }
        }
        self.tcp.work.parked = waiting > 0 && waiting == self.tcp.work.flagged;
    }

    /// Would a segment to `dst` be refused for the neighbour queues' share (D38): its next hop unresolved, the share full, and its own queue not
    /// at its bound (one that is drops its oldest and takes the segment)? Such a connection is not asked for segments, so that none is sent into
    /// a drop.
    fn waits_for_share(&self, dst: Ip, now: Instant) -> bool {
        if !self.share_full() {
            return false;
        }
        let Some(c) = self.cfg else { return false };
        if is_loopback(dst) || dst == c.addr {
            return false;
        }
        let hop = if c.on_link(dst) { dst } else { c.gateway };
        hop != [0; 4]
            && !self.arp.get(&hop).is_some_and(|e| e.expires > now)
            && self
                .resolving
                .get(&hop)
                .is_none_or(|r| (r.queue.len() + 1) * FRAME_SLOT_BYTES <= UNRES_QLEN_BYTES)
    }

    /// Copy a loopback frame's bytes out and free its slot: its length and the two addresses.
    fn take_loop_frame(&mut self, i: u32, out: &mut [u8; eth::FRAME_MAX]) -> (usize, Ip, Ip) {
        let f = self.slab.frame(i);
        let len = f.len();
        out[..len].copy_from_slice(f);
        self.slab.release(i);
        let at = |o: usize| [out[o], out[o + 1], out[o + 2], out[o + 3]];
        (len, at(ETH + 12), at(ETH + 16))
    }

    /// Is there room for a connection to send a frame: the transmit queue and the loopback queue each have a place, and there is a free
    /// slot?
    fn tcp_room(&self) -> bool {
        self.outq.len() < TX_QUEUE_MAX
            && self.tcp.loopback.len() < LOOPBACK_QUEUE
            && self.slab.has_free()
    }

    fn tcp_forget_time_wait(&mut self, key: &Four) {
        if let Some(r) = self.tcp.time_wait.remove(key) {
            self.tcp.time_wait_timers.remove(&(r.until, *key));
            let n = self.tcp.time_wait.len();
            self.tcp.time_wait_timers.fit_for(n).reserved();
        }
    }

    /// The earliest TCP deadline (connection timers, TIME-WAIT, orphans), or `now` when something waits for a pass that can act on it:
    /// a loopback packet, or a queued connection while the transmit queue has room (with no room, the next pass is the one that finds some)
    /// and not every one waits for the neighbour queues' share.
    pub(crate) fn tcp_next_deadline(&self) -> Option<Instant> {
        if !self.tcp.loopback.is_empty()
            || !self.tcp.udp_loop.is_empty()
            || (self.tcp.work.flagged > 0
                && self.tcp_room()
                && !(self.tcp.work.parked && self.share_full()))
        {
            return Some(0);
        }
        self.tcp_next_timer()
    }

    /// The first of the timers alone.
    pub(crate) fn tcp_next_timer(&self) -> Option<Instant> {
        [
            self.tcp.timers.iter().next().map(|t| t.0),
            self.tcp.time_wait_timers.iter().next().map(|t| t.0),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

#[cfg(any(test, feature = "oracle"))]
impl Tcp {
    /// See `Core::tcp_check_indices`. Allocates nothing: each index is checked entry by entry, and its length against a count.
    pub(crate) fn check_indices(&self) -> Result<(), &'static str> {
        let (mut timers, mut orphans) = (0, 0);
        for (&id, e) in self.conns.iter() {
            // (written out again, not by `deadline_of`, so that an error there shows)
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
                return Err("a connection is filed under another deadline than its own");
            }
            if let Some(d) = first {
                timers += 1;
                if !self.timers.contains(&(d, id)) {
                    return Err("a connection's timer row is missing");
                }
            }
            if let Some(since) = e.orphan_since.filter(|_| !e.orphan_reset) {
                orphans += 1;
                if !self.orphans.contains(&(since, id)) {
                    return Err("an orphan's row is missing");
                }
            }
            if self.by_tuple.get(&four(e.conn.tuple)) != Some(&id) {
                return Err("a connection is not under its four-tuple");
            }
            if let Some(l) = e.from {
                let Some(l) = self.listeners.get(&l) else {
                    return Err("a connection waits for a listener that is gone");
                };
                if e.established != e.in_queue
                    || (e.established && l.queue.get(&e.qseq) != Some(&id))
                    || (!e.established && !l.half_open.contains(&id))
                {
                    return Err("a connection no accept took is not where its listener keeps it");
                }
            }
        }
        if timers != self.timers.len() {
            return Err("stale timer rows");
        }
        if orphans != self.orphans.len() {
            return Err("stale orphan rows");
        }
        if self.by_tuple.len() != self.conns.len() {
            return Err("stale four-tuples");
        }
        for (k, r) in self.time_wait.iter() {
            if *k != four(r.tuple) {
                return Err("a TIME-WAIT record under another four-tuple");
            }
            if !self.time_wait_timers.contains(&(r.until, *k)) {
                return Err("a TIME-WAIT record has no timer row");
            }
        }
        if self.time_wait_timers.len() != self.time_wait.len() {
            return Err("stale TIME-WAIT timers");
        }
        for (&lid, l) in self.listeners.iter() {
            let of = |established: bool| {
                self.conns
                    .values()
                    .filter(|e| e.from == Some(lid) && e.established == established)
                    .count()
            };
            if of(false) != l.half_open.len() || of(true) != l.queue.len() {
                return Err("a listener keeps a connection that is not its own");
            }
            if self.listen_ports.get(&l.port) != Some(&lid) {
                return Err("a listener is not under its port");
            }
        }
        if self.listen_ports.len() != self.listeners.len() {
            return Err("stale listening ports");
        }
        for (q, flag) in [(&self.work, 0usize), (&self.arrived, 1), (&self.wants, 2)] {
            let marked = |e: &Entry| [e.queued, e.arrived, e.want_queued][flag];
            let flagged = self.conns.values().filter(|e| marked(e)).count();
            // (an id may be in the queue twice: one left by a connection that went, and its number given again)
            let held = self
                .conns
                .iter()
                .filter(|(id, e)| marked(e) && q.items.iter().any(|x| x == *id))
                .count();
            if flagged != held || flagged != q.flagged {
                return Err("a queue of marked connections and their marks differ");
            }
        }
        Ok(())
    }
}
