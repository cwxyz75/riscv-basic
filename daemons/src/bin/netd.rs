//! `netd`: the network stack (S8, NET-SPEC 6 to 8). One thread, one port, built on the service runtime: it feeds received
//! frames to the pure `netcore`, serves clients over the native protocol (`proto::net`), and moves frames to and from the
//! driver through the shared rings. It never blocks on a client (a datagram for a slow endpoint is dropped and counted)
//! and never waits for the driver except on its own port with a deadline.
//!
//! **Driven by readiness** (T330, OD385). There is no poll and no round: a pass does what something has asked for. A stream is pumped
//! when it is in the ready queue, which its socket's bindings, the segments that arrive for it and its own timers put it into. The loop
//! sleeps until the first timer (the core's, the end of a drain) or an event. A write into a client's socket that is refused for room leaves the
//! stream waiting on the socket's WRITABLE (the kernel lowers it until the client's next read, NR14); one refused with nothing unread at the
//! client (its quota is spent elsewhere, so no read of this socket can help) resets the stream, reason 3 (NR15, NET15).
//!
//! Handles (startup message): `NetRing`, `NetRxPool` (read-only, no DMA right), `NetTxPool`, `NetCtl` (the driver's control
//! channel, whose user bit 0 is the doorbell both ways), `ServiceRegistry` (a
//! connection with `PUBLISH`, to publish `/svc/net`, `/svc/net-priv` and `/svc/net-config`) and `ServiceInit` (a channel
//! from `netsup`, which sends a fresh control channel whenever it restarts the driver).
#![no_std]
#![no_main]
// **Allocations** (FA13, OD422): a refusal of the heap is a status, never an abort. The tables are `falloc` types; what a release path or the data path
// needs (the ready queue, the drains, the free transmit slots, the piece buffer, the buffers replies and datagrams are built in) is reserved when the
// thing that will need it is made, or at start-up.

#[path = "../netblob.rs"]
mod netblob;
#[path = "../netshm.rs"]
mod netshm;

use falloc::{FBox, FMap, FSet, FVec, NoMemory, OrAbort, Reserved};
use netcore::{AcceptBit, BitAction};
use netcore::{
    Admission, Admit, Config, ConnId, Core as Net, Device, EpId, Event, EventSink, FailReason,
    ListenerId, ResetReason, TcpConfig, TcpEvent,
};
use netring::{
    ctl, msg, must_signal, stat, state, validate, Entry, Pool, Ring, RingId, Slot, FRAME_MAX,
    HDR_LEN, SLOTS, SLOT_SIZE,
};
use netshm::Shm;
use proto::net::{self as pn, Budget, Class, EpRequest, HeldSocks, Pressure, Request};
use proto::netledger::{self as ledger, Charge, Ledger};
use proto::startup::Role;
use rt::abi::signals;
use rt::abi::status::Status as Sys;
use rt::ring;
use rt::service::{self, Core, Req, Sent, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::{AccountId, Limits};

const RING_VA: u64 = 0x510_0000;
const RX_VA: u64 = 0x520_0000;
const TX_VA: u64 = 0x530_0000;
const BLOB_VA: u64 = 0x540_0000;
const PF_R: u64 = 1;
const PF_RW: u64 = 3;

/// Loop bounds (NET-SPEC 8.1): at most this many receive frames, client messages and transmit frames per iteration.
const N_RX: usize = 32;
const M_TX: usize = 32;
// the core's set-aside of frame slots counts the device's transmit ring (D38)
const _: () = assert!(netcore::TX_RING_FRAMES == SLOTS);

/// The largest reply that is built in the stack's own reply buffer: `GetArp` with a full neighbour table.
const REPLY_MAX: usize = pn::REPLY_HEADER + 4 + 16 * pn::limits::ARP_MAX;
/// The largest datagram, notice or echo reply to an endpoint's channel.
const EVENT_MAX: usize = pn::EP_EVENT_HEADER + pn::limits::UDP_MAX;
/// The counters of `GetStats`: the core's, the stack's own (11) and the ring's (7).
const STATS_MAX: usize = netcore::counters::Counters::COUNT + 11 + 7;
/// The exit code of a stack that cannot watch something only an event would tell it of.
const NO_WAKE: i32 = 7;
/// The most parked wants one pass grants (each is a copy of a ring).
const GRANTS_PER_PASS: usize = 16;
/// The exit code of a stack that cannot read the machine or its job's room, so cannot work out its memory budget (no stand-in figure).
const EXIT_NO_BUDGET: i32 = 9;

/// Keys of events that are not connections (top bit set, so they never collide with a connection's).
const KEY_DOORBELL: u64 = 1 << 63 | 1;
const KEY_DRIVER: u64 = 1 << 63 | 2;
/// The doorbell: user bit 0 of the control channel (what `netdrv` rings with `object_signal_peer`).
const DOORBELL: u32 = 1 << 24;

/// The doorbell's bits: 0 "a ring I consume became non-empty", 1 "state, generation or link changed" (NET-SPEC 5.5).
const DOORBELL_BITS: u32 = DOORBELL | 1 << 25;

/// Watch the driver's control channel (NET-SPEC 5.5 as amended 2026-12-20): **one EDGE binding hears the doorbell bits and the driver's death**
/// (nothing lowers the bits: every ring wakes the stack, even with a bit already up), and a level binding on READABLE for the control messages.
/// Both are made before the stack's flag is raised. A death is reported once; `poll_ctl` runs every pass and finds the closed channel.
fn watch_driver(port: u64, ctl: u64) -> bool {
    sys::port_bind_flags(
        port,
        ctl,
        DOORBELL_BITS | signals::PEER_CLOSED,
        KEY_DOORBELL,
        rt::abi::port_flags::EDGE,
    )
    .status
        == 0
        && sys::port_bind(port, ctl, signals::READABLE, KEY_DRIVER).status == 0
}
const KEY_SUP: u64 = 1 << 63 | 3;
/// Keys of a stream's socket bindings: bit 62 set, the stream's key above bit 1, which of the two in bit 0.
const KEY_SOCK: u64 = 1 << 62;
const SOCK_RD: u64 = 0;
const SOCK_WR: u64 = 1;
/// Ready streams served per pass and bytes moved per call (S9-SPEC 7.2: P = 32, 16 KiB).
const P_STREAMS: usize = 32;
const PIECE: usize = 16 * 1024;
/// How long (ticks) a stream whose owner has gone is still read into its connection.
const DRAIN_TICKS: u64 = 20_000;
/// The MSS we announce (MTU 1500 less 40).
const TCP_MSS: u16 = 1460;

/// What this stack's connections are.
enum Conn {
    /// A published name's listener: forwarded opens arrive here.
    Listener(Class),
    /// A client's service connection (its own account).
    Service { class: Class },
    /// An endpoint channel: a UDP or echo endpoint of the stack, owned by this connection, which charged `ENDPOINT_BYTES` to `account`.
    Endpoint {
        ep: EpId,
        dropped: u32,
        account: AccountId,
        /// The local port (for `Query`).
        port: u16,
    },
    /// A TCP stream's endpoint channel (S9): control and notices; the bytes travel on the socket it names.
    Stream(FBox<StreamState>),
    /// A TCP listener's endpoint channel: `Accept` calls arrive here, and the bit that says a connection waits (`pn::LISTENER_WAITING`) is set on the
    /// client's end of it. It charged `CONN_BYTES` to `account`.
    TcpListener {
        lid: ListenerId,
        account: AccountId,
        /// The bit on the client's end of the channel (the stack's record of it: up exactly while the accept queue is not empty).
        bit: AcceptBit,
        /// The local port (for `Query`).
        port: u16,
        /// The listener was ended by a holder's `shutdown(SHUT_RD)` (an `Abort` call on its channel, SC3): the port is free and the queued connections are reset; the bit stays up so
        /// that every holder's `Accept` is answered `BAD_REQUEST` (Linux's `EINVAL`) and a blocked one wakes. The channel closes with its last holder as any listener's does.
        shut: bool,
    },
}

/// What the stack may hold at once for its clients' replies, in held bytes: of one client's account, and of the pool.
const CLIENT_HELD_BYTES: u32 = 64 * 1024;
const POOL_HELD_BYTES: u32 = 256 * 1024;

/// What the stack keeps for a stream, in bytes charged to its account when it is made and given back exactly when it goes (NET7, NET13): its
/// state, the core's record of the connection and its index rows, netd's own rows of it (the tables below), a held socket's two index rows,
/// and its connection in the service runtime's table. The buffers are charged apart, at their current size. Rounded up to a multiple of 64.
const CONN_BYTES: u64 = {
    use core::mem::size_of;
    let own = svc::fmap_entry_bytes(size_of::<(ConnId, u64)>()) // streams
        + svc::fmap_entry_bytes(size_of::<(ConnId, Charge)>()) // charged
        + pn::fit_entry_bytes(size_of::<(ConnId, Draining)>()) // draining
        + pn::fit_entry_bytes(size_of::<(u64, ConnId)>()) // drain_keys
        + pn::fit_entry_bytes(size_of::<((u64, ConnId), ())>()) // drain_due
        + 2 * pn::fit_entry_bytes(size_of::<(u64, u64)>()) // ready, queued
        + pn::PARKED_BYTES_PER_CONN; // parked: asked for while the connection is queued on its listener too
    pn::round_charge(
        size_of::<StreamState>()
            + netcore::tcp_record_bytes()
            + pn::HELD_SOCK_BYTES
            + own
            + Core::<Conn>::conn_share_bytes(),
    ) as u64
};

// (a listener is charged the same: the core's record of it and its tables' first blocks are within it)
const _: () = assert!(netcore::listener_record_bytes() as u64 <= CONN_BYTES);

/// What a UDP or echo endpoint keeps: the core's record and its index row, netd's row of it, and its connection in the service runtime's
/// table. Rounded up to a multiple of 64.
const ENDPOINT_BYTES: u64 = pn::round_charge(
    netcore::endpoint_record_bytes()
        + svc::fmap_entry_bytes(core::mem::size_of::<(EpId, u64)>())
        + Core::<Conn>::conn_share_bytes(),
) as u64;

/// Where a stream is in its life.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Phase {
    /// Opened; no `Connect` yet.
    Fresh,
    /// `Connect` accepted, handshake in progress.
    Connecting,
    Established,
    /// Nothing more will happen on the socket (reset, failed, or finished and shut down).
    Over,
}

struct StreamState {
    /// The key of its connection (set when it is added).
    key: u64,
    phase: Phase,
    core: Option<ConnId>,
    sock: Option<u64>,
    account: AccountId,
    /// Its record's charge was given back already (an accept whose caller was gone): closing it refunds nothing.
    uncharged: bool,
    nodelay: bool,
    rd_bound: bool,
    rd_armed: bool,
    wr_bound: bool,
    wr_armed: bool,
    /// The configuration or link went away: report any reset as such.
    lost: bool,
    /// The peer's FIN has arrived (in order) and was reported.
    fin_seen: bool,
    /// The client shut its write side down and we told the core.
    client_eof: bool,
    sock_shut: bool,
    /// The two addresses of the connection, once it is established (`Query`).
    local: ([u8; 4], u16),
    remote: ([u8; 4], u16),
    /// The pending error, a status (0: none): why the connect failed or the connection was reset. `Query` takes it, once, for every holder of the
    /// socket (SKT1). It stays, with the rest of the record, in `Phase::Over` until the endpoint channel closes.
    error: i32,
    /// `SO_SNDBUF` and `SO_RCVBUF` as set (0: unset); a `Connect` that carries 0 uses them.
    snd_buf: u32,
    rcv_buf: u32,
    /// `SO_LINGER` with a zero time: the last holder's close aborts the connection (an RST) instead of draining it.
    linger_abort: bool,
    /// `WatchDrain` was asked and `bits::DRAINED` is not up yet.
    watch_drain: bool,
}

impl StreamState {
    fn new(account: AccountId) -> StreamState {
        StreamState {
            key: 0,
            phase: Phase::Fresh,
            core: None,
            sock: None,
            account,
            uncharged: false,
            nodelay: false,
            rd_bound: false,
            rd_armed: false,
            wr_bound: false,
            wr_armed: false,
            lost: false,
            fin_seen: false,
            client_eof: false,
            sock_shut: false,
            local: ([0; 4], 0),
            remote: ([0; 4], 0),
            error: 0,
            snd_buf: 0,
            rcv_buf: 0,
            linger_abort: false,
            watch_drain: false,
        }
    }
}

/// A stream whose channel closed while it was established: its socket is read into the connection until the client's end is gone
/// and empty.
struct Draining {
    /// The key its socket is still bound under.
    key: u64,
    sock: u64,
    since: u64,
}

/// The port key of a stream's socket binding.
fn sock_key(key: u64, which: u64) -> u64 {
    KEY_SOCK | (key << 1) | which
}

/// What the core's calls ask of their owner: what each event is for (the clients' endpoints), and, as their [`Admission`], what a listener's
/// owner answers the core at a SYN and at a handshake's last ACK (OD411): the bytes are charged to the listener's account
/// in the stream pool, a record whatever the pool's pressure (the SYN costs a record and no buffer), buffers only when the pool is not under
/// pressure and the heap has room for them, as a growth. Built over the fields it needs, so that the core can be called with it.
struct Gate<'a> {
    core: &'a mut Core<Conn>,
    listeners: &'a FMap<ListenerId, u64>,
    charged: &'a mut Ledger,
    parked: &'a mut pn::Parked,
    pressure: &'a mut Pressure,
    eps: &'a FMap<EpId, u64>,
    /// The buffer a message to an endpoint is built in (reserved at start-up).
    event: &'a mut FVec<u8>,
}

impl EventSink for Gate<'_> {
    fn event(&mut self, ev: Event<'_>) {
        match ev {
            Event::Deliver {
                ep,
                src,
                src_port,
                payload,
            } => self.deliver(ep, |out, d| {
                pn::encode_recv_into(out, d, src, src_port, payload)
            }),
            Event::EchoReply {
                ep,
                src,
                seq,
                ttl,
                payload,
            } => self.deliver(ep, |out, d| {
                pn::encode_echo_reply_into(out, d, src, seq, ttl, payload)
            }),
            // a port unreachable for a connected UDP endpoint: its error bit goes up on the client's end of its channel (a level; `Query` lowers it),
            // set again at each arrival so that a binding with EDGE hears every one
            // (the event is told as the core raises the error, with no request handled between: no bit is ever left with no error behind)
            Event::UdpError { ep } => {
                let ch = self.eps.get(&ep).and_then(|&key| self.core.channel_of(key));
                if let Some(ch) = ch {
                    let _ = sys::object_signal_peer(ch, 0, pn::udp_bits::ERROR);
                }
            }
            Event::Notice {
                ep,
                code,
                cookie,
                detail,
            } => {
                if let Some(&key) = self.eps.get(&ep) {
                    self.event.clear();
                    if pn::encode_notice_into(self.event, code, cookie, detail).is_ok() {
                        let _ = self.core.send_datagram(key, self.event);
                    }
                }
            }
        }
    }
}

