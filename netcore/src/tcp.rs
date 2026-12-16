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
use nettcp::siphash;

pub use nettcp::conn::Config as TcpConfig;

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

/// Posted accepts one listener may hold (the largest backlog).
pub const MAX_POSTED_ACCEPTS: usize = 16;
pub const ORPHAN_LIFE: Instant = 20 * SEC;
pub const LOOPBACK_QUEUE: usize = 32;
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
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AcceptError {
    NoSuchListener,
    TooMany,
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
    /// SYNs are being dropped for want of posted accepts (at most one a second per listener).
    AcceptStarved { listener: ListenerId },
    /// A SYN took a posted accept: the connection exists (half-open) and its buffers are committed now.
    AcceptTaken {
        listener: ListenerId,
        cookie: u32,
        conn: ConnId,
        bytes: usize,
    },
    /// The connection left the table, whatever the reason and whether or not anybody was told (an orphan's end, a failed
    /// open, a TIME-WAIT conversion): exactly once per connection, last. The adapter releases what it charged for it.
    Released { conn: ConnId },
}

struct Entry {
    conn: Conn,
    /// The listener and cookie of the posted accept this connection took (a passive open).
    from: Option<(ListenerId, u32)>,
    established: bool,
    /// The owner's channel closed; the connection drains until this long after `Some(t)`.
    orphan_since: Option<Instant>,
    soft_unreach: bool,
    /// Both FINs are done but the owner has not read everything yet: the entry stays until it has.
    closed_pending: bool,
    /// The buffers of the posted accept this passive connection took, to put the accept back if it dies half-open.
    accept_cfg: Option<TcpConfig>,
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
}