impl Gate<'_> {
    /// One datagram to an endpoint's channel: if the client has no room it is dropped and counted, never waited for.
    fn deliver(
        &mut self,
        ep: EpId,
        encode: impl FnOnce(&mut FVec<u8>, u32) -> Result<(), NoMemory>,
    ) {
        let Some(&key) = self.eps.get(&ep) else {
            return;
        };
        let dropped = match self.core.conn(key) {
            Some(Conn::Endpoint { dropped, .. }) => *dropped,
            _ => return,
        };
        // (the message is built in the reserved buffer; one that could not be is a datagram dropped, counted as one the client had no room for)
        self.event.clear();
        let sent = match encode(self.event, dropped) {
            Ok(()) => self.core.send_datagram(key, self.event),
            Err(NoMemory) => Sent::Held,
        };
        match sent {
            Sent::Sent => {
                if let Some(Conn::Endpoint { dropped, .. }) = self.core.conn_mut(key) {
                    *dropped = 0;
                }
            }
            Sent::Held => {
                if let Some(Conn::Endpoint { dropped, .. }) = self.core.conn_mut(key) {
                    *dropped = dropped.saturating_add(1);
                }
            }
            Sent::Closed | Sent::Refused => {}
        }
    }
}

impl Admission for Gate<'_> {
    fn admit(&mut self, l: ListenerId, bytes: usize, what: Admit) -> bool {
        let Some(&key) = self.listeners.get(&l) else {
            return false;
        };
        let Some(Conn::TcpListener { account, .. }) = self.core.conn(key) else {
            return false;
        };
        let account = *account;
        // (room for the connection's buffer want first: the core says a want once, so it must not be lost for memory later)
        if self.parked.fit(self.charged.rows_after_next()).is_err() {
            return false;
        }
        // (the ledger keeps room for the row first: the `Admitted` event records it without allocating)
        self.charged.admit(
            self.core.accounts(),
            self.pressure,
            account,
            bytes as u64,
            what == Admit::Buffers,
        )
    }

    fn refund(&mut self, l: ListenerId, bytes: usize) {
        let Some(&key) = self.listeners.get(&l) else {
            return;
        };
        if let Some(Conn::TcpListener { account, .. }) = self.core.conn(key) {
            let account = *account;
            self.charged
                .refund(self.core.accounts(), self.pressure, account, bytes as u64);
        }
    }
}

/// What an open or an accept reserves passes here. It returns the reservation's answer, except in the negative control of FA13
/// (`fault-netd-abort-on-refusal`), where a refusal ends the stack as an infallible allocation would, and the out-of-memory test must catch it.
fn reservation<T>(r: Result<T, NoMemory>) -> Result<T, NoMemory> {
    #[cfg(feature = "fault-netd-abort-on-refusal")]
    let r = Ok::<T, NoMemory>(r.or_abort("fault-netd-abort-on-refusal"));
    r
}

/// The core's calls take netd as their owner: the events, and the gate of a listener at a SYN or a handshake's last ACK.
macro_rules! gate {
    ($d:expr) => {
        Gate {
            core: &mut $d.core,
            listeners: &$d.listeners,
            charged: &mut $d.charged,
            parked: &mut $d.parked,
            pressure: &mut $d.pressure,
            eps: &$d.eps,
            event: &mut $d.event,
        }
    };
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Link {
    Detached,
    Attached(u64),
}

struct Netd {
    core: Core<Conn>,
    net: Net,
    shm: Shm,
    /// The driver's control channel: its user bit 0 is the doorbell both ways (NET-SPEC 5.5, OD397).
    ctl: Option<u64>,
    link: Link,
    last_generation: u64,
    rx: Pool,
    tx: Pool,
    tx_free: FreeSlots,
    eps: FMap<EpId, u64>,
    /// Core connection id to the stream's key; listener id to its channel's key.
    streams: FMap<ConnId, u64>,
    listeners: FMap<ListenerId, u64>,
    /// The stream channels there are (a closed one counts until `closed` has run): each may still move into a drain or be queued, so the
    /// drain tables and the ready queue keep room for this many and the drains there are (`room_for_stream`).
    stream_conns: usize,
    /// The sockets the stack holds (a socket may serve one connection only: S9-SPEC 8.3), indexed.
    held: HeldSocks,
    /// What each live core connection holds against its account (given back when the connection leaves the table).
    charged: Ledger,
    /// The memory the stack's streams may use (read once at start), and whether the pool is under pressure.
    budget: Budget,
    pressure: Pressure,
    /// Connections whose want of more buffer was not granted (pressure, or no room), cheapest first (a big want can wait while cheaper ones keep coming, never the other way round): asked again when the pool has room.
    parked: pn::Parked,
    /// The heap refused a ring since a connection last went: wants wait for memory to come back.
    heap_refused: bool,
    /// The largest receive buffer any connection has had.
    rcv_largest: u64,
    /// Streams whose channel closed while established: the socket is kept and read into the connection until the client's
    /// end is gone and empty (then the connection is released as an orphan), at most `DRAIN_TICKS`.
    draining: FMap<ConnId, Draining>,
    /// A draining stream's key to its connection, and the drains by the tick they are given up at.
    drain_keys: FMap<u64, ConnId>,
    drain_due: FSet<(u64, ConnId)>,
    /// The streams (by key) that may have bytes to move, in the order they became ready, each once: by the number each was queued under, and each
    /// queued key's number. A stream that ends leaves the queue, so it holds at most the streams and the drains there are.
    ready: FMap<u64, u64>,
    queued: FMap<u64, u64>,
    ready_seq: u64,
    /// Where bytes are on their way between a socket and the core.
    piece: FVec<u8>,
    /// Buffers reserved at start-up: replies, a message to an endpoint, and the ARP rows of one answer.
    reply_buf: FVec<u8>,
    event: FVec<u8>,
    arp_rows: FVec<pn::ArpRow>,
    more: bool,
    /// The counters of `proto::net::netd_stat`.
    wakes: u64,
    timer_wakes: u64,
    /// Writes into a client's socket refused with SHOULD_WAIT or taken in part, so that the stream waits for the client's read (`client_write_wait`), and refused for quota or memory with nothing unread
    /// there (`client_quota_wait`: the stream is reset).
    client_write_wait: u64,
    client_quota_wait: u64,
    conn_work: u64,
    blob: Option<netblob::Blob>,
    /// Negative controls (`FAULT=` in the environment): never signal the driver; crash on a marked datagram.
    fault_no_doorbell: bool,
    fault_crash: bool,
    /// The negative control of SKT1's order rule (`FAULT=late-fin`): the bit FIN is raised only after the socket is shut, with a gap a reader can win.
    fault_late_fin: bool,
    /// Negative controls of SKT2 (`FAULT=refuse-accept`, `FAULT=caller-gone`), each for the first `Accept` only: the first is charged more than any pool holds, so the ledger
    /// refuses it for real; the answer to the first is taken to have found its caller gone, so the put-back runs for real.
    fault_refuse_accept: bool,
    fault_caller_gone: bool,
}

/// Tell the client the peer's FIN (the bit), then end its byte stream (the shutdown): in that order, so that a reader that sees the end sees the bit
/// (the kernel's order rule, S9-SPEC 8.5). `late` is the negative control (`FAULT=late-fin`): the order reversed, with a gap, which the tests must catch.
fn fin_then_shutdown(sock: u64, late: bool) {
    if late {
        sys::socket_shutdown(sock, abi::socket_shutdown_how::WRITE);
        // (the gap is the test's to end: only its user bit on this end (set when it has seen the end with no FIN in the word that showed it) or the client's PEER_CLOSED ends the wait;
        // nothing else does, and the stack serves nothing else meanwhile: a control that is for one test)
        let _ = sys::object_wait(sock, (1 << 24) | signals::PEER_CLOSED, u64::MAX);
        let _ = sys::object_signal_peer(sock, 0, pn::bits::FIN);
    } else {
        let _ = sys::object_signal_peer(sock, 0, pn::bits::FIN);
        sys::socket_shutdown(sock, abi::socket_shutdown_how::WRITE);
    }
}

fn now_ns() -> u64 {
    sys::clock_ns()
}

fn rx_byte(off: usize) -> u8 {
    // SAFETY: RX_VA maps the receive pool read-only for the life of the process; callers pass offsets inside it.
    unsafe { core::ptr::read_volatile((RX_VA as usize + off) as *const u8) }
}

fn tx_write(off: usize, b: u8) {
    // SAFETY: TX_VA maps the transmit pool read-write; callers pass offsets inside it.
    unsafe { core::ptr::write_volatile((TX_VA as usize + off) as *mut u8, b) }
}

/// The free transmit slots (a stack of them).
struct FreeSlots {
    slots: [u32; SLOTS],
    n: usize,
}

impl FreeSlots {
    const fn new() -> FreeSlots {
        FreeSlots {
            slots: [0; SLOTS],
            n: 0,
        }
    }

    /// Every slot free, the lowest on top.
    fn all() -> FreeSlots {
        let mut f = FreeSlots::new();
        for s in (0..SLOTS as u32).rev() {
            f.push(s);
        }
        f
    }

    fn last(&self) -> Option<u32> {
        self.n.checked_sub(1).map(|i| self.slots[i])
    }

    fn pop(&mut self) {
        self.n = self.n.saturating_sub(1);
    }

    /// (a slot is free once: the pool's `mv` refused a second completion before this is called)
    fn push(&mut self, slot: u32) {
        if let Some(x) = self.slots.get_mut(self.n) {
            *x = slot;
            self.n += 1;
        }
    }
}

/// The transmit side of the device, as the core sees it.
struct TxDev<'a> {
    shm: Shm,
    free: &'a mut FreeSlots,
    view: &'a mut Pool,
    published: bool,
}

impl Device for TxDev<'_> {
    fn tx(&mut self, frame: &[u8]) -> bool {
        let Some(slot) = self.free.last() else {
            self.shm.count(stat::TX_DROPPED_NO_SLOT);
            return false;
        };
        let ring = Ring::new(&self.shm, RingId::TxReady);
        let base = slot as usize * SLOT_SIZE;
        for i in 0..HDR_LEN {
            tx_write(base + i, 0); // the virtio-net header is all zero: no device features beyond the base were negotiated
        }
        for (i, b) in frame.iter().enumerate() {
            tx_write(base + HDR_LEN + i, *b);
        }
        if ring
            .push(Entry {
                slot,
                len: frame.len() as u16,
            })
            .is_err()
        {
            return false;
        }
        self.free.pop();
        let _ = self.view.mv(slot, Slot::StackFree, Slot::DeviceHas);
        self.published = true;
        true
    }
}