/// The entry of a connection that has just been made.
fn entry(conn: Conn, from: Option<(ListenerId, u32)>, accept_cfg: Option<TcpConfig>) -> Entry {
    Entry {
        conn,
        from,
        established: false,
        orphan_since: None,
        soft_unreach: false,
        closed_pending: false,
        accept_cfg,
        timer: None,
        queued: false,
        orphan_reset: false,
        want_seen: (0, 0),
        want_queued: false,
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
    /// `(cookie, buffers, admitted)`: an accept the adapter has not admitted (its owner has no room for the buffers) is not
    /// taken by a SYN. `tcp_post_accept` admits by default.
    posted: VecDeque<(u32, TcpConfig, bool)>,
    last_starved: Option<Instant>,
}

/// `(local, local port, remote, remote port)`: a connection, or what remains of it.
type Four = (Ip, u16, Ip, u16);

fn four(t: Tuple) -> Four {
    (t.local, t.lport, t.remote, t.rport)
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
    work: VecDeque<ConnId>,
    /// The live orphans, oldest first: one that has been reset leaves the set at once (it stays in the table until its reset is seen).
    orphans: BTreeSet<(Instant, ConnId)>,
    /// Connections whose autotuning want rose since `take_tcp_buffer_wants`, each once.
    wants: BTreeSet<ConnId>,
    /// The connections a segment has arrived for since `take_tcp_ready`.
    arrived: BTreeSet<ConnId>,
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
    /// Bytes of buffers a SYN may still commit (the owner sets it; each connection a SYN makes takes what it charges).
    accept_room: u64,
    /// The half-open passive connections, `(listener, accept cookie, conn)`: from the SYN that took a posted accept to the connection's
    /// establishment or end. A listener close or an accept's cancellation reads its own range and no other connection.
    half_open: BTreeSet<(ListenerId, u32, ConnId)>,
    /// Rows of `half_open` read by a listener close or an accept's cancellation (a test's step count).
    half_open_visits: u64,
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
            work: VecDeque::new(),
            orphans: BTreeSet::new(),
            wants: BTreeSet::new(),
            arrived: BTreeSet::new(),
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
            accept_room: u64::MAX,
            half_open: BTreeSet::new(),
            half_open_visits: 0,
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
    /// The half-open rows read so far by listener closes and accept cancellations (a test's step count).
    #[doc(hidden)]
    pub fn tcp_half_open_visits(&self) -> u64 {
        self.tcp.half_open_visits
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
    /// How many bytes of buffers a SYN may commit before the owner says again (`u64::MAX`: no bound). A SYN that takes a posted accept
    /// is charged what its connection's buffers are (`Conn::charged_bytes`, the window-scale slack the peer's SYN made included); one that
    /// would not fit is dropped like one with no accept, and the accept stays posted. The owner, which charges each `AcceptTaken` the same
    /// bytes, sets the figure again from its pool when it has drained the events.
    pub fn tcp_set_accept_room(&mut self, bytes: u64) {
        self.tcp.accept_room = bytes;
    }
    pub fn tcp_posted_accepts(&self, l: ListenerId) -> usize {
        self.tcp.listeners.get(&l).map_or(0, |l| l.posted.len())
    }

    /// Everything that happened to connections since the last call.
    pub fn take_tcp_events(&mut self) -> Vec<TcpEvent> {
        core::mem::take(&mut self.tcp.events)
    }

    /// The connections a segment has arrived for since the last call: those whose bytes, room or end of stream may be new to the application.
    pub fn take_tcp_ready(&mut self) -> Vec<ConnId> {
        core::mem::take(&mut self.tcp.arrived).into_iter().collect()
    }

    /// File `id` under its deadline as it is now.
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
                self.tcp.timers.insert((t, id));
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
                self.tcp.work.push_back(id);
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
        let half: BTreeSet<(ListenerId, u32, ConnId)> = t
            .conns
            .iter()
            .filter(|(_, e)| !e.established)
            .filter_map(|(&id, e)| e.from.map(|(l, c)| (l, c, id)))
            .collect();
        if half != t.half_open {
            return Err(alloc::format!(
                "half-open {:?}, a scan {half:?}",
                t.half_open
            ));
        }
        let queued = t.conns.values().filter(|e| e.queued).count();
        let in_work = t
            .work
            .iter()
            .filter(|id| t.conns.get(id).is_some_and(|e| e.queued))
            .count();
        if queued != in_work {
            return Err(alloc::format!(
                "{queued} marked queued, {in_work} in the queue"
            ));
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
        for (&id, e) in &mut self.tcp.conns {
            if !e.queued {
                e.queued = true;
                self.tcp.work.push_back(id);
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
        let ids = core::mem::take(&mut self.tcp.wants);
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                e.want_queued = false;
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
        !self.tcp.wants.is_empty()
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
                self.tcp.wants.insert(id);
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

    /// Open a listener on `port` (and `addr`, or any address). A port already listened on is `AddrInUse`.
    pub fn tcp_listen(&mut self, addr: Option<Ip>, port: u16) -> Result<ListenerId, ListenError> {
        if self.tcp.listen_ports.contains_key(&port) {
            return Err(ListenError::AddrInUse);
        }
        let id = self.tcp.next_id;
        self.tcp.next_id += 1;
        self.tcp.listeners.insert(
            id,
            Listener {
                addr,
                port,
                posted: VecDeque::new(),
                last_starved: None,
            },
        );
        self.tcp.listen_ports.insert(port, id);
        Ok(id)
    }

    /// Post one accept: the next SYN for this listener takes it. A listener holds at most 16.
    pub fn tcp_post_accept(
        &mut self,
        l: ListenerId,
        cookie: u32,
        cfg: TcpConfig,
    ) -> Result<(), AcceptError> {
        let l = self
            .tcp
            .listeners
            .get_mut(&l)
            .ok_or(AcceptError::NoSuchListener)?;
        if l.posted.len() >= MAX_POSTED_ACCEPTS {
            return Err(AcceptError::TooMany);
        }
        l.posted.push_back((cookie, cfg, true));
        Ok(())
    }

    /// Close a listener: posted accepts vanish, half-open connections it took are dropped silently, established ones stay.
    pub fn tcp_close_listener(&mut self, l: ListenerId) {
        let Some(gone) = self.tcp.listeners.remove(&l) else {
            return;
        };
        self.tcp.listen_ports.remove(&gone.port);
        // (the half-open connections it took, from the index: no walk of every connection)
        let drop: Vec<ConnId> = self
            .tcp
            .half_open
            .range((l, 0, 0)..=(l, u32::MAX, u32::MAX))
            .map(|&(_, _, id)| id)
            .collect();
        self.tcp.half_open_visits += drop.len() as u64;
        for id in drop {
            self.tcp_remove(id);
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
        let Some(conn) = Conn::try_connect(tuple, iss, cfg, now) else {
            self.counters.tcp_no_memory += 1;
            return Err(ConnectError::NoMemory);
        };
        let id = self.tcp.next_id;
        self.tcp.next_id += 1;
        self.tcp.by_tuple.insert((local, lport, remote, rport), id);
        self.tcp.conns.insert(id, entry(conn, None, None));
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

    /// Admit or hold back a posted accept: a SYN takes only admitted ones (memory is committed when a SYN takes the accept, as
    /// in every stack, so the adapter says whether the owner could pay for it now).
    pub fn tcp_set_accept_ok(&mut self, l: ListenerId, cookie: u32, ok: bool) {
        if let Some(l) = self.tcp.listeners.get_mut(&l) {
            if let Some(p) = l.posted.iter_mut().find(|p| p.0 == cookie) {
                p.2 = ok;
            }
        }
    }

    /// Withdraw a posted accept that no SYN has taken yet (its owner closed it). Returns whether it was still posted.
    pub fn tcp_cancel_accept(&mut self, lid: ListenerId, cookie: u32) -> bool {
        let Some(l) = self.tcp.listeners.get_mut(&lid) else {
            return false;
        };
        let before = l.posted.len();
        l.posted.retain(|(c, _, _)| *c != cookie);
        let was_posted = l.posted.len() != before;
        // a SYN may already have taken it: drop that half-open connection too, without putting the accept back
        let taken: Vec<ConnId> = self
            .tcp
            .half_open
            .range((lid, cookie, 0)..=(lid, cookie, u32::MAX))
            .map(|&(_, _, i)| i)
            .collect();
        self.tcp.half_open_visits += taken.len() as u64;
        for id in &taken {
            self.tcp.half_open.remove(&(lid, cookie, *id));
            if let Some(e) = self.tcp.conns.get_mut(id) {
                e.from = None;
            }
            self.tcp_remove(*id);
        }
        was_posted || !taken.is_empty()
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
            // a passive connection that never became established (a RST, or the SYN-ACK timing out) frees its accept: put
            // it back, so a remote host cannot use up a listener's posted accepts with half-open connections (S9-SPEC 5.9)
            if !e.established {
                if let Some((lid, cookie)) = e.from {
                    self.tcp.half_open.remove(&(lid, cookie, id));
                }
                if let (Some((lid, cookie)), Some(cfg)) = (e.from, e.accept_cfg) {
                    if let Some(l) = self.tcp.listeners.get_mut(&lid) {
                        l.posted.push_front((cookie, cfg, true));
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
            self.tcp.arrived.remove(&id);
            self.tcp.wants.remove(&id);
            self.tcp.events.push(TcpEvent::Released { conn: id });
        }
    }

    // ------------------------------------------------------------------ segments arriving

    /// A TCP segment addressed to us (the IP checks have passed).
    pub(crate) fn rx_tcp_segment(&mut self, h: &ipv4::Header, payload: &[u8], now: Instant) {
        let cfg = self.cfg;
        let for_us = cfg.is_some_and(|c| h.dst == c.addr) || is_loopback(h.dst);
        if !for_us {
            // broadcast and subnet-broadcast TCP is never answered (RFC 1122 4.2.3.10)
            self.counters.tcp_bad_header += 1;
            return;
        }
        match netwire::tcp::parse(payload, h.src, h.dst) {
            Ok(seg) => self.tcp_input(h.src, h.dst, &seg, now),
            Err(netwire::WireError::BadChecksum) => self.counters.tcp_checksum += 1,
            Err(_) => self.counters.tcp_bad_header += 1,
        }
    }

    fn tcp_input(&mut self, src: Ip, dst: Ip, seg: &netwire::tcp::Tcp<'_>, now: Instant) {
        use netwire::tcp::{ACK, RST, SYN};
        let key = (dst, seg.dst_port, src, seg.src_port);
        if let Some(&id) = self.tcp.by_tuple.get(&key) {
            if let Some(e) = self.tcp.conns.get_mut(&id) {
                e.conn.on_segment(seg, now, &mut self.tcp.challenge_limiter);
                self.tcp.arrived.insert(id);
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
                    let (t, snd, rcv) = {
                        let r = self.tcp.time_wait.get_mut(&key).expect("looked up above");
                        // a retransmitted FIN starts the wait again (RFC 9293 3.10.7.4, S9-SPEC 5.8)
                        if seg.has(netwire::tcp::FIN) {
                            let key = four(r.tuple);
                            self.tcp.time_wait_timers.remove(&(r.until, key));
                            r.until = now + nettcp::conn::TIME_WAIT;
                            self.tcp.time_wait_timers.insert((r.until, key));
                        }
                        (r.tuple, r.snd_nxt, r.rcv_nxt)
                    };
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
                let taken = self.tcp.listeners.get_mut(&lid).and_then(|l| {
                    let i = l.posted.iter().position(|p| p.2)?;
                    l.posted.remove(i).map(|(c, cfg, _)| (c, cfg))
                });
                match taken {
                    None => {
                        self.counters.tcp_listen_overflow += 1;
                        let l = self.tcp.listeners.get_mut(&lid).unwrap();
                        if l.last_starved.is_none_or(|t| now.saturating_sub(t) >= SEC) {
                            l.last_starved = Some(now);
                            self.tcp
                                .events
                                .push(TcpEvent::AcceptStarved { listener: lid });
                        }
                    }
                    Some((cookie, cfg)) => {
                        let tuple = Tuple {
                            local: dst,
                            lport: seg.dst_port,
                            remote: src,
                            rport: seg.src_port,
                        };
                        let iss = siphash::isn(
                            &self.tcp.secret,
                            dst,
                            seg.dst_port,
                            src,
                            seg.src_port,
                            now,
                        );
                        // what the connection's buffers will hold (the slack the peer's SYN makes R carry included), worked out before
                        // anything is built: the owner charges this when it sees `AcceptTaken`, so the SYN takes it from the room the owner
                        // gave, or is dropped (and the accept stays) having allocated nothing
                        let bytes = Conn::accept_bytes(&cfg, seg);
                        let put_back = |this: &mut Self| {
                            if let Some(l) = this.tcp.listeners.get_mut(&lid) {
                                l.posted.push_front((cookie, cfg, true));
                            }
                        };
                        if bytes as u64 > self.tcp.accept_room {
                            put_back(self);
                            self.counters.tcp_listen_overflow += 1;
                            return;
                        }
                        let Some(conn) = Conn::try_accept(tuple, seg, iss, cfg, now) else {
                            // the heap has no room: the SYN is dropped, the peer's retransmission asks again
                            put_back(self);
                            self.counters.tcp_no_memory += 1;
                            return;
                        };
                        debug_assert_eq!(conn.charged_bytes(), bytes);
                        self.tcp.accept_room -= bytes as u64;
                        let id = self.tcp.next_id;
                        self.tcp.next_id += 1;
                        self.tcp.by_tuple.insert(key, id);
                        self.tcp.half_open.insert((lid, cookie, id));
                        self.tcp
                            .conns
                            .insert(id, entry(conn, Some((lid, cookie)), Some(cfg)));
                        self.tcp_touch(id);
                        self.tcp.events.push(TcpEvent::AcceptTaken {
                            listener: lid,
                            cookie,
                            conn: id,
                            bytes,
                        });
                    }
                }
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
            } else {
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
        self.route(next_hop, packet, None, now);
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
                    if let Some((l, c)) = e.from {
                        self.tcp.half_open.remove(&(l, c, id));
                    }
                    let (local, remote) = ((tuple.local, tuple.lport), (tuple.remote, tuple.rport));
                    match e.from {
                        Some((listener, cookie)) => self.tcp.events.push(TcpEvent::Accepted {
                            listener,
                            cookie,
                            conn: id,
                            local,
                            remote,
                        }),
                        None => self.tcp.events.push(TcpEvent::Connected {
                            conn: id,
                            local,
                            remote,
                        }),
                    }
                }
                CEvent::PeerFin => {
                    if e.orphan_since.is_none() {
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
                    } else if e.orphan_since.is_some() {
                        None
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
                if self.tcp.time_wait.len() >= self.tcp.limits.max_tw {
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
    pub(crate) fn tcp_poll(&mut self, now: Instant) -> Vec<Event> {
        let mut events = Vec::new();
        // datagrams we sent to ourselves
        let n = self.tcp.udp_loop.len();
        for _ in 0..n {
            let Some((src, dst, bytes)) = self.tcp.udp_loop.pop_front() else {
                break;
            };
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
            match netwire::tcp::parse(&bytes, src, dst) {
                Ok(seg) => self.tcp_input(src, dst, &seg, now),
                Err(netwire::WireError::BadChecksum) => self.counters.tcp_checksum += 1,
                Err(_) => self.counters.tcp_bad_header += 1,
            }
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
        // each connection that was touched: up to 8 segments while the transmit queue has room; one with more to send goes to the back
        for _ in 0..self.tcp.work.len() {
            let Some(id) = self.tcp.work.pop_front() else {
                break;
            };
            let Some(e) = self.tcp.conns.get_mut(&id) else {
                continue; // (gone since it was queued)
            };
            e.queued = false;
            self.tcp.visits += 1;
            // an orphan holding data nobody will read
            if !e.orphan_reset && e.orphan_since.is_some() && e.conn.readable() > 0 {
                self.tcp_reset_orphan(id);
            }
            let mut more = true;
            for _ in 0..SEGMENTS_PER_CONN {
                if self.outq.len() >= TX_QUEUE_MAX || self.tcp.loopback.len() >= LOOPBACK_QUEUE {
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
            || (!self.tcp.work.is_empty() && self.outq.len() < TX_QUEUE_MAX)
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