impl Netd {
    fn ring(&self, id: RingId) -> Ring<'_, Shm> {
        Ring::new(&self.shm, id)
    }

    fn info(&self) -> pn::Info {
        let c = self.net.config();
        let z = [0u8; 4];
        pn::Info {
            addr: c.map_or(z, |c| c.addr),
            mask: c.map_or(z, |c| c.mask),
            gateway: c.map_or(z, |c| c.gateway),
            dns: c.map_or(z, |c| c.dns),
            mac: self.net.mac(),
            mtu: netcore::MTU as u16,
            link: self.net.link_is_up(),
            configured: c.is_some(),
        }
    }

    // ---- the driver side ----

    fn detach(&mut self) {
        if self.link != Link::Detached {
            self.link = Link::Detached;
            self.net.link_with(false, &mut gate!(self));
        }
    }

    /// The control channel: READY starts a new generation; its closing detaches.
    fn poll_ctl(&mut self) {
        let Some(ch) = self.ctl else { return };
        loop {
            let mut b = [0u8; 64];
            let r = sys::channel_read(ch, b.as_mut_ptr(), b.len(), core::ptr::null_mut(), 0);
            match r.status() {
                Some(Sys::Ok) => match msg::decode(&b[..r.a1]) {
                    Some((
                        _,
                        msg::Msg::Ready {
                            generation,
                            mac,
                            link,
                        },
                    )) => {
                        if generation <= self.last_generation || self.link != Link::Detached {
                            // a generation that is not newer, or a second READY: a violation by the driver (it is told to go)
                            self.violation();
                            continue;
                        }
                        // forget every outstanding slot, rebuild the free list, treat it as a link flap
                        self.last_generation = generation;
                        self.rx = Pool::rx_posted();
                        self.tx = Pool::tx_free();
                        self.tx_free = FreeSlots::all();
                        self.net.set_mac(mac);
                        let at = msg::encode_attach(1, generation);
                        let _ = sys::channel_write(ch, at.as_ptr(), at.len(), core::ptr::null(), 0);
                        self.link = Link::Attached(generation);
                        self.net.link_with(link, &mut gate!(self));
                    }
                    Some((_, msg::Msg::Link { link })) => {
                        self.net.link_with(link, &mut gate!(self));
                    }
                    _ => self.violation(),
                },
                Some(Sys::ShouldWait) => return,
                _ => {
                    // the control channel is closed: the driver is gone until netsup sends a new one
                    self.detach();
                    sys::handle_close(ch);
                    self.ctl = None;
                    return;
                }
            }
        }
    }

    /// `netsup` sends the stack end of a fresh control channel when it restarts the driver.
    fn poll_sup(&mut self, sup: u64) {
        loop {
            let mut b = [0u8; 16];
            let mut hs = [0u64; 4];
            let r = sys::channel_read(sup, b.as_mut_ptr(), b.len(), hs.as_mut_ptr(), hs.len());
            if r.status() != Some(Sys::Ok) {
                return;
            }
            if r.a2 >= 1 {
                if let Some(old) = self.ctl.replace(hs[0]) {
                    sys::handle_close(old);
                }
                self.detach();
                let bound = watch_driver(self.core.port(), hs[0]);
                // (nothing else would wake the stack for this driver: end, and be started again)
                if !bound {
                    rt::println!("netd: cannot watch the driver's channel");
                    self.core.exit_with(NO_WAKE);
                }
            }
            for &h in hs.iter().take(r.a2).skip(1) {
                sys::handle_close(h);
            }
        }
    }

    /// One pass over the data path: receive, deliver, client messages are served by the runtime, transmit, doorbells.
    fn pump(&mut self) {
        if self.first_timer().is_some_and(|t| t <= sys::clock_get()) {
            self.timer_wakes += 1;
        }
        self.poll_ctl();
        let attached = matches!(self.link, Link::Attached(g) if g == self.shm.load64(ctl::GENERATION) && netring::Mem::load(&self.shm, ctl::STATE) != state::NONE);
        if !attached {
            if self.link != Link::Detached {
                // the driver restarted underneath us (state NONE, or a newer generation)
                self.detach();
            }
            // nothing to move: sleep until an event or the next timer (not a busy loop while there is no driver)
            self.net.poll_with(now_ns(), &mut gate!(self));
            self.drain_tcp();
            let moved = self.pump_streams();
            self.drain_tcp();
            self.grant_growth();
            // (loopback streams work with no driver: keep looping while bytes move)
            self.take_ready_conns();
            self.more = moved
                || !self.ready.is_empty()
                || self.net.tcp_has_wants()
                || self.parked_grantable();
            return;
        }
        ring::withdraw(&self.shm, ctl::NET_WAITING);
        let mut moved = false;
        let now = now_ns();
        // reclaim finished transmits
        loop {
            match self.ring(RingId::TxDone).pop() {
                Ok(Some(e)) => {
                    let ok = validate(RingId::TxDone, e).is_ok()
                        && self.tx.mv(e.slot, Slot::DeviceHas, Slot::StackFree).is_ok();
                    if !ok {
                        self.violation();
                        return;
                    }
                    self.tx_free.push(e.slot);
                    moved = true;
                }
                Ok(None) => break,
                Err(_) => {
                    self.violation();
                    return;
                }
            }
        }
        // received frames, at most N per pass
        let mut returned = false;
        for _ in 0..N_RX {
            let e = match self.ring(RingId::RxUsed).pop() {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(_) => {
                    self.violation();
                    return;
                }
            };
            let Ok(e) = validate(RingId::RxUsed, e) else {
                self.violation();
                return;
            };
            if self.rx.mv(e.slot, Slot::DeviceHas, Slot::StackHas).is_err() {
                self.violation();
                return;
            }
            let base = e.slot as usize * SLOT_SIZE;
            // the virtio-net header: no device checksum, no GSO (anything else is dropped and counted)
            let (flags, gso) = (rx_byte(base), rx_byte(base + 1));
            if flags & 1 != 0 || gso != 0 {
                self.shm.count(stat::RX_BAD_HEADER);
            } else {
                let mut f = [0u8; FRAME_MAX];
                let n = usize::from(e.len).min(FRAME_MAX);
                for (i, b) in f.iter_mut().enumerate().take(n) {
                    *b = rx_byte(base + HDR_LEN + i);
                }
                self.net.ingress_with(&f[..n], now, &mut gate!(self));
            }
            if self
                .ring(RingId::RxFree)
                .push(Entry {
                    slot: e.slot,
                    len: 0,
                })
                .is_err()
                || self.rx.mv(e.slot, Slot::StackHas, Slot::DeviceHas).is_err()
            {
                self.violation();
                return;
            }
            returned = true;
            moved = true;
        }
        // streams: bytes between the core and the clients' sockets, then what that made the core want to send
        self.drain_tcp();
        if self.pump_streams() {
            moved = true;
        }
        // what the streams' buffers want (a grant opens a window the egress then tells the peer of)
        self.grant_growth();
        // frames to send, at most M per pass
        let published = {
            let mut dev = TxDev {
                shm: self.shm,
                free: &mut self.tx_free,
                view: &mut self.tx,
                published: false,
            };
            let mut gate = gate!(self);
            self.net.egress_with(&mut dev, now, M_TX, &mut gate);
            dev.published
        };
        self.drain_tcp();
        if published {
            moved = true;
        }
        if (published || returned) && must_signal(&self.shm, ctl::DRV_WAITING) {
            if !self.fault_no_doorbell {
                if let Some(ch) = self.ctl {
                    let _ = sys::object_signal_peer(ch, 0, DOORBELL);
                }
            }
            self.shm.count(stat::DOORBELLS_SENT);
        } else if published || returned {
            self.shm.count(stat::DOORBELLS_SUPPRESSED);
        }
        // announce, fence, re-check (5.5): only then may the runtime sleep
        let again = moved
            || !ring::announce(&self.shm, ctl::NET_WAITING, || {
                self.ring(RingId::RxUsed).is_empty() && self.ring(RingId::TxDone).is_empty()
            });
        if again {
            ring::withdraw(&self.shm, ctl::NET_WAITING);
        }
        // (what the egress delivered over loopback)
        self.take_ready_conns();
        // (a want that arose in the egress itself, a loopback segment, is granted by the next pass)
        self.more =
            again || !self.ready.is_empty() || self.net.tcp_has_wants() || self.parked_grantable();
    }

    fn violation(&mut self) {
        self.shm.count(stat::RING_VIOLATIONS);
        rt::println!("netd: ring violation: detaching from the driver");
        let at = msg::encode_detach(2);
        if let Some(ch) = self.ctl {
            let _ = sys::channel_write(ch, at.as_ptr(), at.len(), core::ptr::null(), 0);
        }
        self.detach();
    }

    // ---- clients ----

    /// Answer `rq` with what is in the reply buffer: a call is answered from it now, and no room is taken.
    fn send_reply(&mut self, rq: Req) {
        let _ = self.core.reply_borrowed(rq, &self.reply_buf);
    }

    /// The reply, built in the reply buffer.
    fn reply(&mut self, rq: Req, txid: u32, status: i32, body: &[u8]) {
        self.reply_buf.clear();
        // (the buffer holds the largest reply: this cannot refuse)
        pn::encode_reply_into(&mut self.reply_buf, txid, status, body).reserved();
        self.send_reply(rq);
    }

    /// The `OK` reply whose body `body` writes after the header.
    fn reply_with(
        &mut self,
        rq: Req,
        txid: u32,
        body: impl FnOnce(&mut FVec<u8>) -> Result<(), NoMemory>,
    ) {
        self.reply_buf.clear();
        pn::encode_reply_into(&mut self.reply_buf, txid, pn::status::OK, &[]).reserved();
        match body(&mut self.reply_buf) {
            Ok(()) => self.send_reply(rq),
            Err(NoMemory) => self.reply(rq, txid, pn::status::NO_MEMORY, &[]),
        }
    }

    /// The `OK` answer to an `Open`.
    fn opened(&mut self, rq: Req, txid: u32, port: u16) {
        self.reply(
            rq,
            txid,
            pn::status::OK,
            &pn::open_reply_bytes(port, [0; 4]),
        );
    }

    /// The answer to a call on an endpoint channel (`Connect`, `Query`, `Abort`, `SetOption`, ...): its status and body, under the call's reply id.
    fn ep_reply(&mut self, rq: Req, status: i32, body: &[u8]) {
        self.reply_buf.clear();
        pn::encode_ep_reply_into(&mut self.reply_buf, status, body).reserved();
        self.send_reply(rq);
    }

    /// The `OK` answer to a `Query`.
    fn ep_query_reply(&mut self, rq: Req, q: &pn::QueryReply) {
        self.ep_reply(rq, pn::status::OK, &pn::query_reply_bytes(q));
    }

    fn open_conn(&mut self, rq: Req, class: Class, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        let close_all = |hs: &[u64]| {
            for &h in hs {
                sys::handle_close(h);
            }
        };
        let (txid, _, req) = match pn::decode_request(msg) {
            Ok(x) => x,
            Err(m) => {
                close_all(hs);
                if let Some(t) = m.txid {
                    self.reply(rq, t, pn::status::BAD_REQUEST, &[]);
                }
                return;
            }
        };
        if !matches!(req, Request::Open { .. }) && !hs.is_empty() {
            close_all(hs);
            return self.reply(rq, txid, pn::status::BAD_REQUEST, &[]);
        }
        match req {
            Request::Info => {
                let info = self.info();
                self.reply_with(rq, txid, |out| pn::encode_info_into(out, &info))
            }
            Request::Open {
                kind,
                local_port,
                local_addr,
                oflags,
                backlog,
                snd_buf,
                rcv_buf,
            } => {
                if class == Class::Config {
                    close_all(hs);
                    return self.reply(rq, txid, pn::status::REFUSED, &[]);
                }
                // an unknown kind, a wrong handle count (a request may carry more than one: S9's `Accept` does, on an
                // endpoint channel) or unknown flags are malformed. Every handle passed is closed either way.
                let okind = pn::classify_open_kind(kind);
                let stream_kind =
                    matches!(okind, pn::OpenKind::TcpStream | pn::OpenKind::TcpListener);
                let bad_flags = if stream_kind {
                    oflags & !pn::oflags::NODELAY != 0
                } else {
                    oflags & !(pn::oflags::BROADCAST | pn::oflags::SRC_ANY) != 0
                };
                // (a backlog and buffer sizes belong to a listener)
                let bad_listen =
                    okind != pn::OpenKind::TcpListener && (backlog, snd_buf, rcv_buf) != (0, 0, 0);
                if hs.len() != 1 || bad_flags || bad_listen || okind == pn::OpenKind::Invalid {
                    close_all(hs);
                    return self.reply(rq, txid, pn::status::BAD_REQUEST, &[]);
                }
                let privileged = class == Class::Privileged;
                if stream_kind {
                    return self.open_stream_endpoint(
                        rq,
                        txid,
                        okind,
                        class,
                        (local_port, local_addr),
                        oflags,
                        (backlog, snd_buf, rcv_buf),
                        hs[0],
                    );
                }
                if (oflags != 0 && !privileged)
                    || (local_port != 0
                        && local_port < pn::limits::FIRST_UNPRIVILEGED_PORT
                        && !privileged)
                {
                    close_all(hs);
                    return self.reply(rq, txid, pn::status::REFUSED, &[]);
                }
                // (room for the table's row first: an open refused for memory makes nothing)
                if reservation(self.eps.reserve(1)).is_err() {
                    close_all(hs);
                    return self.reply(rq, txid, pn::status::NO_MEMORY, &[]);
                }
                let addr = (local_addr != [0; 4]).then_some(local_addr);
                let made = if kind == pn::kind::UDP {
                    self.net.open_udp(local_port, addr, oflags != 0)
                } else {
                    self.net.open_echo(false).map(|(e, _)| (e, 0))
                };
                let (ep, port) = match made {
                    Ok(x) => x,
                    Err(netcore::BindError::AddrInUse) => {
                        close_all(hs);
                        return self.reply(rq, txid, pn::status::ADDR_IN_USE, &[]);
                    }
                    Err(netcore::BindError::NoMemory) => {
                        close_all(hs);
                        return self.reply(rq, txid, pn::status::NO_MEMORY, &[]);
                    }
                    Err(netcore::BindError::NoPorts) => {
                        close_all(hs);
                        return self.reply(rq, txid, pn::status::NO_BUFFERS, &[]);
                    }
                };
                let account = self.core.account_of(key).unwrap_or(svc::ROOT);
                // an endpoint is paid for in bytes, as a stream is: the pool's answer, or the account's own limit
                if let Err(status) = self.charge(account, ENDPOINT_BYTES) {
                    self.net.close(ep);
                    close_all(hs);
                    return self.reply(rq, txid, status, &[]);
                }
                match self.core.try_add_conn(
                    hs[0],
                    account,
                    Conn::Endpoint {
                        ep,
                        dropped: 0,
                        account,
                        port,
                    },
                ) {
                    Ok(k) => {
                        self.core.bare_replies(k);
                        self.eps.insert_reserved(ep, k).reserved();
                        self.opened(rq, txid, port);
                    }
                    Err(e) => {
                        self.refund(account, ENDPOINT_BYTES);
                        self.net.close(ep);
                        close_all(hs);
                        self.reply(rq, txid, status_of_refusal(e), &[]);
                    }
                }
            }
            Request::SetConfig {
                addr,
                mask,
                gateway,
                dns,
            } => {
                if class != Class::Config {
                    return self.reply(rq, txid, pn::status::REFUSED, &[]);
                }
                if addr == [0; 4] || mask == [0; 4] {
                    return self.reply(rq, txid, pn::status::BAD_REQUEST, &[]);
                }
                self.net.configure(
                    Config {
                        addr,
                        mask,
                        gateway,
                        dns,
                    },
                    now_ns(),
                );
                if let Some(b) = &self.blob {
                    b.write_iface(Some(netblob::Iface {
                        addr,
                        mask,
                        gateway,
                        dns,
                    }));
                }
                self.reply(rq, txid, pn::status::OK, &[]);
                self.more = true;
            }
            Request::ClearConfig => {
                if class != Class::Config {
                    return self.reply(rq, txid, pn::status::REFUSED, &[]);
                }
                self.net.clear_config();
                self.reset_all_streams();
                if let Some(b) = &self.blob {
                    b.write_iface(None);
                }
                self.reply(rq, txid, pn::status::OK, &[]);
            }
            Request::GetArp => {
                if class != Class::Config {
                    return self.reply(rq, txid, pn::status::REFUSED, &[]);
                }
                let mut rows = core::mem::take(&mut self.arp_rows);
                rows.clear();
                for row in self.net.arp_table(now_ns()).take(pn::limits::ARP_MAX) {
                    // (room for `ARP_MAX` rows was made at start-up)
                    rows.try_push(row).reserved();
                }
                self.reply_with(rq, txid, |out| pn::encode_arp_into(out, &rows));
                self.arp_rows = rows;
            }
            Request::GetStats => {
                if class != Class::Config {
                    return self.reply(rq, txid, pn::status::REFUSED, &[]);
                }
                let mut pairs = [(0u16, 0u64); STATS_MAX];
                let mut n = 0;
                let mut put = |p: (u16, u64)| {
                    pairs[n] = p;
                    n += 1;
                };
                for (i, _, v) in self.net.counters().pairs() {
                    put((i, v));
                }
                let base = netcore::counters::Counters::COUNT as u16;
                // (the stack's own, before the ring's)
                for p in [
                    (pn::netd_stat::WAKES, self.wakes),
                    (pn::netd_stat::TIMER_WAKES, self.timer_wakes),
                    (pn::netd_stat::CLIENT_WRITE_WAIT, self.client_write_wait),
                    (pn::netd_stat::CLIENT_QUOTA_WAIT, self.client_quota_wait),
                    (
                        pn::netd_stat::CONN_WORK,
                        self.conn_work + self.net.tcp_visits(),
                    ),
                    (pn::netd_stat::POOL_BYTES, self.budget.pool),
                    (
                        pn::netd_stat::POOL_USED,
                        self.core.accounts().stream_usage(svc::ROOT).unwrap_or(0),
                    ),
                    (
                        pn::netd_stat::POOL_PRESSURE,
                        u64::from(self.pressure.is_on()),
                    ),
                    (pn::netd_stat::MAX_ORPHANS, self.budget.max_orphans),
                    (pn::netd_stat::MAX_TW, self.budget.max_tw),
                    (pn::netd_stat::RCV_BUF_LARGEST, self.rcv_largest),
                ] {
                    put(p);
                }
                for (i, s) in [
                    stat::RX_FRAMES,
                    stat::TX_FRAMES,
                    stat::RX_BAD_HEADER,
                    stat::RING_VIOLATIONS,
                    stat::DOORBELLS_SENT,
                    stat::DOORBELLS_SUPPRESSED,
                    stat::TX_DROPPED_NO_SLOT,
                ]
                .into_iter()
                .enumerate()
                {
                    put((base + i as u16, self.shm.load64(ctl::STATS + 8 * s)));
                }
                self.reply_with(rq, txid, |out| pn::encode_stats_into(out, &pairs[..n]));
            }
        }
    }

    fn endpoint_request(&mut self, rq: Req, ep: EpId, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        for &h in hs {
            sys::handle_close(h);
        }
        let Some(req) = pn::decode_ep_request(msg).filter(|_| hs.is_empty()) else {
            return self.core.violation(key);
        };
        let now = now_ns();
        let (cookie, r) = match req {
            EpRequest::SendUdp {
                cookie,
                dst,
                port,
                payload,
            } => {
                if self.fault_crash && payload.starts_with(b"##crash") {
                    panic!("fault-crash-on-magic");
                }
                // (FA13's negative control: from here the heap refuses every allocation, until the second datagram)
                #[cfg(feature = "fault-alloc-refuse-every")]
                if payload.starts_with(b"##refuse-alloc") || payload.starts_with(b"##allow-alloc") {
                    rt::heap::fault_refuse(payload.starts_with(b"##refuse-alloc"));
                    return;
                }
                (
                    cookie,
                    self.net.send_udp(ep, dst, port, payload, cookie, now),
                )
            }
            EpRequest::SendEcho {
                cookie,
                dst,
                seq,
                payload,
            } => (
                cookie,
                self.net.send_echo(ep, dst, seq, payload, cookie, now),
            ),
            // a UDP endpoint's record: its binding, its peer if connected, and the pending error, which is taken once; the bit that says there is one goes
            // down with it (OD442 (3)), before the answer, so the caller who has the error never sees the bit up for it
            EpRequest::Query { take_error } => {
                let rec = self.net.udp_record(ep);
                let port = match self.core.conn(key) {
                    Some(Conn::Endpoint { port, .. }) => *port,
                    _ => 0,
                };
                let mut error = 0;
                if take_error && self.net.take_udp_error(ep) {
                    error = pn::status::CONN_REFUSED;
                    if let Some(ch) = self.core.channel_of(key) {
                        let _ = sys::object_signal_peer(ch, pn::udp_bits::ERROR, 0);
                    }
                }
                let q = pn::QueryReply {
                    state: pn::query_state::FRESH,
                    nodelay: false,
                    linger_abort: false,
                    local: (rec.and_then(|r| r.addr).unwrap_or([0; 4]), port),
                    remote: rec.and_then(|r| r.peer).unwrap_or(([0; 4], 0)),
                    snd_buf: 0,
                    rcv_buf: 0,
                    error,
                    unacked: 0,
                    unsent: 0,
                };
                return self.ep_query_reply(rq, &q);
            }
            // connect to one peer, or disconnect: the stack drops the others' datagrams from now on
            EpRequest::ConnectUdp { peer } => {
                let status = match self.net.connect_udp(ep, peer) {
                    Ok(()) => pn::status::OK,
                    Err(_) => pn::status::BAD_REQUEST,
                };
                return self.ep_reply(rq, status, &[]);
            }
            // stream operations on a datagram endpoint: a protocol violation
            _ => return self.core.violation(key),
        };
        if let Err(e) = r {
            // (built in the reserved buffer; `NoBuffers`, no free frame slot, is one of the statuses it carries)
            self.event.clear();
            if pn::encode_notice_into(
                &mut self.event,
                pn::notice::SEND_FAILED,
                cookie,
                e.status() as u32,
            )
            .is_ok()
            {
                let _ = self.core.send_datagram(key, &self.event);
            }
        }
        self.more = true;
    }

    fn publish_all(&mut self, registry: u64) -> bool {
        let mut fs = rt::fs::Fs::new(registry);
        for (name, class) in Class::NAMES {
            let c = sys::channel_create();
            if c.status != 0 {
                return false;
            }
            let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
            // (a stale entry from a previous incarnation is replaced; a live one is a conflict)
            if fs.publish(name, theirs).is_err() {
                sys::handle_close(mine);
                return false;
            }
            if self
                .core
                .add_conn(mine, svc::ROOT, Conn::Listener(class))
                .is_none()
            {
                return false;
            }
        }
        // the registry connection itself stays open (we keep it: publishing is a standing authority of netsup's)
        let _ = fs;
        true
    }
}

// ---------------------------------------------------------------------------------------------------- TCP streams (S9)

fn status_of_connect_error(e: netcore::ConnectError) -> i32 {
    match e {
        netcore::ConnectError::NotConfigured => pn::status::NOT_CONFIGURED,
        netcore::ConnectError::NoRoute => pn::status::NO_ROUTE,
        netcore::ConnectError::NoPorts => pn::status::NO_BUFFERS,
        netcore::ConnectError::AddrInUse => pn::status::ADDR_IN_USE,
        netcore::ConnectError::NoMemory => pn::status::NO_MEMORY,
    }
}

/// The core's configuration of a connection for the buffer sizes a request asks for (Linux's: 0 is the default and autotuned up to the
/// auto maximum; anything else is clamped to `[BUF_MIN, BUF_SET_MAX]` and locked: `proto::net::buf_plan`).
fn tcp_config(snd_buf: u32, rcv_buf: u32, nodelay: bool) -> TcpConfig {
    let (snd, snd_max) = pn::snd_buf_plan(snd_buf);
    let (rcv, rcv_max) = pn::rcv_buf_plan(rcv_buf);
    TcpConfig {
        snd_buf: snd,
        rcv_buf: rcv,
        snd_buf_max: snd_max,
        rcv_buf_max: rcv_max,
        mss: TCP_MSS,
        nodelay,
    }
}

/// The status for a refusal to admit a connection: the account's own limit, the stack's heap, or a handle that cannot be served.
fn status_of_refusal(e: svc::Refuse) -> i32 {
    match e {
        svc::Refuse::Quota => pn::status::QUOTA,
        svc::Refuse::NoMemory => pn::status::NO_MEMORY,
        _ => pn::status::BAD_REQUEST,
    }
}

impl Netd {
    fn account_of_key(&self, key: u64) -> AccountId {
        self.core.account_of(key).unwrap_or(svc::ROOT)
    }

    /// Is `h` a socket we may serve (S9-SPEC 8.3)? A channel, a socket without READ, WRITE or WAIT, a pair made to carry rights, a socket we already hold
    /// and the peer of one we hold are refused; an admitted socket is recorded.
    fn admit_socket(&mut self, h: u64) -> Result<(), i32> {
        let mut b = [0u8; 1];
        for x in [
            sys::socket_read(h, b.as_mut_ptr(), 0),
            sys::socket_write(h, b.as_ptr(), 0),
        ] {
            match x.status() {
                Some(Sys::Ok) | Some(Sys::ShouldWait) | Some(Sys::PeerClosed) => {}
                _ => return Err(pn::status::BAD_HANDLE),
            }
        }
        // (the stack sets the client's bits through this end: without SIGNAL_PEER it could not say how the connection went. Setting nothing is the
        // probe; a socket whose peer is already gone is admitted, as it is for the reads above)
        match sys::object_signal_peer(h, 0, 0).status() {
            Some(Sys::Ok) | Some(Sys::PeerClosed) => {}
            _ => return Err(pn::status::BAD_HANDLE),
        }
        // (a port and a binding are charged to netd's job: one refused for want of room says nothing about the socket)
        let refused = |status: Option<Sys>| match status {
            Some(Sys::NoMemory | Sys::Quota) => pn::status::NO_MEMORY,
            _ => pn::status::BAD_HANDLE,
        };
        let port = sys::port_create();
        if port.status != 0 {
            return Err(refused(port.status()));
        }
        let p = port.a1 as u64;
        let bound = sys::port_bind_flags(p, h, signals::READABLE, 0, rt::abi::port_flags::ONESHOT);
        sys::handle_close(p);
        if bound.status != 0 {
            return Err(refused(bound.status()));
        }
        // (a pair made to carry rights is refused (OD464): the stack never meets a rights record. A socket whose kind cannot be read, with no INSPECT, cannot be shown
        // to be a plain pair, so it is refused too)
        match sys::socket_record(h) {
            Ok(rec) if pn::socket_kind_ok(rec.shutdown) => {}
            _ => return Err(pn::status::BAD_HANDLE),
        }
        let info = sys::koids(h);
        if info.status != 0 {
            return Err(pn::status::BAD_HANDLE);
        }
        // (the same socket, the peer of one held, a socket whose peer is held: a few map operations, whatever is held)
        match self.held.admit(info.a1 as u64, info.a2 as u64) {
            Ok(true) => Ok(()),
            Ok(false) => Err(pn::status::BAD_HANDLE),
            Err(NoMemory) => Err(pn::status::NO_MEMORY),
        }
    }

    fn forget_socket(&mut self, h: u64) {
        let info = sys::koids(h);
        if info.status == 0 {
            self.held.forget(info.a1 as u64);
        }
    }

    // ---- the pool: what the stack's streams are charged (NET7, NET13)

    /// The pool changed: say whether it is under pressure now.
    fn note_pool(&mut self) {
        let used = self.core.accounts().stream_usage(svc::ROOT).unwrap_or(0);
        self.pressure.update(used);
    }

    /// Charge `bytes` to `account` (and so to the pool, which every account is under). A refusal changes nothing: `NO_BUFFERS` when the pool
    /// has no room (Linux's `ENOBUFS` past `tcp_mem[2]`), `QUOTA` when an account with a limit of its own is full (none is made today).
    fn charge(&mut self, account: AccountId, bytes: u64) -> Result<(), i32> {
        let pool_left = self.core.accounts().stream_left(svc::ROOT);
        match self.core.accounts().charge_stream(account, bytes) {
            Ok(()) => {
                self.note_pool();
                Ok(())
            }
            Err(_) if bytes > pool_left => Err(pn::status::NO_BUFFERS),
            Err(_) => Err(pn::status::QUOTA),
        }
    }

    /// Give back exactly what was charged. An account that nothing holds any more is closed.
    fn refund(&mut self, account: AccountId, bytes: u64) {
        self.core.accounts().release_stream(account, bytes);
        // (the account may have been waiting only for this: close it if nothing else holds it)
        let _ = self.core.accounts().close(account);
        self.note_pool();
    }

    /// `Open` of kind 3 (a stream endpoint) or 4 (a listener).
    #[allow(clippy::too_many_arguments)]
    fn open_stream_endpoint(
        &mut self,
        rq: Req,
        txid: u32,
        kind: pn::OpenKind,
        class: Class,
        (local_port, local_addr): (u16, [u8; 4]),
        oflags: u32,
        (backlog, snd_buf, rcv_buf): (u32, u32, u32),
        ch: u64,
    ) {
        let account = self.account_of_key(rq.key);
        match kind {
            pn::OpenKind::TcpStream => {
                // a stream binds no port at open: the local port is chosen at connect
                if local_port != 0 || local_addr != [0; 4] {
                    sys::handle_close(ch);
                    return self.reply(rq, txid, pn::status::BAD_REQUEST, &[]);
                }
                if reservation(self.room_for_stream()).is_err() {
                    sys::handle_close(ch);
                    return self.reply(rq, txid, pn::status::NO_MEMORY, &[]);
                }
                let mut st = StreamState::new(account);
                st.nodelay = oflags & pn::oflags::NODELAY != 0;
                if let Err(status) = self.charge(account, CONN_BYTES) {
                    sys::handle_close(ch);
                    return self.reply(rq, txid, status, &[]);
                }
                let Ok(boxed) = reservation(FBox::try_new(st)) else {
                    // (the stream's state is a block of the heap, asked for before anything is charged to stay: a plain refusal)
                    self.refund(account, CONN_BYTES);
                    sys::handle_close(ch);
                    return self.reply(rq, txid, pn::status::NO_MEMORY, &[]);
                };
                match self.core.try_add_conn(ch, account, Conn::Stream(boxed)) {
                    Ok(k) => {
                        self.core.bare_replies(k);
                        if let Some(Conn::Stream(st)) = self.core.conn_mut(k) {
                            st.key = k;
                        }
                        self.stream_conns += 1;
                        self.opened(rq, txid, 0)
                    }
                    Err(e) => {
                        self.refund(account, CONN_BYTES);
                        sys::handle_close(ch);
                        self.reply(rq, txid, status_of_refusal(e), &[]);
                    }
                }
            }
            _ => {
                if local_port == 0 {
                    sys::handle_close(ch);
                    return self.reply(rq, txid, pn::status::BAD_REQUEST, &[]);
                }
                if local_port < pn::limits::FIRST_UNPRIVILEGED_PORT && class != Class::Privileged {
                    sys::handle_close(ch);
                    return self.reply(rq, txid, pn::status::REFUSED, &[]);
                }
                let addr = (local_addr != [0; 4]).then_some(local_addr);
                if reservation(self.listeners.reserve(1)).is_err() {
                    sys::handle_close(ch);
                    return self.reply(rq, txid, pn::status::NO_MEMORY, &[]);
                }
                // Linux: a backlog of 0 is 1, and one past `somaxconn` is `somaxconn`. The listener's connections are made with its
                // own buffer sizes (0: the defaults, autotuned) and the nodelay it was opened with.
                let backlog = backlog.clamp(1, pn::limits::SOMAXCONN) as usize;
                let cfg = tcp_config(snd_buf, rcv_buf, oflags & pn::oflags::NODELAY != 0);
                let lid = match self.net.tcp_listen_with(addr, local_port, backlog, cfg) {
                    Ok(l) => l,
                    Err(netcore::ListenError::NoMemory) => {
                        sys::handle_close(ch);
                        return self.reply(rq, txid, pn::status::NO_MEMORY, &[]);
                    }
                    Err(_) => {
                        sys::handle_close(ch);
                        return self.reply(rq, txid, pn::status::ADDR_IN_USE, &[]);
                    }
                };
                if let Err(status) = self.charge(account, CONN_BYTES) {
                    self.net.tcp_close_listener(lid);
                    sys::handle_close(ch);
                    return self.reply(rq, txid, status, &[]);
                }
                match self.core.try_add_conn(
                    ch,
                    account,
                    Conn::TcpListener {
                        lid,
                        account,
                        bit: AcceptBit::new(),
                        shut: false,
                        port: local_port,
                    },
                ) {
                    Ok(k) => {
                        self.core.bare_replies(k);
                        self.listeners.insert_reserved(lid, k).reserved();
                        self.opened(rq, txid, local_port);
                    }
                    Err(e) => {
                        self.refund(account, CONN_BYTES);
                        self.net.tcp_close_listener(lid);
                        sys::handle_close(ch);
                        self.reply(rq, txid, status_of_refusal(e), &[]);
                    }
                }
            }
        }
    }

    /// A message on a stream's endpoint channel.
    fn stream_request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        let close_all = |hs: &[u64]| {
            for &h in hs {
                sys::handle_close(h);
            }
        };
        // (a stream's endpoint channel carries calls and nothing else: a request written plainly, with no reply id, is a violation, so that nothing the
        // client sent can sit unanswered behind a call that has returned)
        let Some(req) = pn::decode_ep_request(msg).filter(|_| rq.rid != 0) else {
            close_all(hs);
            return self.core.violation(key);
        };
        match req {
            EpRequest::Connect {
                dst,
                port,
                snd_buf,
                rcv_buf,
            } => {
                if hs.len() != 1 {
                    close_all(hs);
                    return self.core.violation(key);
                }
                let sock = hs[0];
                let (phase, nodelay, account, set_bufs) = match self.core.conn(key) {
                    Some(Conn::Stream(st)) => {
                        (st.phase, st.nodelay, st.account, (st.snd_buf, st.rcv_buf))
                    }
                    _ => return close_all(hs),
                };
                // (a call answered at once: started, or refused with a status; how a started one ends is a bit of the socket)
                let fail = |d: &mut Netd, status: i32| {
                    sys::handle_close(sock);
                    d.ep_reply(rq, status, &[]);
                };
                if phase != Phase::Fresh {
                    return fail(self, pn::status::ALREADY_CONNECTED);
                }
                if let Err(status) = self.admit_socket(sock) {
                    return fail(self, status);
                }
                // the buffers at their starting size are charged before the connection is made (the bound, which an active open meets
                // exactly: both buffers and the window-scale slack), and the pool's answer is the refusal
                let cfg = tcp_config(
                    if snd_buf != 0 { snd_buf } else { set_bufs.0 },
                    if rcv_buf != 0 { rcv_buf } else { set_bufs.1 },
                    nodelay,
                );
                let bound = netcore::tcp_charge_bound(&cfg) as u64;
                // (room for the stream's and the ledger's rows, and for the buffer want the core will say once, before anything is charged or connected)
                if self.streams.reserve(1).is_err()
                    || self.charged.reserve().is_err()
                    || self.parked.fit(self.charged.rows_after_next()).is_err()
                {
                    self.forget_socket(sock);
                    return fail(self, pn::status::NO_MEMORY);
                }
                if let Err(status) = self.charge(account, bound) {
                    self.forget_socket(sock);
                    return fail(self, status);
                }
                match self.net.tcp_connect(dst, port, None, cfg, now_ns()) {
                    Ok(id) => {
                        let held = self.net.tcp_charged_bytes(id) as u64;
                        if held < bound {
                            self.refund(account, bound - held);
                        }
                        let row = Charge {
                            account,
                            buffers: held.min(bound),
                            held_over: 0,
                        };
                        // (into the room made above: it cannot fail)
                        self.charged.insert(id, row).reserved();
                        self.streams.insert_reserved(id, key).reserved();
                        self.note_rcv_buf(id);
                        if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                            st.phase = Phase::Connecting;
                            st.core = Some(id);
                            st.sock = Some(sock);
                        }
                        self.ep_reply(rq, pn::status::OK, &[]);
                    }
                    Err(e) => {
                        self.refund(account, bound);
                        self.forget_socket(sock);
                        fail(self, status_of_connect_error(e));
                    }
                }
                self.more = true;
            }
            EpRequest::Abort => {
                close_all(hs);
                if let Some(id) = self.stream_core(key) {
                    self.net.tcp_abort(id);
                }
                // (a call: answered once it is applied, `OK` for a connection that is not up too)
                self.ep_reply(rq, pn::status::OK, &[]);
                self.more = true;
            }
            EpRequest::SetOption { option, value } => {
                close_all(hs);
                if !pn::option_valid(option, value) {
                    return self.ep_reply(rq, pn::status::BAD_REQUEST, &[]);
                }
                let mut nodelay = None;
                if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                    match option {
                        pn::option::NODELAY => {
                            st.nodelay = value != 0;
                            nodelay = Some(value != 0);
                        }
                        // (a size is kept for `Query` and for a `Connect` that has none of its own: a connection that is up keeps the
                        // buffers it was made with, which only the stack's autotuning changes)
                        pn::option::SND_BUF => st.snd_buf = value,
                        pn::option::RCV_BUF => st.rcv_buf = value,
                        pn::option::LINGER_ABORT => st.linger_abort = value != 0,
                        _ => {}
                    }
                }
                if let (Some(on), Some(id)) = (nodelay, self.stream_core(key)) {
                    self.net.tcp_set_nodelay(id, on);
                }
                self.ep_reply(rq, pn::status::OK, &[]);
            }
            EpRequest::Query { take_error } => {
                close_all(hs);
                // (what the stack holds for the peer: the bytes of the send buffer, which leave it when acknowledged; those the client's end still holds are the
                // library's to add)
                let held = self.stream_core(key).and_then(|id| self.net.tcp_info(id));
                let (unacked, unsent) = held.map_or((0, 0), |i| {
                    let flight = (i.in_flight as usize).min(i.unacked);
                    (i.unacked as u32, (i.unacked - flight) as u32)
                });
                let reply = match self.core.conn_mut(key) {
                    Some(Conn::Stream(st)) => {
                        let error = st.error;
                        if take_error {
                            st.error = 0;
                        }
                        Some(pn::QueryReply {
                            state: match st.phase {
                                Phase::Fresh => pn::query_state::FRESH,
                                Phase::Connecting => pn::query_state::CONNECTING,
                                Phase::Established => pn::query_state::ESTABLISHED,
                                Phase::Over => pn::query_state::OVER,
                            },
                            nodelay: st.nodelay,
                            linger_abort: st.linger_abort,
                            local: st.local,
                            remote: st.remote,
                            snd_buf: st.snd_buf,
                            rcv_buf: st.rcv_buf,
                            error,
                            unacked,
                            unsent,
                        })
                    }
                    _ => None,
                };
                if let Some(q) = reply {
                    self.ep_query_reply(rq, &q);
                }
            }
            EpRequest::WatchDrain => {
                close_all(hs);
                let mut sock = None;
                if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                    sock = st.sock;
                    if st.phase == Phase::Established {
                        st.watch_drain = true;
                    }
                }
                // (a bit left by an earlier drain, for another holder's close, is cleared before the answer: the next one to rise is this call's)
                if let Some(sock) = sock {
                    let _ = sys::object_signal_peer(sock, pn::bits::DRAINED, 0);
                }
                self.ep_reply(rq, pn::status::OK, &[]);
                // (a stream that has nothing to send is drained now: the pass looks, and raises the bit)
                self.ready_stream(key);
            }
            _ => {
                close_all(hs);
                self.core.violation(key);
            }
        }
    }

    /// Set `bits` on the client's end of the stream's socket (`object_signal_peer`, SKT1), if the stack still holds its own end. Always **before** the
    /// socket is shut or closed, so that a holder that sees the shutdown or the close sees the bit (the kernel's order rule). A client that has gone
    /// (`PEER_CLOSED`) has no one to tell.
    fn signal_client(&mut self, key: u64, bits: u32) {
        let sock = match self.core.conn(key) {
            Some(Conn::Stream(st)) => st.sock,
            _ => None,
        };
        if let Some(sock) = sock {
            let _ = sys::object_signal_peer(sock, 0, bits);
        }
    }

    fn stream_core(&self, key: u64) -> Option<ConnId> {
        match self.core.conn(key) {
            Some(Conn::Stream(st)) => st.core,
            _ => None,
        }
    }

    /// A call on a listener's endpoint channel: `Query`, or `Accept` (SKT2): two handles, the stack's halves of a fresh channel and socket pair that the
    /// caller made and so pays for. The call is matched with the connection at the head of the accept queue, if there is one, and answered with its two
    /// addresses; with none waiting it is answered `NONE_WAITING` and the halves are closed. Nothing waits: a caller that is told none waits for the bit.
    fn listener_request(&mut self, rq: Req, lid: ListenerId, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        let close_all = |hs: &[u64]| {
            for &h in hs {
                sys::handle_close(h);
            }
        };
        let (snd_buf, rcv_buf) = match pn::decode_ep_request(msg) {
            Some(EpRequest::Accept { snd_buf, rcv_buf }) if hs.len() == 2 && rq.rid != 0 => {
                (snd_buf, rcv_buf)
            }
            // (a listener has no error to take and nothing to set: the call is answered with what it is)
            Some(EpRequest::Query { .. }) if hs.is_empty() => {
                let port = match self.core.conn(key) {
                    Some(Conn::TcpListener { port, .. }) => *port,
                    _ => 0,
                };
                let q = pn::QueryReply {
                    state: pn::query_state::LISTENING,
                    nodelay: false,
                    linger_abort: false,
                    local: ([0; 4], port),
                    remote: ([0; 4], 0),
                    snd_buf: 0,
                    rcv_buf: 0,
                    error: 0,
                    unacked: 0,
                    unsent: 0,
                };
                return self.ep_query_reply(rq, &q);
            }
            // (SC3: a holder's `shutdown(SHUT_RD)` of the listening socket ends the listening for every holder: the connections that waited are reset, the port is free, and the
            // bit goes up and stays up (it no longer says that a connection waits, NET25) so that each holder's `Accept` (a blocked one wakes) is answered `NOT_LISTENING`. A call, as the
            // stream's `Abort` is: written plainly it is a violation. Idempotent)
            Some(EpRequest::Abort) if hs.is_empty() && rq.rid != 0 => {
                let first = match self.core.conn_mut(key) {
                    Some(Conn::TcpListener { shut, account, .. }) if !*shut => {
                        *shut = true;
                        Some(*account)
                    }
                    _ => None,
                };
                if let Some(account) = first {
                    // (the charge the listener was admitted with, not the channel's account: the one the refund goes back to)
                    self.listener_closed(lid, account);
                    if let Some(ch) = self.core.channel_of(key) {
                        let _ = sys::object_signal_peer(
                            ch,
                            0,
                            pn::LISTENER_WAITING | pn::LISTENER_SHUT,
                        );
                    }
                    self.more = true;
                }
                return self.ep_reply(rq, pn::status::OK, &[]);
            }
            // (an `Accept` that was written and not called has no way to be answered with the connection: a violation)
            _ => {
                close_all(hs);
                return self.core.violation(key);
            }
        };
        let (ch, sock) = (hs[0], hs[1]);
        // (a listener that a holder ended: no connection will come, and the bit stays up)
        if matches!(
            self.core.conn(key),
            Some(Conn::TcpListener { shut: true, .. })
        ) {
            close_all(&[ch, sock]);
            return self.ep_reply(rq, pn::status::NOT_LISTENING, &[]);
        }
        // (a refusal closes what the call carried, leaves the queue as it was, and keeps the bit as it was: the connection is still at the head)
        let refuse = |d: &mut Netd, status: i32| {
            close_all(&[ch, sock]);
            d.ep_reply(rq, status, &[]);
        };
        let Some(conn) = self.net.tcp_queue_head(lid) else {
            // (none waits: another holder of the listener took it. The bit was lowered before that answer was sent, and a caller that was told so waits for it
            // to rise: an event, not a retry)
            self.settle_bit(key, lid);
            return refuse(self, pn::status::NONE_WAITING);
        };
        if let Err(status) = self.admit_socket(sock) {
            return refuse(self, status);
        }
        let account = self.account_of_key(key);
        // The accepted stream is charged to the caller, now: its own record, and the buffers the connection holds, which are its own from here (OD442 (1)). What
        // the listener's account held for the connection while it queued is given back in the same step, so that a pool full of queued connections still has the
        // room for the one that takes its place. A refusal leaves the connection where it is, the bit up, and the caller's `Accept` fails.
        let moved = match self.charged.accepted(
            self.core.accounts(),
            &mut self.pressure,
            conn,
            account,
            if core::mem::take(&mut self.fault_refuse_accept) {
                1 << 40
            } else {
                CONN_BYTES
            },
        ) {
            Ok(m) => m,
            Err(why) => {
                self.forget_socket(sock);
                return refuse(
                    self,
                    match why {
                        ledger::Refused::Pool => pn::status::NO_BUFFERS,
                        ledger::Refused::Quota => pn::status::QUOTA,
                    },
                );
            }
        };
        self.note_pool();
        // (what a refusal from here on gives back: the stream's record, and the connection to the listener)
        let put_back = |d: &mut Netd| {
            d.refund(account, CONN_BYTES);
            d.charged
                .unaccepted(d.core.accounts(), &mut d.pressure, conn, moved);
            d.note_pool();
            d.forget_socket(sock);
        };
        let (local, remote) = match self.net.tcp_info(conn) {
            Some(i) => (
                (i.tuple.local, i.tuple.lport),
                (i.tuple.remote, i.tuple.rport),
            ),
            None => (([0; 4], 0), ([0; 4], 0)),
        };
        // (the answer, the rows and the stream's state are made before anything else is: a refusal leaves the connection at the head of the queue)
        let Ok(answer) = pn::encode_accept_reply(local, remote)
            .and_then(|body| pn::encode_ep_reply(pn::status::OK, &body))
            .and_then(|a| reservation(self.streams.reserve(1)).map(|()| a))
            .and_then(|a| reservation(self.room_for_stream()).map(|()| a))
        else {
            put_back(self);
            return refuse(self, pn::status::NO_MEMORY);
        };
        // (the stream's state is a block of the heap, asked for before anything else is made: a plain refusal)
        let Ok(boxed) = reservation(FBox::try_new(StreamState::new(account))) else {
            put_back(self);
            return refuse(self, pn::status::NO_MEMORY);
        };
        let skey = match self.core.try_add_conn(ch, account, Conn::Stream(boxed)) {
            Ok(k) => {
                self.core.bare_replies(k);
                k
            }
            Err(e) => {
                put_back(self);
                return refuse(self, status_of_refusal(e));
            }
        };
        if let Some(Conn::Stream(st)) = self.core.conn_mut(skey) {
            st.key = skey;
        }
        self.stream_conns += 1;
        // the socket is the caller's before the answer: the bit that says the stream is established is up on it when the call returns
        let _ = sys::object_signal_peer(sock, 0, pn::bits::CONNECTED);
        // the bit comes down before the answer when this takes the last one: a caller that sees the answer and looks at the bit finds it down (a bit lowered after
        // the answer would be seen up by the caller's next look, which would make a pair for nothing and wait for a rise that has already been). A caller that is gone
        // puts it back up below.
        if self.net.tcp_queued(lid) == 1 {
            self.settle_bit_to(key, 0);
        }
        // The answer is written now, not kept back with the pass's other replies: whether the call was still there to hear it decides whether the connection is
        // the caller's or still the queue's, and no data is moved into the carried socket before this is known (OD442 (5)).
        let delivered = self.core.reply_now(rq, answer);
        let delivered = if core::mem::take(&mut self.fault_caller_gone) {
            service::Delivered::CallerGone
        } else {
            delivered
        };
        match delivered {
            service::Delivered::Yes => {}
            // The caller has gone, or the answer was refused: nothing was matched. The halves the call carried are closed, the charges go back, and the
            // connection is at the head of the queue, as it was, with its bit up: the next `Accept` takes it.
            service::Delivered::CallerGone | service::Delivered::No => {
                // (the stream's record is refunded here, before the connection's charges go back to the listener's account, which needs that room; the close then
                // refunds nothing)
                self.refund(account, CONN_BYTES);
                if let Some(Conn::Stream(st)) = self.core.conn_mut(skey) {
                    st.uncharged = true;
                }
                self.core.close_conn(skey);
                self.charged
                    .unaccepted(self.core.accounts(), &mut self.pressure, conn, moved);
                self.note_pool();
                self.forget_socket(sock);
                sys::handle_close(sock);
                self.raise_bit(key);
                self.more = true;
                return;
            }
        }
        // matched: the connection leaves the queue and is the stream's
        let cfg = tcp_config(snd_buf, rcv_buf, false);
        let taken = self.net.tcp_accept(lid, &cfg);
        debug_assert!(taken.is_some_and(|(id, _, _)| id == conn));
        // (room was made above)
        self.streams.insert_reserved(conn, skey).reserved();
        if let Some(Conn::Stream(st)) = self.core.conn_mut(skey) {
            st.core = Some(conn);
            st.sock = Some(sock);
            st.local = local;
            st.remote = remote;
        }
        // (the connection took what it needed from the listener's queue: the FIN that waited with it is reported now, with the stream known)
        self.drain_tcp();
        self.establish(skey);
        self.more = true;
    }

    /// Raise the bit on a listener's channel: at every arrival (a level raised again is an edge for a watcher that wants each).
    fn raise_bit(&mut self, key: u64) {
        let Some(ch) = self.core.channel_of(key) else {
            return;
        };
        if let Some(Conn::TcpListener {
            bit, shut: false, ..
        }) = self.core.conn_mut(key)
        {
            let BitAction::Set = bit.arrival() else {
                return;
            };
            let _ = sys::object_signal_peer(ch, 0, pn::LISTENER_WAITING);
        }
    }

    /// Lower the bit of the listener `key` if its queue holds `queued` (0) connections and the bit is up.
    fn settle_bit_to(&mut self, key: u64, queued: usize) {
        let Some(ch) = self.core.channel_of(key) else {
            return;
        };
        if let Some(Conn::TcpListener {
            bit, shut: false, ..
        }) = self.core.conn_mut(key)
        {
            if bit.settle(queued) == Some(BitAction::Clear) {
                let _ = sys::object_signal_peer(ch, pn::LISTENER_WAITING, 0);
            }
        }
    }

    /// Lower the bit of listener `lid` (channel `key`) if its queue is empty.
    fn settle_bit(&mut self, key: u64, lid: ListenerId) {
        let queued = self.net.tcp_queued(lid);
        self.settle_bit_to(key, queued);
    }

    /// A stream's endpoint channel closed (the client let go, or died).
    fn stream_closed(&mut self, st: StreamState) {
        // What the stream cost goes back now, unless its connection outlives it (draining, or an orphan): the connection and its socket are
        // then still held, so the charge stays with the connection until it is released (`TcpEvent::Released`).
        let mut cost = (!st.uncharged).then_some((st.account, CONN_BYTES));
        if let Some(id) = st.core {
            if let Some(c) = self.charged.get_mut(id) {
                c.held_over = CONN_BYTES;
                cost = None;
            }
        }
        if let Some((account, bytes)) = cost {
            self.refund(account, bytes);
        }
        match st.phase {
            Phase::Fresh => {}
            Phase::Connecting | Phase::Established | Phase::Over => {
                match (st.core, st.sock) {
                    // an established stream: keep its socket and read what the client wrote into the connection as room
                    // appears (a program that writes 100 KiB and exits must not lose most of it); `pump_draining` releases
                    // the connection as an orphan when the socket is empty and the client's end gone
                    (Some(id), Some(sock))
                        if st.phase == Phase::Established && !st.linger_abort =>
                    {
                        let since = sys::clock_get();
                        // (room for these rows was made when the stream was: a close allocates nothing)
                        self.draining
                            .insert_reserved(
                                id,
                                Draining {
                                    key: st.key,
                                    sock,
                                    since,
                                },
                            )
                            .reserved();
                        self.drain_keys.insert_reserved(st.key, id).reserved();
                        self.drain_due
                            .insert_reserved((since + DRAIN_TICKS + 1, id))
                            .reserved();
                        self.ready_stream(st.key);
                    }
                    (core, sock) => {
                        if let Some(id) = core {
                            // (the last holder's close with `LINGER_ABORT`: an RST, whatever the connection had left to send)
                            if st.linger_abort {
                                self.net.tcp_abort(id);
                            }
                            self.net.tcp_release(id, now_ns());
                        }
                        if let Some(sock) = sock {
                            self.forget_socket(sock);
                            sys::handle_close(sock);
                        }
                    }
                }
            }
        }
    }

    /// A listener's endpoint channel closed: the connections that waited are reset with it (the core's close), and its charge goes back.
    fn listener_closed(&mut self, lid: ListenerId, account: AccountId) {
        // (what the core has admitted for this listener's connections is charged to it while it is known: the events say so)
        self.drain_tcp();
        self.net.tcp_close_listener(lid);
        self.listeners.remove(&lid);
        self.refund(account, CONN_BYTES);
    }

    // ---- what the core reports

    // ---- growth: a grant is charged before it happens (NET13)

    /// Note the receive buffer `id` has now (the gauge of the largest any connection has had).
    fn note_rcv_buf(&mut self, id: ConnId) {
        if let Some(i) = self.net.tcp_info(id) {
            self.rcv_largest = self.rcv_largest.max(i.rcv_buf as u64);
        }
    }

    /// The core has said `id` wants buffers of `snd` and `rcv` bytes. Grant it if the pool is not under pressure and the growth is charged
    /// to the connection's account; otherwise leave the connection as it is (not an error: it works on with what it has) and keep the want
    /// to ask again when the pool has room (`retry_parked`). `fresh`: a want the core just reported (a refusal of it is counted).
    fn try_grow(&mut self, id: ConnId, snd: usize, rcv: usize, fresh: bool) -> bool {
        let Some(account) = self.charged.get(id).map(|c| c.account) else {
            // (a connection no stream holds: nothing to charge it to)
            self.unpark(id);
            return true;
        };
        if self.net.tcp_buffer_want(id).is_none() {
            // (it wants no more than it has, or its want is above its maxima)
            self.unpark(id);
            return true;
        }
        let cost = self.net.tcp_grow_cost(id, snd, rcv) as u64;
        if self.pressure.is_on() || (cost > 0 && self.charge(account, cost).is_err()) {
            if fresh {
                self.net.tcp_note_grow_refused();
            }
            // (a charge refused with room in the pool is the account's own limit: nothing a release elsewhere changes, so the wants wait
            // for one that does)
            if !self.pressure.is_on() && cost <= self.core.accounts().stream_left(svc::ROOT) {
                self.heap_refused = true;
            }
            self.park(id, cost.max(1));
            return false;
        }
        // the heap may have no room for a ring (the job's page limit, the machine's commit): the core grows each ring alone, all or
        // nothing, and says what it added and whether it was refused; the rest of the charge goes back and the want waits
        let (added, refused) = self.net.tcp_grow(id, snd, rcv);
        let added = added as u64;
        if added < cost {
            self.refund(account, cost - added);
        }
        if let Some(c) = self.charged.get_mut(id) {
            c.buffers += added;
        }
        self.note_rcv_buf(id);
        if refused {
            // (no want is tried again until memory has come back: a connection gone, or a grow that the heap took in full)
            self.heap_refused = true;
            self.park(id, cost.max(1));
            return false;
        }
        self.heap_refused = false;
        self.unpark(id);
        true
    }

    fn park(&mut self, id: ConnId, cost: u64) {
        // (into the room made when the connection was: it cannot fail)
        self.parked.park(id, cost).reserved();
    }

    fn unpark(&mut self, id: ConnId) {
        self.parked.unpark(id);
    }

    /// Is a parked want worth a pass: the pool is not under pressure and the cheapest of them fits what the pool has left.
    fn parked_grantable(&mut self) -> bool {
        !self.pressure.is_on()
            && !self.heap_refused
            && self
                .parked
                .cheapest()
                .is_some_and(|(cost, _)| cost <= self.core.accounts().stream_left(svc::ROOT))
    }

    /// In each pass, after the core's calls and before `egress`: the wants the core has reported since the last pass, each granted or
    /// parked; and the parked ones, cheapest first, while the pool has room for the first of them. A pass with nothing parked and no want
    /// costs two comparisons.
    fn grant_growth(&mut self) {
        if self.net.tcp_has_wants() {
            while let Some((id, snd, rcv)) = self.net.next_tcp_buffer_want() {
                self.try_grow(id, snd, rcv, true);
            }
        }
        // the parked wants, cheapest first, while the pool is not under pressure and the cheapest fits; at most `GRANTS_PER_PASS` ring
        // copies a pass (`more` asks for the rest)
        for _ in 0..GRANTS_PER_PASS {
            if !self.parked_grantable() {
                break;
            }
            let Some((_, id)) = self.parked.cheapest() else {
                break;
            };
            let Some((snd, rcv)) = self.net.tcp_buffer_want(id) else {
                // (it wants no more, or it is gone)
                self.unpark(id);
                continue;
            };
            if !self.try_grow(id, snd, rcv, false) {
                // (parked again; with the cheapest not granted nothing dearer is)
                break;
            }
        }
    }

    fn drain_tcp(&mut self) {
        while let Some(ev) = self.net.next_tcp_event() {
            self.tcp_event(ev);
        }
    }

    fn stream_over(&mut self, key: u64) {
        let sock = match self.core.conn_mut(key) {
            Some(Conn::Stream(st)) => {
                st.phase = Phase::Over;
                st.sock.take()
            }
            _ => None,
        };
        if let Some(sock) = sock {
            self.forget_socket(sock);
            sys::handle_close(sock);
        }
    }

    fn tcp_event(&mut self, ev: TcpEvent) {
        match ev {
            TcpEvent::Connected {
                conn,
                local,
                remote,
            } => {
                let Some(&key) = self.streams.get(&conn) else {
                    return;
                };
                self.connected(key, local, remote);
            }
            // (the answer of `tcp_accept` said it: the stream was made and charged in the call, which is the only place a connection is taken)
            TcpEvent::Accepted { .. } => {}
            TcpEvent::ConnectFailed { conn, reason } => {
                let Some(&key) = self.streams.get(&conn) else {
                    return;
                };
                let status = match reason {
                    FailReason::Refused => pn::status::CONN_REFUSED,
                    FailReason::TimedOut => pn::status::TIMED_OUT,
                    FailReason::Unreachable => pn::status::HOST_UNREACHABLE,
                };
                // (the reason is the pending error `Query` gives; the bit first, then the socket closes)
                if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                    st.error = status;
                }
                self.signal_client(key, pn::bits::CONNECT_FAILED);
                self.stream_over(key);
            }
            TcpEvent::PeerFin { conn } => {
                if let Some(&key) = self.streams.get(&conn) {
                    // (the notice goes out just before the socket is shut down, when every byte before the FIN has been
                    // delivered: a client that sees PeerFin may take end-of-file as the clean end: S9-SPEC 8.5)
                    if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                        st.fin_seen = true;
                    }
                }
            }
            TcpEvent::Reset { conn, reason } => {
                let Some(&key) = self.streams.get(&conn) else {
                    return;
                };
                let lost = matches!(self.core.conn(key), Some(Conn::Stream(st)) if st.lost);
                // (the reason of the reset is the pending error `Query` gives: the peer's RST and a local abort are a reset by peer, a
                // retransmission that gave up a time-out, the link or configuration going away a network that is down)
                let status = if lost {
                    pn::status::NOT_CONFIGURED
                } else {
                    match reason {
                        ResetReason::PeerReset | ResetReason::Aborted => pn::status::CONN_RESET,
                        ResetReason::TimedOut => pn::status::TIMED_OUT,
                    }
                };
                if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                    st.error = status;
                }
                self.signal_client(key, pn::bits::RESET);
                self.stream_over(key);
            }
            TcpEvent::Closed { conn } => {
                // a clean end: the socket was shut down when the peer's FIN had been delivered; nothing more to say
                let _ = conn;
            }
            TcpEvent::Queued { listener } => {
                // a connection waits: the bit goes up at every arrival, so that a watcher of the channel that wants each edge hears each one
                if let Some(&lkey) = self.listeners.get(&listener) {
                    self.raise_bit(lkey);
                }
            }
            TcpEvent::Dequeued { listener } => {
                // (the peer reset a connection that waited: if it was the last, the bit comes down)
                if let Some(&lkey) = self.listeners.get(&listener) {
                    self.settle_bit(lkey, listener);
                }
            }
            TcpEvent::Admitted {
                listener,
                conn,
                bytes,
            } => {
                // the listener's owner (this) admitted `bytes` for a connection of the listener (the gate charged them to its account):
                // first its record, at the SYN, then its buffers, at the handshake's last ACK
                let account =
                    self.listeners
                        .get(&listener)
                        .and_then(|&k| match self.core.conn(k) {
                            Some(Conn::TcpListener { account, .. }) => Some(*account),
                            _ => None,
                        });
                let Some(account) = account else {
                    // (the listener is gone and the events were not drained first: nothing says whose these bytes are)
                    debug_assert!(false, "an admission for a listener netd no longer knows");
                    return;
                };
                self.charged.admitted(conn, account, bytes as u64);
                self.note_rcv_buf(conn);
            }
            TcpEvent::Released { conn, .. } => {
                let late = self.fault_late_fin;
                // (what the connection held, its record or its buffers, goes back to its account)
                self.end_drain(conn);
                self.unpark(conn);
                self.heap_refused = false;
                // the connection left the table: if its peer's FIN was delivered but the socket not yet shut down, do it now
                // (a FIN that arrives with nothing before it ends the connection in one step: the pump never sees it)
                if let Some(&key) = self.streams.get(&conn) {
                    if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                        if st.phase == Phase::Established && st.fin_seen && !st.sock_shut {
                            if let Some(sock) = st.sock {
                                st.sock_shut = true;
                                // (the bit first, then the end of the byte stream: a holder that sees one sees the other's cause)
                                fin_then_shutdown(sock, late);
                            }
                        }
                    }
                }
                self.streams.remove(&conn);
                if let Some(account) =
                    self.charged
                        .released(self.core.accounts(), &mut self.pressure, conn)
                {
                    let _ = self.core.accounts().close(account);
                }
            }
        }
    }

    /// A stream is connected (an active open completed): its addresses are kept for `Query`, its socket is watched, and the client's socket gets the bit.
    fn connected(&mut self, key: u64, local: ([u8; 4], u16), remote: ([u8; 4], u16)) {
        if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
            st.local = local;
            st.remote = remote;
        }
        self.establish(key);
        self.signal_client(key, pn::bits::CONNECTED);
    }

    /// A stream became established: start watching its socket.
    fn establish(&mut self, key: u64) {
        let port = self.core.port();
        let Some(Conn::Stream(st)) = self.core.conn_mut(key) else {
            return;
        };
        st.phase = Phase::Established;
        let id = st.core;
        let mut watched = true;
        if let Some(sock) = st.sock {
            // READABLE (data, or the client's end of stream) one-shot, armed now; the WRITABLE one is bound when needed
            let r = sys::port_bind_flags(
                port,
                sock,
                signals::READABLE | signals::PEER_CLOSED | signals::WRITE_CLOSED,
                sock_key(key, SOCK_RD),
                rt::abi::port_flags::ONESHOT,
            );
            watched = r.status == 0;
            st.rd_bound = watched;
            st.rd_armed = watched;
        }
        // (a stream whose socket cannot be watched is never heard of again: a shortage now is a failure now)
        if let (false, Some(id)) = (watched, id) {
            self.net.tcp_abort(id);
        }
        self.ready_stream(key);
    }

    /// Watch for room in the client's socket. `false`: it cannot be watched (no room for the binding), and the stream is to be reset.
    fn arm_wr(&mut self, key: u64) -> bool {
        let port = self.core.port();
        let Some(Conn::Stream(st)) = self.core.conn_mut(key) else {
            return true;
        };
        let Some(sock) = st.sock else { return true };
        if st.wr_armed {
            return true;
        }
        let k = sock_key(key, SOCK_WR);
        let ok = if st.wr_bound {
            sys::port_rearm(port, k).status == 0
        } else {
            let r = sys::port_bind_flags(
                port,
                sock,
                // (WRITE_SHUT: the client shut its read side while the stack waited for room: the room never comes, and the wake finds the write refused and discards)
                signals::WRITABLE | signals::PEER_CLOSED | signals::WRITE_SHUT,
                k,
                rt::abi::port_flags::ONESHOT,
            );
            st.wr_bound = r.status == 0;
            r.status == 0
        };
        st.wr_armed = ok;
        ok
    }

    /// Watch for more from the client's socket (`false`: as `arm_wr`).
    fn arm_rd(&mut self, key: u64) -> bool {
        let port = self.core.port();
        let Some(Conn::Stream(st)) = self.core.conn_mut(key) else {
            return true;
        };
        if st.rd_armed {
            return true;
        }
        st.rd_armed = st.rd_bound && sys::port_rearm(port, sock_key(key, SOCK_RD)).status == 0;
        st.rd_armed
    }

    /// Make room for one stream more in the tables a stream's close or its data path writes to: the drains and the ready queue, for every stream
    /// channel and every drain there is. `NoMemory` changes no row.
    fn room_for_stream(&mut self) -> Result<(), NoMemory> {
        let n = self.stream_conns + self.draining.len() + 1;
        self.draining.fit_for(n)?;
        self.drain_keys.fit_for(n)?;
        self.drain_due.fit_for(n)?;
        self.ready.fit_for(n)?;
        self.queued.fit_for(n)
    }

    /// Put the stream of `key` in the ready queue (a key of no stream and no drain has nothing to move). Never allocates: `room_for_stream`.
    fn ready_stream(&mut self, key: u64) {
        let known = matches!(self.core.conn(key), Some(Conn::Stream(_)))
            || self.drain_keys.contains_key(&key);
        if !known || self.queued.contains_key(&key) {
            return;
        }
        self.ready_seq += 1;
        self.queued.insert_reserved(key, self.ready_seq).reserved();
        self.ready.insert_reserved(self.ready_seq, key).reserved();
    }

    /// Take `key` out of the ready queue (its stream is gone).
    fn unready(&mut self, key: u64) {
        if let Some(seq) = self.queued.remove(&key) {
            self.ready.remove(&seq);
        }
    }

    /// The streams of the connections that segments have arrived for are ready.
    fn take_ready_conns(&mut self) {
        while let Some(id) = self.net.next_tcp_ready() {
            if let Some(&key) = self.streams.get(&id) {
                self.ready_stream(key);
            }
        }
    }

    /// One pass over the ready streams: at most P of them, moving bytes between the core and the client sockets; one with more to
    /// move goes to the back of the queue. Returns whether anything moved.
    fn pump_streams(&mut self) -> bool {
        let now = sys::clock_get();
        // (copied out: the row is removed below)
        loop {
            let first = self.drain_due.iter().next().copied();
            let Some((t, id)) = first else {
                break;
            };
            if t > now {
                break;
            }
            self.drain_due.remove(&(t, id));
            if let Some(key) = self.draining.get(&id).map(|d| d.key) {
                self.ready_stream(key);
            }
        }
        self.take_ready_conns();
        let mut moved = false;
        for _ in 0..self.ready.len().min(P_STREAMS) {
            let Some((&seq, &key)) = self.ready.first_key_value() else {
                break;
            };
            self.ready.remove(&seq);
            self.queued.remove(&key);
            self.conn_work += 1;
            // (the buffer is lent to the pass: the calls it makes take all of `self`)
            let mut piece = core::mem::take(&mut self.piece);
            moved |= match self.drain_keys.get(&key) {
                Some(&id) => self.pump_draining(id, now, &mut piece),
                None => self.pump_stream(key, &mut piece),
            };
            self.piece = piece;
        }
        moved
    }

    /// Forget a drain and close its socket.
    fn end_drain(&mut self, id: ConnId) {
        if let Some(d) = self.draining.remove(&id) {
            self.drain_keys.remove(&d.key);
            self.drain_due.remove(&(d.since + DRAIN_TICKS + 1, id));
            self.unready(d.key);
            self.forget_socket(d.sock);
            sys::handle_close(d.sock);
        }
    }

    /// A stream whose owner is gone: move what the client had written, then release the connection as an orphan. One that cannot
    /// go on (its socket cannot be read or watched, or its 20 s are over before the client's end is seen) is reset, so the peer
    /// does not take what it got for the whole stream (NET11).
    fn pump_draining(&mut self, id: ConnId, now: u64, piece: &mut [u8]) -> bool {
        let Some((key, sock, since)) = self.draining.get(&id).map(|d| (d.key, d.sock, d.since))
        else {
            return false;
        };
        let mut done = self.net.tcp_info(id).is_none();
        let mut lost = false;
        if !done && now.saturating_sub(since) > DRAIN_TICKS {
            // (with no room to send, an end that has been there for a while has not been looked for: one byte says)
            let r = sys::socket_read(sock, piece.as_mut_ptr(), 1);
            lost = r.status() != Some(Sys::PeerClosed);
            done = true;
        }
        let mut moved = false;
        // (it reads whenever it is pumped, and does not take over whether the binding was armed: the socket's end can be reported in the
        // same wake as the channel's, to a stream no longer in the table and not yet draining, and that report is not repeated)
        if !done {
            let mut pieces = 0;
            // (with no room, the acknowledgement that makes some puts the stream in the queue again)
            while self.net.tcp_send_space(id) > 0 {
                if pieces == 4 {
                    self.ready_stream(key);
                    break;
                }
                pieces += 1;
                let space = self.net.tcp_send_space(id);
                let r = sys::socket_read(sock, piece.as_mut_ptr(), space.min(piece.len()));
                match r.status() {
                    Some(Sys::Ok) if r.a1 > 0 => {
                        self.net.tcp_write(id, &piece[..r.a1]);
                        moved = true;
                    }
                    Some(Sys::ShouldWait) | Some(Sys::Ok) => {
                        // (harmless on a binding that is armed)
                        lost =
                            sys::port_rearm(self.core.port(), sock_key(key, SOCK_RD)).status != 0;
                        done = lost;
                        break;
                    }
                    // the client's end is gone and empty
                    Some(Sys::PeerClosed) => {
                        done = true;
                        break;
                    }
                    _ => {
                        lost = true;
                        done = true;
                        break;
                    }
                }
            }
        }
        if done {
            if lost {
                self.net.tcp_abort(id);
            } else {
                self.net.tcp_release(id, now_ns());
            }
            self.end_drain(id);
            moved = true;
        }
        moved
    }

    fn pump_stream(&mut self, key: u64, piece: &mut [u8]) -> bool {
        let (id, sock, client_eof, sock_shut, rd_armed, wr_armed) = match self.core.conn(key) {
            Some(Conn::Stream(st)) if st.phase == Phase::Established => match (st.core, st.sock) {
                (Some(id), Some(sock)) => (
                    id,
                    sock,
                    st.client_eof,
                    st.sock_shut,
                    st.rd_armed,
                    st.wr_armed,
                ),
                _ => return false,
            },
            _ => return false,
        };
        let mut moved = false;
        let mut again = false;
        // the receive path: bytes the peer sent, from R into the client's socket (not while its room is being waited for)
        if !wr_armed {
            let mut pieces = 0;
            while self.net.tcp_readable(id) > 0 {
                if pieces == 2 {
                    again = true;
                    break;
                }
                pieces += 1;
                let n = self.net.tcp_peek(id, piece);
                let w = sys::socket_write(sock, piece.as_ptr(), n);
                match w.status() {
                    Some(Sys::Ok) => {
                        self.net.tcp_consume(id, w.a1);
                        moved = true;
                        if w.a1 < n {
                            // (a write is taken in part when the client's room ends inside it (IPK2): the rest waits for the client's read, as a refusal does)
                            self.client_write_wait += 1;
                            if !self.arm_wr(key) {
                                self.net.tcp_abort(id);
                            }
                            break;
                        }
                    }
                    // no room, and a read of the socket by the client would make some (the buffer is full, or the client's quota holds
                    // bytes it has not read): the kernel lowers WRITABLE until that read (NR14), and the binding says when
                    Some(Sys::ShouldWait) => {
                        self.client_write_wait += 1;
                        if !self.arm_wr(key) {
                            self.net.tcp_abort(id);
                        }
                        break;
                    }
                    // no read of this socket will make room: the client's quota is spent and nothing is unread in it (NR14: with bytes unread this is
                    // SHOULD_WAIT), or the kernel's heap or the system's budget refused it. No event of this stream will come (a timer would only
                    // stand in for one): the stream is reset, reason 3 (aborted locally), NET15; the bytes in R, acknowledged or not, go with it (NET18)
                    Some(Sys::NoMemory | Sys::Quota) => {
                        self.client_quota_wait += 1;
                        self.net.tcp_abort(id);
                        moved = true;
                        break;
                    }
                    // the client shut its read side (`shutdown(SHUT_RD)`: the kernel socket's, SC3, OD467): the kernel refuses a write into the end whose peer shut its
                    // write side, and the bytes that arrive after the shutdown are discarded and the connection goes on, as BSD does (S9-SPEC, the amendment of 2026-12-26
                    // (eighth), item 2): consumed from the receive buffer (so the window opens and the peer is not stalled), and not reset
                    Some(Sys::BadState) => {
                        // (the kernel answers BAD_STATE before PEER_CLOSED, so a client that shut its read side and then closed lands here too: with its end gone nobody will ever read,
                        // and what arrives after a close is an RST, as on Linux for data to an orphaned socket that shut its receive side)
                        if sys::object_signals(sock).a1 as u32 & signals::PEER_CLOSED != 0 {
                            self.net.tcp_abort(id);
                            moved = true;
                            break;
                        }
                        self.net.tcp_consume(id, n);
                        moved = true;
                    }
                    _ => {
                        // (BAD_STATE comes before PEER_CLOSED, so a refusal for a shut end is the arm above, which looks at PEER_CLOSED itself; this one is any other refusal) the client closed its socket end: nobody will read: reset
                        self.net.tcp_abort(id);
                        moved = true;
                        break;
                    }
                }
            }
        }
        // the peer's FIN and every byte before it delivered: now the client may read end-of-file (PeerFin went first)
        if !sock_shut && self.net.tcp_eof(id) {
            if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                st.sock_shut = true;
            }
            // the bit first, then the end of the byte stream (a holder that sees the shutdown sees the bit: S9-SPEC 8.5)
            fin_then_shutdown(sock, self.fault_late_fin);
            moved = true;
        }
        // the send path: bytes the client wrote, from its socket into S (not while the socket is being waited for)
        if !client_eof && !rd_armed {
            let mut pieces = 0;
            // (with no room, the acknowledgement that makes some puts the stream in the queue again)
            while self.net.tcp_send_space(id) > 0 {
                if pieces == 2 {
                    again = true;
                    break;
                }
                pieces += 1;
                let want = self.net.tcp_send_space(id).min(piece.len());
                let r = sys::socket_read(sock, piece.as_mut_ptr(), want);
                match r.status() {
                    Some(Sys::Ok) if r.a1 > 0 => {
                        self.net.tcp_write(id, &piece[..r.a1]);
                        moved = true;
                        if r.a1 < want {
                            if !self.arm_rd(key) {
                                self.net.tcp_abort(id);
                            }
                            break;
                        }
                    }
                    Some(Sys::ShouldWait) | Some(Sys::Ok) => {
                        if !self.arm_rd(key) {
                            self.net.tcp_abort(id);
                        }
                        break;
                    }
                    Some(Sys::PeerClosed) => {
                        // the client shut its write side down (or closed): a FIN follows what was written, or an RST if the
                        // client asked for one. What it asked is in force already: its `SetOption` and `Abort` are calls, and a
                        // call that returned was applied, so nothing queued on the channel can change the choice
                        // `SO_LINGER` with a zero time (`LINGER_ABORT`): the descriptor's last close is an RST, not a FIN. A close is the
                        // socket's PEER_CLOSED (a `shutdown(SHUT_WR)` is its WRITE_CLOSED, and a FIN as it always was)
                        let aborting = matches!(self.core.conn(key), Some(Conn::Stream(st)) if st.linger_abort)
                            && sys::object_signals(sock).a1 as u32 & signals::PEER_CLOSED != 0;
                        if aborting {
                            self.net.tcp_abort(id);
                            moved = true;
                            break;
                        }
                        self.net.tcp_shutdown_write(id);
                        if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                            st.client_eof = true;
                        }
                        moved = true;
                        break;
                    }
                    // (the socket cannot be read: no other event would bring the stream back)
                    _ => {
                        self.net.tcp_abort(id);
                        break;
                    }
                }
            }
        }
        // `WatchDrain`: every byte the socket holds has been written into the connection and acknowledged (nothing is shut down by it)
        let watching = matches!(self.core.conn(key), Some(Conn::Stream(st)) if st.watch_drain);
        if watching
            && sys::object_signals(sock).a1 as u32 & signals::READABLE == 0
            && self.net.tcp_info(id).is_none_or(|i| i.unacked == 0)
        {
            if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                st.watch_drain = false;
            }
            let _ = sys::object_signal_peer(sock, 0, pn::bits::DRAINED);
        }
        if again {
            self.ready_stream(key);
        }
        moved
    }

    /// The first time netd has to wake by itself: a timer of the core or the end of a drain (ticks).
    fn first_timer(&self) -> Option<u64> {
        [
            self.net.next_timer().map(|ns| ns.div_ceil(1_000_000)),
            self.drain_due.iter().next().map(|d| d.0),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The configuration went away: every connection is reset and its client told why (reason 4).
    fn reset_all_streams(&mut self) {
        // (the rows are walked by a cursor: aborting a connection changes no row of this table)
        let mut from = core::ops::Bound::Unbounded;
        while let Some((&id, &key)) = self
            .streams
            .range((from, core::ops::Bound::Unbounded))
            .next()
        {
            from = core::ops::Bound::Excluded(id);
            if let Some(Conn::Stream(st)) = self.core.conn_mut(key) {
                st.lost = true;
            }
            self.net.tcp_abort(id);
        }
        self.more = true;
    }
}

impl Service for Netd {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        enum K {
            Listener(Class),
            Service(Class),
            Endpoint(EpId),
            Stream,
            TcpListener(ListenerId),
        }
        let kind = match self.core.conn(key) {
            Some(Conn::Listener(c)) => K::Listener(*c),
            Some(Conn::Service { class }) => K::Service(*class),
            Some(Conn::Endpoint { ep, .. }) => K::Endpoint(*ep),
            Some(Conn::Stream(_)) => K::Stream,
            Some(Conn::TcpListener { lid, .. }) => K::TcpListener(*lid),
            None => return,
        };
        match kind {
            K::Listener(class) => {
                // a forwarded Open: the client's endpoint is the new service connection, in an account of its own
                let ok = proto::file::decode_request(msg)
                    .is_ok_and(|r| r.op == proto::file::op::OPEN && r.payload.is_empty())
                    && hs.len() == 1;
                if !ok {
                    for &h in hs {
                        sys::handle_close(h);
                    }
                    return;
                }
                // no limit of its own on connections or stream bytes: what the pool allows (NET7 as amended, OD411)
                let limits = Limits {
                    conns: u32::MAX,
                    held_bytes: CLIENT_HELD_BYTES,
                    inflight: 16,
                    stream_bytes: u64::MAX,
                    file_bytes: u32::MAX,
                };
                let Ok(account) = self.core.open_account(svc::ROOT, limits) else {
                    sys::handle_close(hs[0]);
                    return;
                };
                // (there is no reply to a forwarded open: a refusal, the account's or the heap's, is the client's end closing)
                if self
                    .core
                    .try_add_conn(hs[0], account, Conn::Service { class })
                    .is_err()
                {
                    sys::handle_close(hs[0]);
                    let _ = self.core.accounts().close(account);
                }
            }
            K::Service(class) => self.open_conn(rq, class, msg, hs),
            K::Endpoint(ep) => self.endpoint_request(rq, ep, msg, hs),
            K::Stream => self.stream_request(rq, msg, hs),
            K::TcpListener(lid) => self.listener_request(rq, lid, msg, hs),
        }
    }

    fn closed(&mut self, conn: Conn) {
        // (`closed` runs after the pass: what it leaves, an event of the core or a refund to put to use, gets one)
        self.more = true;
        match conn {
            Conn::Endpoint { ep, account, .. } => {
                self.net.close(ep);
                self.eps.remove(&ep);
                self.refund(account, ENDPOINT_BYTES);
            }
            Conn::Stream(st) => {
                let key = st.key;
                self.stream_closed(st.into_inner());
                self.stream_conns = self.stream_conns.saturating_sub(1);
                // (unless it drains, it is gone from the ready queue too)
                if !self.drain_keys.contains_key(&key) {
                    self.unready(key);
                }
            }
            // (a listener a holder ended was closed in the core then: its charge went back)
            Conn::TcpListener { shut: true, .. } => {}
            Conn::TcpListener { lid, account, .. } => self.listener_closed(lid, account),
            _ => {}
        }
    }

    fn other_event(&mut self, key: u64, _observed: u32) {
        match key {
            KEY_DOORBELL => {
                // (an edge: nothing is lowered, and the pass that follows looks at the rings)
            }
            KEY_SUP => {
                // handled in `tick` (the channel handle is not kept here)
            }
            k if k & KEY_SOCK != 0 && k >> 63 == 0 => {
                // a one-shot binding on a stream's socket fired (and disarmed itself)
                let skey = (k & !KEY_SOCK) >> 1;
                if let Some(Conn::Stream(st)) = self.core.conn_mut(skey) {
                    if k & 1 == SOCK_RD {
                        st.rd_armed = false;
                    } else {
                        st.wr_armed = false;
                    }
                }
                self.ready_stream(skey);
            }
            _ => {}
        }
        self.more = true;
    }

    /// Now if there is work, else the first timer; with neither, only an event wakes the stack.
    fn next_deadline(&mut self) -> Option<u64> {
        if self.more || !self.ready.is_empty() {
            return Some(sys::clock_get());
        }
        // (the core also says when something of its own waits for a pass)
        let work = self.net.next_deadline().map(|ns| ns.div_ceil(1_000_000));
        [work, self.first_timer()].into_iter().flatten().min()
    }

    fn tick(&mut self) {
        self.wakes += 1;
        self.pump();
    }
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let (Some(ring), Some(rxp), Some(txp), Some(ctl_ch), Some(registry), Some(sup)) = (
        env.handle(Role::NetRing),
        env.handle(Role::NetRxPool),
        env.handle(Role::NetTxPool),
        env.handle(Role::NetCtl),
        env.handle(Role::ServiceRegistry),
        env.handle(Role::ServiceInit),
    ) else {
        return 3;
    };
    let me = sys::process_self().a1 as u64;
    for (vmo, va, pages, perms) in [
        (ring, RING_VA, 2u64, PF_RW),
        (rxp, RX_VA, 64, PF_R),
        (txp, TX_VA, 64, PF_RW),
    ] {
        if sys::process_map(me, vmo, va, 0, pages * 4096, perms).status != 0 {
            return 4;
        }
    }
    let p = sys::port_create();
    if p.status != 0 {
        return 5;
    }
    // The memory budget, read once (KLIM9): Linux's `tcp_mem[2]` of the machine's RAM (3/32), bounded by three quarters of the room this
    // program's job has (a quarter stays for the stack's own heap, its tables and fragmentation). No stand-in figure: a stack that cannot
    // read either has no budget, and ends.
    let (Some(own_job), Ok(machine)) = (env.handle(Role::OwnJob), sys::machine()) else {
        return EXIT_NO_BUDGET;
    };
    // (the limit in force and this job's own use, not `pages_room`: that one moves with what else is committed under the same ancestors, a
    // dead predecessor's pages included, so a restarted stack would start with a smaller pool than the one it replaced; NLIM3)
    let in_force = sys::job_usage(own_job, sys::Reading::PagesInForce);
    let used = sys::job_usage(own_job, sys::Reading::Pages);
    if in_force.status != 0 || used.status != 0 {
        return EXIT_NO_BUDGET;
    }
    let budget = Budget::compute(
        machine.ram_pages.saturating_mul(4096),
        Budget::room_of_pages(Budget::pages_for_budget(in_force.a1 as u64, used.a1 as u64)),
    );
    // The pool: the root account. No count of connections and no limit on a program's own: the stack's streams are bounded by the bytes
    // each charges (OD411, NET7).
    let pool = Limits {
        conns: u32::MAX,
        held_bytes: POOL_HELD_BYTES,
        inflight: 64,
        stream_bytes: budget.pool,
        file_bytes: u32::MAX,
    };
    let mut d = Netd {
        core: Core::new(
            p.a1 as u64,
            pool,
            rt::abi::limits::MAX_MSG_BYTES,
            rt::abi::limits::MAX_MSG_HANDLES,
            30_000,
            rt::service::Frame::Net,
        ),
        net: Net::new([0; 6]),
        // SAFETY: the ring VMO was mapped read-write at `RING_VA` above, and stays mapped while the process runs.
        shm: unsafe { Shm::at(RING_VA as usize) },
        ctl: Some(ctl_ch),
        link: Link::Detached,
        last_generation: 0,
        rx: Pool::rx_posted(),
        tx: Pool::tx_free(),
        tx_free: FreeSlots::new(),
        eps: FMap::new(),
        streams: FMap::new(),
        listeners: FMap::new(),
        stream_conns: 0,
        held: HeldSocks::new(),
        charged: Ledger::new(),
        budget,
        pressure: budget.pressure(),
        parked: pn::Parked::default(),
        heap_refused: false,
        rcv_largest: 0,
        draining: FMap::new(),
        drain_keys: FMap::new(),
        drain_due: FSet::new(),
        ready: FMap::new(),
        queued: FMap::new(),
        ready_seq: 0,
        // (start-up: the buffers the data path and the replies are built in; a stack with no room for them ends)
        piece: {
            let mut v = FVec::new();
            v.try_resize(PIECE, 0).or_abort("netd: the piece buffer");
            v
        },
        reply_buf: FVec::try_with_capacity(REPLY_MAX).or_abort("netd: the reply buffer"),
        event: FVec::try_with_capacity(EVENT_MAX).or_abort("netd: the datagram buffer"),
        arp_rows: FVec::try_with_capacity(pn::limits::ARP_MAX).or_abort("netd: the ARP rows"),
        more: true,
        wakes: 0,
        timer_wakes: 0,
        client_write_wait: 0,
        client_quota_wait: 0,
        conn_work: 0,
        blob: None,
        fault_no_doorbell: env.var(b"FAULT") == Some(&b"no-doorbell"[..]),
        fault_crash: env.var(b"FAULT") == Some(&b"crash-on-magic"[..]),
        fault_late_fin: env.var(b"FAULT") == Some(&b"late-fin"[..]),
        fault_refuse_accept: env.var(b"FAULT") == Some(&b"refuse-accept"[..]),
        fault_caller_gone: env.var(b"FAULT") == Some(&b"caller-gone"[..]),
    };
    d.net.set_tcp_limits(netcore::TcpLimits {
        max_orphans: usize::try_from(budget.max_orphans).unwrap_or(usize::MAX),
        max_tw: usize::try_from(budget.max_tw).unwrap_or(usize::MAX),
    });
    // The frames the core may hold (queued packets, the transmit queue, the loopback queues) are slots of one slab, made now from at most an
    // eighth of the pool and charged to the pool: its arithmetic stays exact, and a datagram storm to neighbours that do not answer cannot grow
    // the stack past its budget. (Startup: a stack with no room for them ends.)
    let Ok(frames) = d
        .net
        .reserve_frames(usize::try_from(budget.frames).unwrap_or(usize::MAX))
    else {
        return EXIT_NO_BUDGET;
    };
    if frames == 0 {
        return EXIT_NO_BUDGET;
    }
    if d.core
        .accounts()
        .charge_stream(svc::ROOT, frames as u64)
        .is_err()
    {
        return EXIT_NO_BUDGET;
    }
    d.note_pool();
    rt::println!("netd: frame slab {frames} bytes (at most an eighth of the pool)");
    d.net.set_conn_bytes(CONN_BYTES as usize);
    rt::println!(
        "netd: pool {} bytes (limit in force {} pages, used {}, ram {} pages), {} orphans, {} TIME-WAIT",
        budget.pool,
        in_force.a1,
        used.a1,
        machine.ram_pages,
        budget.max_orphans,
        budget.max_tw
    );
    // a restart re-applies the interface configuration the previous incarnation left in the blob (no waiting for DHCP)
    if let Some(bv) = env.handle(Role::NetConfigBlob) {
        if sys::process_map(me, bv, BLOB_VA, 0, 4096, PF_RW).status == 0 {
            let b = netblob::Blob {
                base: BLOB_VA as usize,
            };
            if let Some(i) = b.read_iface() {
                d.net.configure(
                    Config {
                        addr: i.addr,
                        mask: i.mask,
                        gateway: i.gateway,
                        dns: i.dns,
                    },
                    now_ns(),
                );
            }
            d.blob = Some(b);
        }
    }
    // the secret that keys initial sequence numbers and ephemeral ports (`netsup` derived it from the system's generator)
    if let Some(hex) = env.var(b"SECRET") {
        let mut key = [0u8; 16];
        let ok = hex.len() == 32
            && hex.chunks(2).zip(key.iter_mut()).all(|(c, k)| {
                let v = |x: u8| (x as char).to_digit(16);
                match (v(c[0]), v(c[1])) {
                    (Some(a), Some(b)) => {
                        *k = (a * 16 + b) as u8;
                        true
                    }
                    _ => false,
                }
            });
        if ok {
            d.net.set_tcp_secret(key);
            rt::println!(
                "netd: tcp secret from {}",
                if env.var(b"SECRET_SRC") == Some(&b"rngd"[..]) {
                    "rngd"
                } else {
                    "stand-in"
                }
            );
        } else {
            rt::println!("netd: WARNING no usable TCP secret in the environment: initial sequence numbers are not secret");
        }
    } else {
        rt::println!("netd: WARNING no TCP secret in the environment: initial sequence numbers are not secret");
    }
    let port = d.core.port();
    // (with no poll, a stack that cannot watch one of these would sleep through it)
    let watched = [
        watch_driver(port, ctl_ch),
        sys::port_bind(port, sup, signals::READABLE, KEY_SUP).status == 0,
    ];
    if watched.iter().any(|ok| !ok) {
        rt::println!("netd: cannot watch its driver and supervisor");
        return NO_WAKE;
    }
    if !d.publish_all(registry) {
        return 6;
    }
    rt::println!("netd: up");
    // the runtime loop, with the supervisor channel and the control channel polled each pass
    loop_with_sup(&mut d, sup)
}

/// `service::run` does not know the supervisor channel: wrap it by polling `sup` from `tick` via a thin adapter.
fn loop_with_sup(d: &mut Netd, sup: u64) -> i32 {
    struct Wrap<'a> {
        d: &'a mut Netd,
        sup: u64,
    }
    impl Service for Wrap<'_> {
        type Conn = Conn;
        fn core(&mut self) -> &mut Core<Conn> {
            self.d.core()
        }
        fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
            self.d.request(rq, msg, hs)
        }
        fn closed(&mut self, conn: Conn) {
            self.d.closed(conn)
        }
        fn other_event(&mut self, key: u64, observed: u32) {
            self.d.other_event(key, observed)
        }
        fn next_deadline(&mut self) -> Option<u64> {
            self.d.next_deadline()
        }
        fn tick(&mut self) {
            self.d.poll_sup(self.sup);
            self.d.tick();
        }
    }
    service::run(&mut Wrap { d, sup })
}
