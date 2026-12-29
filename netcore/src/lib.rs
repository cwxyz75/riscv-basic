//! The network stack's pure core (NET-SPEC section 6): one interface with an address, an ARP cache and its pending
//! queues, UDP and ICMP-echo endpoints, token-bucket rate limits, timers and counters. `no_std`, `falloc` for every table
//! (FA12: every allocation is a `try_*` call that may refuse; an operation that touches several indexes reserves in all of
//! them before it changes any) and a slab of frames ([`slab`]), no `unsafe`, **no clock** (time is an opaque monotonic nanosecond [`Instant`] the caller passes in),
//! no blocking, and every packet is validated before it is used: nothing here allocates in proportion to a value a
//! packet claims (a frame is copied only up to the bytes actually present, at most one MTU).
//!
//! The adapter (`netd`) feeds frames to [`Core::ingress_with`], applies the [`Event`]s as its [`EventSink`] is told them, calls [`Core::egress_with`] to
//! push built frames into free transmit slots through the [`Device`] trait, and sleeps until [`Core::next_deadline`].
#![no_std]
#![forbid(unsafe_code)]

use core::mem::size_of;
use falloc::{FMap, FSet, NoMemory, Reserved};
use netwire::{arp, dhcp, eth, icmp, ipv4, udp, Ip, Mac, WireError, BROADCAST_IP, BROADCAST_MAC};
use slab::{Queue, Slab, ETH, L4, NONE};

pub mod counters;
#[cfg(any(test, feature = "oracle"))]
mod oracle;
mod slab;
pub mod tcp;
pub use counters::Counters;
pub use slab::FRAME_SLOT_BYTES;
pub use tcp::*;

/// A monotonic time in nanoseconds (opaque to the core).
pub type Instant = u64;

pub const MS: Instant = 1_000_000;
pub const SEC: Instant = 1_000_000_000;

pub const MTU: usize = 1500;
/// UDP payload maximum: MTU less the IP and UDP headers.
pub const UDP_MAX: usize = MTU - 20 - 8;
/// ICMP echo data maximum.
pub const ECHO_MAX: usize = MTU - 20 - 8;

/// The neighbour table's size, resolved and resolving entries together (Linux's `gc_thresh3`, which counts the incomplete ones too; NLIM4).
pub const NEIGH_MAX: usize = 1024;
pub const ARP_ENTRY_LIFE: Instant = 60 * SEC;
/// What an unresolved neighbour may hold of queued packets, in bytes of their slots (Linux's `unres_qlen_bytes`, 212,992, counts a packet's
/// `truesize` too): past it the oldest is dropped.
pub const UNRES_QLEN_BYTES: usize = 212_992;
pub const ARP_RETRY: [Instant; 3] = [SEC, SEC, SEC];
pub const ECHO_REPLIES_PER_SEC: u32 = 100;
/// Port unreachables sent as frames in a second, to all peers together (Linux's `icmp_msgs_per_sec`).
pub const UNREACHABLES_PER_SEC: u32 = 1000;
/// The source address of a datagram sent to the loopback network (127.0.0.0/8).
pub const LOOPBACK: Ip = [127, 0, 0, 1];
/// Port unreachables to one peer: a burst of six, then one a second (Linux's `icmp_ratelimit` per peer, NET-SPEC 6.5 as amended on 2026-12-20).
pub const UNREACHABLE_BURST: u64 = 6;
/// The peers whose port-unreachable allowance is remembered: past it the one least recently asked about is forgotten (it starts again with a burst).
pub const PEER_LIMITS_MAX: usize = 1024;
/// The first and last ephemeral ports.
pub const EPHEMERAL: (u16, u16) = (49152, 65535);
/// Frames waiting for transmit slots (Linux's `txqueuelen`, 1000; beyond this, new ones are dropped and counted).
pub const TX_QUEUE_MAX: usize = 1000;

/// The most slots netd's slab has ([`Core::reserve_frames`]): as many as a full transmit queue, both loopback queues and as much again waiting for
/// neighbours.
pub const FRAME_SLOTS_MAX: usize = 4 * TX_QUEUE_MAX;
/// The slots of the device's transmit ring (`netring::SLOTS`, which netd checks): the most frames the device can be holding.
pub const TX_RING_FRAMES: usize = 128;
/// The slots set aside that the queues of packets waiting for a neighbour may not take (D38, OD471), so that silent neighbours cannot fill the
/// slab: a transmit ring's worth for the transmit queue, and as many for each of the two loopback queues (TCP's and UDP's), which every poll
/// empties. 3 × 128 = 384. See [`neighbour_share`].
pub const FRAME_SET_ASIDE: usize = 3 * TX_RING_FRAMES;

/// Of a slab of `slots`, how many the neighbour queues may hold together: all but [`FRAME_SET_ASIDE`], which is never more than half of a small
/// slab. Each neighbour is bounded by [`UNRES_QLEN_BYTES`] besides.
pub const fn neighbour_share(slots: usize) -> usize {
    let half = slots / 2;
    slots
        - if half < FRAME_SET_ASIDE {
            half
        } else {
            FRAME_SET_ASIDE
        }
}

/// Status codes shared with `proto::net` (NET-SPEC 7.1).
pub mod status {
    pub const OK: i32 = 0;
    pub const REFUSED: i32 = 2;
    pub const ADDR_IN_USE: i32 = 3;
    pub const TOO_BIG: i32 = 4;
    pub const NO_ROUTE: i32 = 5;
    pub const QUOTA: i32 = 6;
    pub const NOT_CONFIGURED: i32 = 7;
    pub const NO_BUFFERS: i32 = 8;
    pub const NO_MEMORY: i32 = 17;
}

/// `Notice` codes (NET-SPEC 7.2).
pub mod notice {
    pub const SEND_FAILED: u16 = 1;
    pub const LINK_DOWN: u16 = 2;
    pub const LINK_UP: u16 = 3;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Config {
    pub addr: Ip,
    pub mask: Ip,
    pub gateway: Ip,
    pub dns: Ip,
}

impl Config {
    fn on_link(&self, ip: Ip) -> bool {
        (0..4).all(|i| ip[i] & self.mask[i] == self.addr[i] & self.mask[i])
    }
    fn subnet_broadcast(&self) -> Ip {
        let mut b = [0u8; 4];
        for (i, o) in b.iter_mut().enumerate() {
            *o = self.addr[i] | !self.mask[i];
        }
        b
    }
}

/// The least key of a set (a copy, so that the set is free to change).
fn first<K: Ord + Copy>(set: &FSet<K>) -> Option<K> {
    set.iter().next().copied()
}

/// The least key of a map.
fn first_key<K: Ord + Copy, V>(map: &FMap<K, V>) -> Option<K> {
    map.first_key_value().map(|(&k, _)| k)
}

/// Where to put frames: the transmit side of the driver rings.
pub trait Device {
    /// Hand a complete Ethernet frame (at most 1514 bytes) to the device. False: no free slot, try again later.
    fn tx(&mut self, frame: &[u8]) -> bool;
}

/// An endpoint handle: stable until closed, never reused while live.
pub type EpId = u32;

/// What the stack tells its owner as it happens. A payload is a slice of the frame being processed: the owner encodes it straight into what it
/// sends on, and nothing of it is kept.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event<'a> {
    Deliver {
        ep: EpId,
        src: Ip,
        src_port: u16,
        payload: &'a [u8],
    },
    EchoReply {
        ep: EpId,
        src: Ip,
        seq: u16,
        ttl: u8,
        payload: &'a [u8],
    },
    /// A port unreachable came back for the **connected** UDP endpoint `ep`: its pending error is `ConnRefused` (take it with [`Core::take_udp_error`]).
    /// One event for each, also when the error is already pending, so a watcher bound to the endpoint's bit sees every arrival.
    UdpError { ep: EpId },
    /// `code` is a [`notice`] constant; `cookie` names the send; `detail` is a [`status`] for `SEND_FAILED`.
    Notice {
        ep: EpId,
        code: u16,
        cookie: u32,
        detail: u32,
    },
}

/// Where events go: the owner is told each as it happens, so the core keeps no list of them.
pub trait EventSink {
    fn event(&mut self, e: Event<'_>);
}

/// What the core's passes ask of their owner: its [`Admission`] of passive connections and its [`EventSink`].
pub trait Owner: Admission + EventSink {}

impl<T: Admission + EventSink> Owner for T {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SendError {
    Refused,
    TooBig,
    NoRoute,
    NotConfigured,
    /// The neighbour table is full of neighbours being resolved, or there is no free frame slot (ENOBUFS).
    NoBuffers,
    /// The heap has no room for what the send would queue (ENOMEM).
    NoMemory,
    NoSuchEndpoint,
}

impl SendError {
    pub fn status(self) -> i32 {
        match self {
            SendError::Refused | SendError::NoSuchEndpoint => status::REFUSED,
            SendError::TooBig => status::TOO_BIG,
            SendError::NoRoute => status::NO_ROUTE,
            SendError::NotConfigured => status::NOT_CONFIGURED,
            SendError::NoBuffers => status::NO_BUFFERS,
            SendError::NoMemory => status::NO_MEMORY,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BindError {
    AddrInUse,
    NoPorts,
    /// The heap has no room for the endpoint's rows: nothing was made.
    NoMemory,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Udp { port: u16, addr: Option<Ip> },
    Echo { ident: u16 },
}

struct Endpoint {
    kind: Kind,
    /// May send the limited broadcast and (while unconfigured) from 0.0.0.0.
    privileged: bool,
    /// A UDP endpoint's peer, once connected (`connect_udp`): only its datagrams are delivered.
    remote: Option<(Ip, u16)>,
    /// A port unreachable came back from the peer and `Query` has not taken it.
    refused: bool,
    /// The newest of its packets that wait for a neighbour (a list threaded through the slots), or `NONE`.
    pending: u32,
}

/// What the stack knows of a UDP endpoint, for `Query` (NET-SPEC 7.2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct UdpRecord {
    pub port: u16,
    pub addr: Option<Ip>,
    pub peer: Option<(Ip, u16)>,
    /// A port unreachable is pending (`ConnRefused`).
    pub error: bool,
}

/// One peer's allowance of port unreachables: tokens in nanoseconds (a burst holds `UNREACHABLE_BURST` seconds, one message costs one), and when it was last
/// worked out.
struct PeerLimit {
    tokens: u64,
    stamp: Instant,
}

/// What a UDP or echo endpoint costs the heap: its record, and its row in the port (or identifier) index. The owner adds its own state.
pub const fn endpoint_record_bytes() -> usize {
    svc::fmap_entry_bytes(size_of::<(EpId, Endpoint)>())
        + svc::fmap_entry_bytes(size_of::<(u16, EpId)>())
}

struct ArpEntry {
    mac: Mac,
    expires: Instant,
}

/// A neighbour being resolved: its requests so far, when the next is due, and the packets waiting for it, oldest first.
struct Resolving {
    requests: u8,
    next: Instant,
    queue: Queue,
}

struct Bucket {
    capacity: u32,
    tokens: u32,
    /// The time of the last full second boundary for the refill.
    last: Instant,
}

impl Bucket {
    fn new(per_sec: u32) -> Bucket {
        Bucket {
            capacity: per_sec,
            tokens: per_sec,
            last: 0,
        }
    }
    fn take(&mut self, now: Instant) -> bool {
        if now.saturating_sub(self.last) >= SEC {
            self.last = now;
            self.tokens = self.capacity;
        }
        if self.tokens == 0 {
            return false;
        }
        self.tokens -= 1;
        true
    }
}

/// One interface and everything that hangs on it.
pub struct Core {
    mac: Mac,
    cfg: Option<Config>,
    link: bool,
    /// The resolved neighbours, and the same ordered by when they expire (the front is the next to go: an expired one is popped when the
    /// table is looked at, a full table gives up the soonest).
    arp: FMap<Ip, ArpEntry>,
    arp_expiry: FSet<(Instant, Ip)>,
    /// The neighbours being resolved, and their next request times ordered.
    resolving: FMap<Ip, Resolving>,
    resolve_timers: FSet<(Instant, Ip)>,
    /// The packets waiting for a neighbour: a running count, adjusted at every enqueue and dequeue (never a sum).
    pending_frames: usize,
    neigh_visits: u64,
    /// Every frame held: the transmit queue, the packets waiting for a neighbour and both loopback queues.
    slab: Slab,
    /// The frames built in a slot (each is one copy of its payload in): a test's count.
    #[cfg(any(test, feature = "oracle"))]
    built: u64,
    endpoints: FMap<EpId, Endpoint>,
    /// The UDP endpoint of a port, and the echo endpoint of an ICMP identifier: a datagram finds its endpoint in one look (T332).
    udp_ports: FMap<u16, EpId>,
    idents: FMap<u16, EpId>,
    next_ep: EpId,
    next_port: u16,
    next_ident: u16,
    ip_id: u16,
    outq: Queue,
    echo_bucket: Bucket,
    /// All the port unreachables sent as frames, whoever the peer.
    unreach_bucket: Bucket,
    /// The port-unreachable allowance of each peer, and the same by when each was last used (the front is the one to forget).
    peer_limits: FMap<Ip, PeerLimit>,
    peer_order: FSet<(Instant, Ip)>,
    /// Looks at the endpoint index (one for each datagram received), for the test that the cost does not grow with the endpoints.
    counters: Counters,
    tcp: tcp::Tcp,
}

impl Core {
    pub fn new(mac: Mac) -> Core {
        Core {
            mac,
            cfg: None,
            link: false,
            arp: FMap::new(),
            arp_expiry: FSet::new(),
            resolving: FMap::new(),
            resolve_timers: FSet::new(),
            pending_frames: 0,
            neigh_visits: 0,
            slab: Slab::new(),
            #[cfg(any(test, feature = "oracle"))]
            built: 0,
            endpoints: FMap::new(),
            udp_ports: FMap::new(),
            idents: FMap::new(),
            next_ep: 1,
            next_port: EPHEMERAL.0,
            next_ident: 1,
            ip_id: 1,
            outq: Queue::new(),
            echo_bucket: Bucket::new(ECHO_REPLIES_PER_SEC),
            unreach_bucket: Bucket::new(UNREACHABLES_PER_SEC),
            peer_limits: FMap::new(),
            peer_order: FSet::new(),
            counters: Counters::default(),
            tcp: tcp::Tcp::new(),
        }
    }

    pub fn mac(&self) -> Mac {
        self.mac
    }
    /// The interface's hardware address (learned from the driver at attach).
    pub fn set_mac(&mut self, mac: Mac) {
        self.mac = mac;
    }
    pub fn config(&self) -> Option<Config> {
        self.cfg
    }
    pub fn link_is_up(&self) -> bool {
        self.link
    }
    pub fn counters(&self) -> &Counters {
        &self.counters
    }
    pub fn endpoint_count(&self) -> usize {
        self.endpoints.len()
    }
    /// The resolved neighbours held (an expired one counts until the table is next looked at).
    pub fn arp_len(&self) -> usize {
        self.arp.len()
    }
    /// The neighbours being resolved.
    pub fn resolving_len(&self) -> usize {
        self.resolving.len()
    }
    /// The packets waiting for a neighbour: a running count, `O(1)`.
    pub fn pending_len(&self) -> usize {
        self.pending_frames
    }
    pub fn tx_queue_len(&self) -> usize {
        self.outq.len()
    }
    /// The frames the core holds (the transmit queue, the packets waiting for a neighbour and the loopback queues): a running count, `O(1)`.
    pub fn frames_held(&self) -> usize {
        self.slab.used()
    }
    /// Bound the frames the core holds to what `bytes` pays for, a slot each ([`FRAME_SLOT_BYTES`]); past it a new frame is dropped and counted
    /// (`frame_budget_drops`). The slots are made as they are first needed; the default is no bound.
    pub fn set_frame_budget(&mut self, bytes: usize) {
        self.slab.limit(bytes / FRAME_SLOT_BYTES);
    }
    /// Make the frame slab now: as many slots as `bytes` pays for, at most [`FRAME_SLOTS_MAX`], so that no frame ever allocates. Returns what they
    /// cost the heap (what the owner charges; never more than `bytes`; 0: no slot, a stack that can send nothing).
    pub fn reserve_frames(&mut self, bytes: usize) -> Result<usize, NoMemory> {
        let (slots, cost) = slab::plan(bytes, FRAME_SLOTS_MAX);
        self.slab.reserve(slots)?;
        Ok(cost)
    }
    /// The frames built so far (a test's count: a frame is built once, in its slot, and moved between queues without a copy).
    #[cfg(any(test, feature = "oracle"))]
    #[doc(hidden)]
    pub fn frames_built(&self) -> u64 {
        self.built
    }
    fn note_built(&mut self) {
        #[cfg(any(test, feature = "oracle"))]
        {
            self.built += 1;
        }
    }
    /// Neighbour rows and queued packets read so far by the neighbour table (a test's step count, as `tcp_visits` is).
    pub fn neigh_visits(&self) -> u64 {
        self.neigh_visits
    }
    /// The ARP table as `(ip, mac, age_ms)` for `GetArp`, in address order (a neighbour that has expired is not listed).
    pub fn arp_table(&self, now: Instant) -> impl Iterator<Item = (Ip, Mac, u32)> + '_ {
        self.arp
            .iter()
            .filter(move |(_, e)| e.expires > now)
            .map(move |(&ip, e)| {
                let age = ARP_ENTRY_LIFE.saturating_sub(e.expires.saturating_sub(now)) / MS;
                (ip, e.mac, age.min(u64::from(u32::MAX)) as u32)
            })
    }

    // ---- configuration and link ----

    /// Set the address. A gratuitous ARP announces it once.
    pub fn configure(&mut self, cfg: Config, now: Instant) {
        let changed = self.cfg != Some(cfg);
        self.cfg = Some(cfg);
        if changed && self.link {
            let g = arp::Arp {
                op: arp::OP_REQUEST,
                sha: self.mac,
                spa: cfg.addr,
                tha: [0; 6],
                tpa: cfg.addr,
            };
            self.send_arp(BROADCAST_MAC, &g);
        }
        let _ = now;
    }

    pub fn clear_config(&mut self) {
        self.cfg = None;
        self.arp.clear();
        self.arp_expiry.clear();
        self.drop_resolving();
    }

    /// Forget every neighbour being resolved and what waits for it. Allocates nothing.
    fn drop_resolving(&mut self) {
        while let Some(ip) = first_key(&self.resolving) {
            let Some(mut r) = self.resolving.remove(&ip) else {
                break;
            };
            while let Some(i) = self.slab.pop_front(&mut r.queue) {
                self.account_pending_gone(i);
                self.slab.release(i);
            }
        }
        self.resolve_timers.clear();
    }

    /// Drop every frame of the transmit queue.
    fn drop_outq(&mut self) {
        while let Some(i) = self.slab.pop_front(&mut self.outq) {
            self.slab.release(i);
        }
    }

    /// The link went up or down. Down: everything queued is dropped. Says a `LinkDown`/`LinkUp` notice for every
    /// endpoint.
    pub fn link_with(&mut self, up: bool, sink: &mut dyn EventSink) {
        if self.link == up {
            return;
        }
        self.link = up;
        if !up {
            self.drop_outq();
            self.drop_resolving();
        }
        let code = if up {
            notice::LINK_UP
        } else {
            notice::LINK_DOWN
        };
        for &ep in self.endpoints.keys() {
            sink.event(Event::Notice {
                ep,
                code,
                cookie: 0,
                detail: 0,
            });
        }
    }

    // ---- endpoints ----

    fn port_in_use(&self, port: u16) -> bool {
        self.udp_ports.contains_key(&port)
    }

    /// Bind a UDP endpoint. Port 0 allocates an ephemeral port (scanning from a rotating start so a freed port is not
    /// reused at once). Privilege is the caller's policy (`netd` decides who may bind below 1024); the flag here is for
    /// broadcast and unconfigured-source sends.
    pub fn open_udp(
        &mut self,
        port: u16,
        addr: Option<Ip>,
        privileged: bool,
    ) -> Result<(EpId, u16), BindError> {
        // (room for both rows before anything is chosen or made)
        self.reserve_endpoint(false)
            .map_err(|_| BindError::NoMemory)?;
        let port = if port == 0 {
            let span = u32::from(EPHEMERAL.1 - EPHEMERAL.0) + 1;
            let mut found = None;
            for i in 0..span {
                let p = EPHEMERAL.0 + ((u32::from(self.next_port - EPHEMERAL.0) + i) % span) as u16;
                if !self.port_in_use(p) {
                    found = Some(p);
                    break;
                }
            }
            let p = found.ok_or(BindError::NoPorts)?;
            self.next_port = if p == EPHEMERAL.1 { EPHEMERAL.0 } else { p + 1 };
            p
        } else if self.port_in_use(port) {
            return Err(BindError::AddrInUse);
        } else {
            port
        };
        let id = self.fresh_id();
        self.insert_endpoint(id, Kind::Udp { port, addr }, privileged);
        self.udp_ports.insert_reserved(port, id).reserved();
        Ok((id, port))
    }

    /// Room for one more endpoint in the table and in the index it goes under.
    fn reserve_endpoint(&mut self, echo: bool) -> Result<(), NoMemory> {
        self.endpoints.reserve(1)?;
        if echo {
            self.idents.reserve(1)
        } else {
            self.udp_ports.reserve(1)
        }
    }

    fn insert_endpoint(&mut self, id: EpId, kind: Kind, privileged: bool) {
        self.endpoints
            .insert_reserved(
                id,
                Endpoint {
                    kind,
                    privileged,
                    remote: None,
                    refused: false,
                    pending: NONE,
                },
            )
            .reserved();
    }

    /// Connect a UDP endpoint to one remote address and port, or (`None`) disconnect it (NET-SPEC 6.6). From then on only that peer's datagrams are
    /// delivered; the others are dropped before they are queued and counted (`udp_filtered`). Datagrams already delivered stay with the owner. A pending
    /// error is kept: it belongs to what was sent before.
    pub fn connect_udp(&mut self, ep: EpId, peer: Option<(Ip, u16)>) -> Result<(), SendError> {
        match self.endpoints.get_mut(&ep) {
            Some(e) if matches!(e.kind, Kind::Udp { .. }) => {
                e.remote = peer;
                Ok(())
            }
            _ => Err(SendError::NoSuchEndpoint),
        }
    }

    /// What `Query` answers about a UDP endpoint.
    pub fn udp_record(&self, ep: EpId) -> Option<UdpRecord> {
        match self.endpoints.get(&ep)? {
            Endpoint {
                kind: Kind::Udp { port, addr },
                remote,
                refused,
                ..
            } => Some(UdpRecord {
                port: *port,
                addr: *addr,
                peer: *remote,
                error: *refused,
            }),
            _ => None,
        }
    }

    /// Take a UDP endpoint's pending error (a port unreachable from its peer): whether there was one. Taken once.
    pub fn take_udp_error(&mut self, ep: EpId) -> bool {
        self.endpoints
            .get_mut(&ep)
            .is_some_and(|e| core::mem::take(&mut e.refused))
    }

    /// Peers whose port-unreachable allowance is held.
    pub fn udp_peer_limits(&self) -> usize {
        self.peer_limits.len()
    }

    /// May a port unreachable go to `peer` now (Linux's `inet_peer_xrlim_allow`: a token bucket per peer, a burst of `UNREACHABLE_BURST`, one token a
    /// second)? The table is bounded: a new peer past `PEER_LIMITS_MAX` takes the place of the one used longest ago.
    fn unreachable_allowed(&mut self, peer: Ip, now: Instant) -> bool {
        let cap = UNREACHABLE_BURST * SEC;
        let (mut tokens, old) = match self.peer_limits.get(&peer) {
            Some(l) => (
                (l.tokens + now.saturating_sub(l.stamp)).min(cap),
                Some(l.stamp),
            ),
            None => (cap, None),
        };
        match old {
            Some(stamp) => {
                self.peer_order.remove(&(stamp, peer));
            }
            None => {
                // (a peer that cannot be remembered is told nothing: a limit that forgets is no limit; asked before one is forgotten)
                if self.peer_limits.reserve(1).is_err()
                    || self.peer_order.fit_for(self.peer_limits.len() + 1).is_err()
                {
                    return false;
                }
                if self.peer_limits.len() >= PEER_LIMITS_MAX {
                    if let Some((stamp, oldest)) = first(&self.peer_order) {
                        self.peer_order.remove(&(stamp, oldest));
                        self.peer_limits.remove(&oldest);
                    }
                }
            }
        }
        let allowed = tokens >= SEC;
        if allowed {
            tokens -= SEC;
        }
        let limit = PeerLimit { tokens, stamp: now };
        match self.peer_limits.get_mut(&peer) {
            Some(l) => *l = limit,
            None => self.peer_limits.insert_reserved(peer, limit).reserved(),
        }
        // (the row taken out above, or the room fitted for a new peer)
        self.peer_order.insert_reserved((now, peer)).reserved();
        allowed
    }

    /// An ICMP echo endpoint. Returns its id and the ICMP identifier the core chose (unique among live endpoints).
    pub fn open_echo(&mut self, privileged: bool) -> Result<(EpId, u16), BindError> {
        self.reserve_endpoint(true)
            .map_err(|_| BindError::NoMemory)?;
        let mut ident = None;
        for _ in 0..=u16::MAX {
            let c = self.next_ident;
            self.next_ident = self.next_ident.wrapping_add(1).max(1);
            if !self.idents.contains_key(&c) {
                ident = Some(c);
                break;
            }
        }
        let ident = ident.ok_or(BindError::NoPorts)?;
        let id = self.fresh_id();
        self.insert_endpoint(id, Kind::Echo { ident }, privileged);
        self.idents.insert_reserved(ident, id).reserved();
        Ok((id, ident))
    }

    fn fresh_id(&mut self) -> EpId {
        loop {
            let id = self.next_ep;
            self.next_ep = self.next_ep.wrapping_add(1).max(1);
            if !self.endpoints.contains_key(&id) {
                return id;
            }
        }
    }

    /// Close an endpoint: the port or identifier is free at once and any send still waiting for ARP is forgotten. Allocates nothing.
    pub fn close(&mut self, ep: EpId) {
        let Some(e) = self.endpoints.remove(&ep) else {
            return;
        };
        match e.kind {
            Kind::Udp { port, .. } => {
                self.udp_ports.remove(&port);
            }
            Kind::Echo { ident } => {
                self.idents.remove(&ident);
            }
        }
        // only the closing endpoint's own packets are read: its list, and each packet out of its neighbour's queue
        let mut i = e.pending;
        while i != NONE {
            let (next, ip) = (self.slab.get(i).own_next, self.slab.get(i).hop);
            // (the list goes with the endpoint: the packet names no owner any more)
            self.slab.get_mut(i).owner = None;
            self.remove_pending(ip, i, true);
            i = next;
        }
    }

    /// Take slot `i` out of the queue of the neighbour `ip`, with its place in the counts, and free it. With `forget`, a neighbour
    /// left with nothing queued is forgotten.
    fn remove_pending(&mut self, ip: Ip, i: u32, forget: bool) {
        self.neigh_visits += 1;
        let Some(r) = self.resolving.get_mut(&ip) else {
            return;
        };
        self.slab.unlink(&mut r.queue, i);
        let (empty, next) = (r.queue.is_empty(), r.next);
        self.account_pending_gone(i);
        self.slab.release(i);
        if forget && empty {
            self.resolving.remove(&ip);
            self.resolve_timers.remove(&(next, ip));
        }
    }

    /// The counts and the endpoint's list, for a slot that has left its neighbour's queue.
    fn account_pending_gone(&mut self, i: u32) {
        self.pending_frames -= 1;
        let (owner, prev, next) = {
            let s = self.slab.get(i);
            (s.owner, s.own_prev, s.own_next)
        };
        let Some((ep, _)) = owner else { return };
        match prev {
            NONE => {
                if let Some(e) = self.endpoints.get_mut(&ep) {
                    e.pending = next;
                }
            }
            p => self.slab.get_mut(p).own_next = next,
        }
        if next != NONE {
            self.slab.get_mut(next).own_prev = prev;
        }
    }

    fn endpoint(&self, ep: EpId) -> Option<&Endpoint> {
        self.endpoints.get(&ep)
    }

    // ---- sending ----

    /// Send a UDP datagram from `ep`. Fire and forget: later failures (no route after ARP gives up) come back as a
    /// `Notice` naming `cookie`.
    pub fn send_udp(
        &mut self,
        ep: EpId,
        dst: Ip,
        dst_port: u16,
        payload: &[u8],
        cookie: u32,
        now: Instant,
    ) -> Result<(), SendError> {
        let (port, bound, privileged) = match self.endpoint(ep).map(|e| (e.kind, e.privileged)) {
            Some((Kind::Udp { port, addr }, p)) => (port, addr, p),
            _ => return Err(SendError::NoSuchEndpoint),
        };
        if payload.len() > UDP_MAX {
            return Err(SendError::TooBig);
        }
        // (a destination of 0.0.0.0 port 0 is "the peer this endpoint is connected to": a process that holds a socket another process may have connected elsewhere
        // since asks no question to find out, SKT3; port 0 is not a destination a program can name, as Linux's `EINVAL` has it. None connected: refused)
        let (dst, dst_port) = if dst == [0; 4] && dst_port == 0 {
            match self.endpoint(ep).and_then(|e| e.remote) {
                Some(peer) => peer,
                None => return Err(SendError::Refused),
            }
        } else {
            (dst, dst_port)
        };
        let broadcast =
            dst == BROADCAST_IP || self.cfg.is_some_and(|c| dst == c.subnet_broadcast());
        if broadcast && !privileged {
            return Err(SendError::Refused);
        }
        let src = match self.cfg {
            // a datagram to 127.x is from 127.0.0.1, as Linux routes it (the peer of a connected endpoint is the address it was sent to)
            Some(_) if dst[0] == 127 && bound.is_none() => LOOPBACK,
            Some(_) if dst[0] == 127 => bound.unwrap_or(LOOPBACK),
            Some(c) => c.addr,
            None if privileged && dst == BROADCAST_IP => [0; 4],
            None => return Err(SendError::NotConfigured),
        };
        // a datagram to ourselves (our own address or 127.x) is delivered on the next poll and never reaches the device
        let to_self = !broadcast && (dst[0] == 127 || self.cfg.is_some_and(|c| c.addr == dst));
        let len = udp::HEADER + payload.len();
        let write = |b: &mut [u8]| {
            // (the buffer is the datagram's length and the payload fits it: it cannot fail)
            let _ = udp::write(b, src, dst, port, dst_port, payload);
        };
        if to_self {
            return self.loop_udp(src, dst, len, write);
        }
        self.send_ip(
            (ep, cookie),
            src,
            dst,
            ipv4::PROTO_UDP,
            len,
            write,
            broadcast,
            now,
        )
    }

    /// Queue a datagram to ourselves on the UDP loopback queue, built in its slot.
    fn loop_udp(
        &mut self,
        src: Ip,
        dst: Ip,
        len: usize,
        write: impl FnOnce(&mut [u8]),
    ) -> Result<(), SendError> {
        if self.tcp.udp_loop.len() >= tcp::LOOPBACK_QUEUE {
            self.counters.tcp_loopback_dropped += 1;
            return Ok(());
        }
        let Some(i) = self.packet_slot(src, dst, ipv4::PROTO_UDP, len, write) else {
            self.counters.frame_budget_drops += 1;
            return Err(SendError::NoBuffers);
        };
        self.slab.push_back(&mut self.tcp.udp_loop, i);
        Ok(())
    }

    /// Send an ICMP echo request from an echo endpoint (the identifier is the endpoint's).
    pub fn send_echo(
        &mut self,
        ep: EpId,
        dst: Ip,
        seq: u16,
        payload: &[u8],
        cookie: u32,
        now: Instant,
    ) -> Result<(), SendError> {
        let ident = match self.endpoint(ep).map(|e| e.kind) {
            Some(Kind::Echo { ident }) => ident,
            _ => return Err(SendError::NoSuchEndpoint),
        };
        if payload.len() > ECHO_MAX {
            return Err(SendError::TooBig);
        }
        let src = self.cfg.ok_or(SendError::NotConfigured)?.addr;
        self.send_ip(
            (ep, cookie),
            src,
            dst,
            ipv4::PROTO_ICMP,
            icmp::HEADER + payload.len(),
            |b| {
                let _ = icmp::write_echo(b, false, ident, seq, payload);
            },
            false,
            now,
        )
    }

    /// Send a transport message of `len` bytes, which `write` writes, to `dst`: broadcast, or to the next hop.
    #[allow(clippy::too_many_arguments)]
    fn send_ip(
        &mut self,
        cookie: (EpId, u32),
        src: Ip,
        dst: Ip,
        proto: u8,
        len: usize,
        write: impl FnOnce(&mut [u8]),
        broadcast: bool,
        now: Instant,
    ) -> Result<(), SendError> {
        if broadcast {
            return if self.queue_ip(BROADCAST_MAC, src, dst, proto, len, write) {
                Ok(())
            } else {
                Err(SendError::NoBuffers)
            };
        }
        let cfg = self.cfg.ok_or(SendError::NotConfigured)?;
        let next_hop = if cfg.on_link(dst) {
            dst
        } else if cfg.gateway != [0; 4] {
            cfg.gateway
        } else {
            return Err(SendError::NoRoute);
        };
        self.route(next_hop, src, dst, proto, len, write, Some(cookie), now)
    }

    /// A slot holding an IPv4 packet of `len` transport bytes, built in place: the header, and what `write` puts after it. The Ethernet header
    /// is written when the frame goes to a queue for the wire. `None`: no free slot.
    fn packet_slot(
        &mut self,
        src: Ip,
        dst: Ip,
        proto: u8,
        len: usize,
        write: impl FnOnce(&mut [u8]),
    ) -> Option<u32> {
        let i = self.slab.alloc(L4 + len)?;
        let id = self.ip_id;
        self.ip_id = self.ip_id.wrapping_add(1);
        let h = ipv4::Header {
            tos: 0,
            id,
            flags_frag: ipv4::FLAG_DF,
            ttl: 64,
            proto,
            src,
            dst,
        };
        let data = &mut self.slab.get_mut(i).data;
        let _ = ipv4::write_header(&mut data[ETH..L4 + len], &h, len);
        write(&mut data[L4..L4 + len]);
        self.note_built();
        Some(i)
    }

    /// May a frame of `len` bytes go on the transmit queue? A refusal is counted.
    fn tx_open(&mut self, len: usize) -> bool {
        if !self.link {
            self.counters.tx_link_down += 1;
        } else if self.outq.len() >= TX_QUEUE_MAX {
            self.counters.tx_queue_full += 1;
        } else if len > eth::FRAME_MAX {
            self.counters.tx_too_big += 1;
        } else {
            return true;
        }
        false
    }

    /// The slot's Ethernet header and padding, and onto the transmit queue.
    fn finish_frame(&mut self, i: u32, dst: Mac, ethertype: u16) {
        let s = self.slab.get_mut(i);
        // (a short frame is padded to the minimum: the slot's bytes past what was written are zero or are zeroed here)
        let used = usize::from(s.len);
        if used < 60 {
            s.data[used..60].fill(0);
            s.len = 60;
        }
        let _ = eth::write_header(&mut s.data, dst, self.mac, ethertype);
        self.slab.push_back(&mut self.outq, i);
    }

    /// Put an IP packet on the transmit queue for `mac`. `false` only when there is no free slot (the other refusals are a device queue's,
    /// counted and said to nobody).
    fn queue_ip(
        &mut self,
        mac: Mac,
        src: Ip,
        dst: Ip,
        proto: u8,
        len: usize,
        write: impl FnOnce(&mut [u8]),
    ) -> bool {
        if !self.tx_open((L4 + len).max(60)) {
            return true;
        }
        let Some(i) = self.packet_slot(src, dst, proto, len, write) else {
            self.counters.frame_budget_drops += 1;
            return false;
        };
        self.finish_frame(i, mac, eth::ETHERTYPE_IPV4);
        true
    }

    /// Deliver an IP packet to the next hop: use the cache, or queue it and start resolving. Everything that can refuse is asked before
    /// anything changes. A refusal (`NoBuffers`: the table is full of neighbours being resolved, or there is no free slot, or the neighbour queues hold their share; `NoMemory`: the
    /// heap has no room for a new neighbour's rows) drops the packet; the transmit queue's own drops are counted and say nothing, as a device
    /// queue's do.
    #[allow(clippy::too_many_arguments)]
    fn route(
        &mut self,
        next_hop: Ip,
        src: Ip,
        dst: Ip,
        proto: u8,
        len: usize,
        write: impl FnOnce(&mut [u8]),
        cookie: Option<(EpId, u32)>,
        now: Instant,
    ) -> Result<(), SendError> {
        if let Some(mac) = self.lookup(next_hop, now) {
            return if self.queue_ip(mac, src, dst, proto, len, write) {
                Ok(())
            } else {
                Err(SendError::NoBuffers)
            };
        }
        let new = !self.resolving.contains_key(&next_hop);
        // a neighbour being resolved counts toward the table as a resolved one does (Linux counts the incomplete ones): a full table gives
        // up the resolved entry that expires soonest, and with none left refuses the new neighbour
        let full = self.arp.len() + self.resolving.len() >= NEIGH_MAX;
        if new && full && self.arp_expiry.is_empty() {
            self.counters.arp_table_full += 1;
            return Err(SendError::NoBuffers);
        }
        if new
            && (self.resolving.reserve(1).is_err()
                || self
                    .resolve_timers
                    .fit_for(self.resolving.len() + 1)
                    .is_err())
        {
            self.counters.arp_no_memory += 1;
            return Err(SendError::NoMemory);
        }
        // a neighbour's queue holds at most `UNRES_QLEN_BYTES` of slots: the oldest packets are dropped to make room for this one
        while let Some(i) = self
            .resolving
            .get(&next_hop)
            .filter(|r| (r.queue.len() + 1) * FRAME_SLOT_BYTES > UNRES_QLEN_BYTES)
            .and_then(|r| r.queue.front())
        {
            self.remove_pending(next_hop, i, false);
            self.counters.arp_queue_dropped += 1;
        }
        // the neighbour queues together leave the set-aside to the transmit queue and loopback (a packet dropped above left room for this one)
        let share_full = self.share_full();
        // (a packet dropped above freed its slot, so a refusal here has changed nothing)
        let Some(i) = (!share_full)
            .then(|| self.packet_slot(src, dst, proto, len, write))
            .flatten()
        else {
            self.counters.frame_budget_drops += 1;
            return Err(SendError::NoBuffers);
        };
        if new {
            if full {
                self.evict_soonest();
            }
            self.resolving
                .insert_reserved(
                    next_hop,
                    Resolving {
                        requests: 0,
                        next: now,
                        queue: Queue::new(),
                    },
                )
                .reserved();
            self.resolve_timers
                .insert_reserved((now, next_hop))
                .reserved();
        }
        let Some(r) = self.resolving.get_mut(&next_hop) else {
            self.slab.release(i);
            return Ok(()); // (cannot happen: the neighbour is there, made above)
        };
        let first = r.requests == 0;
        self.slab.push_back(&mut r.queue, i);
        let s = self.slab.get_mut(i);
        s.hop = next_hop;
        s.owner = cookie;
        if let Some((ep, _)) = cookie {
            if let Some(e) = self.endpoints.get_mut(&ep) {
                let head = core::mem::replace(&mut e.pending, i);
                self.slab.get_mut(i).own_next = head;
                if head != NONE {
                    self.slab.get_mut(head).own_prev = i;
                }
            }
        }
        self.pending_frames += 1;
        if first {
            self.arp_request(next_hop, now);
        }
        Ok(())
    }

    /// Do the packets waiting for neighbours hold all of their share of the slab ([`neighbour_share`])?
    fn share_full(&self) -> bool {
        self.pending_frames >= neighbour_share(self.slab.limit_slots())
    }

    /// Give up the resolved neighbour that expires soonest. False when there is none.
    fn evict_soonest(&mut self) -> bool {
        self.neigh_visits += 1;
        let Some((t, ip)) = first(&self.arp_expiry) else {
            return false;
        };
        self.arp_expiry.remove(&(t, ip));
        self.arp.remove(&ip);
        self.counters.arp_evictions += 1;
        true
    }

    /// Send the next ARP request for the neighbour `ip` and set its timer for the one after.
    fn arp_request(&mut self, ip: Ip, now: Instant) {
        let Some(r) = self.resolving.get_mut(&ip) else {
            return;
        };
        let idx = usize::from(r.requests).min(ARP_RETRY.len() - 1);
        r.requests = r.requests.saturating_add(1);
        let old = r.next;
        r.next = now + ARP_RETRY[idx];
        let next = r.next;
        // (the set is fitted for every neighbour: the row taken out leaves room for the one put in)
        self.resolve_timers.remove(&(old, ip));
        self.resolve_timers.insert_reserved((next, ip)).reserved();
        let Some(cfg) = self.cfg else { return };
        let req = arp::Arp {
            op: arp::OP_REQUEST,
            sha: self.mac,
            spa: cfg.addr,
            tha: [0; 6],
            tpa: ip,
        };
        self.counters.arp_requests_sent += 1;
        self.send_arp(BROADCAST_MAC, &req);
    }

    fn send_arp(&mut self, dst: Mac, a: &arp::Arp) {
        if !self.tx_open(60) {
            return;
        }
        let Some(i) = self.slab.alloc(ETH + arp::LEN) else {
            self.counters.frame_budget_drops += 1;
            return;
        };
        let _ = arp::write(&mut self.slab.get_mut(i).data[ETH..], a);
        self.note_built();
        self.finish_frame(i, dst, eth::ETHERTYPE_ARP);
    }

    // ---- the ARP cache ----

    /// Pop the neighbours that have expired from the front of the expiry order (each costs one visit; the rest of the table is not read).
    fn expire_neighbours(&mut self, now: Instant) {
        while let Some((t, ip)) = first(&self.arp_expiry) {
            if t > now {
                break;
            }
            self.arp_expiry.remove(&(t, ip));
            self.arp.remove(&ip);
            self.neigh_visits += 1;
        }
    }

    fn lookup(&mut self, ip: Ip, now: Instant) -> Option<Mac> {
        self.expire_neighbours(now);
        self.neigh_visits += 1;
        self.arp.get(&ip).map(|e| e.mac)
    }

    fn learn(&mut self, ip: Ip, mac: Mac, now: Instant) {
        let Some(cfg) = self.cfg else {
            return;
        };
        // only addresses on our subnet, never a broadcast or multicast sender
        if !cfg.on_link(ip)
            || ip == [0; 4]
            || ip == BROADCAST_IP
            || ip == cfg.subnet_broadcast()
            || mac[0] & 1 == 1
        {
            return;
        }
        self.expire_neighbours(now);
        self.neigh_visits += 1;
        let expires = now + ARP_ENTRY_LIFE;
        if let Some(e) = self.arp.get_mut(&ip) {
            e.mac = mac;
            let old = core::mem::replace(&mut e.expires, expires);
            self.arp_expiry.remove(&(old, ip));
            self.arp_expiry.insert_reserved((expires, ip)).reserved();
        } else {
            // (room for both rows first: a refusal leaves everything as it was, and what waited is sent when the next answer comes, or
            // fails when its time is up)
            if self.arp.reserve(1).is_err() || self.arp_expiry.fit_for(self.arp.len() + 1).is_err()
            {
                self.counters.arp_no_memory += 1;
                return;
            }
            // (a neighbour that was being resolved becomes a resolved one: it makes room for itself)
            let waiting = self.resolving.remove(&ip);
            if let Some(r) = &waiting {
                self.resolve_timers.remove(&(r.next, ip));
            }
            if self.arp.len() + self.resolving.len() >= NEIGH_MAX && !self.evict_soonest() {
                // (only neighbours being resolved are left, and this is not one of them)
                self.counters.arp_table_full += 1;
                return;
            }
            self.arp
                .insert_reserved(ip, ArpEntry { mac, expires })
                .reserved();
            self.arp_expiry.insert_reserved((expires, ip)).reserved();
            // anything waiting for this address goes out now, oldest first
            if let Some(r) = waiting {
                self.flush(mac, r);
            }
            return;
        }
        // anything waiting for this address goes out now
        if let Some(r) = self.resolving.remove(&ip) {
            self.resolve_timers.remove(&(r.next, ip));
            self.flush(mac, r);
        }
    }

    /// Send what waited for a neighbour that has been resolved: every packet leaves the queue, oldest first, and its place in the counts.
    /// The packets are already in their slots: they move to the transmit queue.
    fn flush(&mut self, mac: Mac, mut r: Resolving) {
        while let Some(i) = self.slab.pop_front(&mut r.queue) {
            self.neigh_visits += 1;
            self.account_pending_gone(i);
            if self.tx_open(usize::from(self.slab.get(i).len).max(60)) {
                self.finish_frame(i, mac, eth::ETHERTYPE_IPV4);
            } else {
                self.slab.release(i);
            }
        }
    }

    // ---- timers and egress ----

    /// The earliest time something needs the core again (a timer, or work that waits for a pass), if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.earliest_with(self.tcp_next_deadline())
    }

    /// The earliest timer (an ARP retry, a TCP timer): what `next_deadline` says when no work waits.
    pub fn next_timer(&self) -> Option<Instant> {
        self.earliest_with(self.tcp_next_timer())
    }

    fn earliest_with(&self, tcp: Option<Instant>) -> Option<Instant> {
        [self.resolve_timers.iter().next().map(|t| t.0), tcp]
            .into_iter()
            .flatten()
            .min()
    }

    /// Run the timers due at `now` (ARP retries; after the third unanswered request the queue is dropped and each
    /// cookie-tagged send gets a `NoRoute` notice), with the owner's admission of passive connections (loopback segments are delivered here).
    pub fn poll_with(&mut self, now: Instant, owner: &mut dyn Owner) {
        // the neighbours whose request is due: another request, or after the last the packets are given up
        while let Some((t, ip)) = first(&self.resolve_timers) {
            if t > now {
                break;
            }
            self.neigh_visits += 1;
            let given_up = self
                .resolving
                .get(&ip)
                .is_none_or(|r| usize::from(r.requests) >= ARP_RETRY.len());
            if !given_up {
                self.arp_request(ip, now);
                continue;
            }
            self.resolve_timers.remove(&(t, ip));
            let Some(mut r) = self.resolving.remove(&ip) else {
                continue;
            };
            self.counters.arp_failed += 1;
            while let Some(i) = self.slab.pop_front(&mut r.queue) {
                self.neigh_visits += 1;
                self.account_pending_gone(i);
                if let Some((ep, cookie)) = self.slab.get(i).owner {
                    owner.event(Event::Notice {
                        ep,
                        code: notice::SEND_FAILED,
                        cookie,
                        detail: status::NO_ROUTE as u32,
                    });
                }
                self.slab.release(i);
            }
        }
        // (after the neighbours: a connection that waits for the share has first pick of the slots a given-up one frees, before any client can)
        self.tcp_poll(now, owner);
    }

    /// Push at most `max` built frames into the device, running the timers first. Returns how many went out.
    pub fn egress_with(
        &mut self,
        dev: &mut impl Device,
        now: Instant,
        max: usize,
        owner: &mut dyn Owner,
    ) -> usize {
        self.poll_with(now, owner);
        let mut sent = 0;
        while sent < max {
            let Some(i) = self.outq.front() else { break };
            if !dev.tx(self.slab.frame(i)) {
                break;
            }
            self.counters.tx_frames += 1;
            self.slab.unlink(&mut self.outq, i);
            self.slab.release(i);
            sent += 1;
        }
        sent
    }

    // ---- receive ----

    /// Process one received frame, with the owner's admission of passive connections (a SYN, and the last ACK of a handshake, ask it for
    /// their bytes). The first failing check drops it and counts exactly one counter (6.3).
    pub fn ingress_with(&mut self, frame: &[u8], now: Instant, owner: &mut dyn Owner) {
        self.counters.rx_frames += 1;
        if !self.link || frame.len() < eth::HEADER {
            self.counters.rx_runt += 1;
            return;
        }
        let Ok(e) = eth::parse(frame) else {
            self.counters.rx_runt += 1;
            return;
        };
        if e.dst != self.mac && e.dst != BROADCAST_MAC {
            self.counters.rx_not_for_us += 1;
            return;
        }
        match e.ethertype {
            eth::ETHERTYPE_ARP => self.rx_arp(e.payload, now),
            eth::ETHERTYPE_IPV4 => {
                self.rx_ipv4(e.src, e.dst == BROADCAST_MAC, e.payload, now, owner)
            }
            _ => self.counters.rx_unknown_ethertype += 1,
        }
    }

    fn rx_arp(&mut self, p: &[u8], now: Instant) {
        let Ok(a) = arp::parse(p) else {
            self.counters.rx_arp_malformed += 1;
            return;
        };
        let Some(cfg) = self.cfg else {
            self.counters.rx_arp_unconfigured += 1;
            return;
        };
        // learn from anything addressed to us, requests and replies alike
        if a.tpa == cfg.addr {
            self.learn(a.spa, a.sha, now);
        }
        if a.op == arp::OP_REQUEST && a.tpa == cfg.addr && a.spa != cfg.addr {
            let reply = arp::Arp {
                op: arp::OP_REPLY,
                sha: self.mac,
                spa: cfg.addr,
                tha: a.sha,
                tpa: a.spa,
            };
            self.counters.arp_replies_sent += 1;
            self.send_arp(a.sha, &reply);
        }
    }

    fn rx_ipv4(
        &mut self,
        src_mac: Mac,
        l2_broadcast: bool,
        p: &[u8],
        now: Instant,
        owner: &mut dyn Owner,
    ) {
        let ip = match ipv4::parse(p) {
            Ok(ip) => ip,
            Err(WireError::BadChecksum) => {
                self.counters.rx_ip_checksum += 1;
                return;
            }
            Err(WireError::Fragment) => {
                self.counters.rx_fragment += 1;
                return;
            }
            Err(_) => {
                self.counters.rx_ip_malformed += 1;
                return;
            }
        };
        let h = ip.header;
        if h.ttl == 0 {
            self.counters.rx_ttl += 1;
            return;
        }
        // a packet from the wire that says it is from the loopback is a lie (the loopback never reaches here: it enters at `rx_udp` from the poll)
        if h.src[0] == 127 {
            self.counters.rx_martian += 1;
            return;
        }
        let accepted = match self.cfg {
            Some(c) => h.dst == c.addr || h.dst == BROADCAST_IP || h.dst == c.subnet_broadcast(),
            // no address yet: only DHCP traffic (UDP to port 68 sent to a broadcast address)
            None => {
                h.proto == ipv4::PROTO_UDP
                    && (h.dst == BROADCAST_IP || l2_broadcast)
                    && ip.payload.get(2..4) == Some(&dhcp::PORT_CLIENT.to_be_bytes()[..])
            }
        };
        if !accepted {
            self.counters.rx_ip_not_for_us += 1;
            return;
        }
        match h.proto {
            ipv4::PROTO_ICMP => self.rx_icmp(src_mac, &h, ip.payload, now, owner),
            ipv4::PROTO_UDP => self.rx_udp(
                src_mac,
                &h,
                &p[..ip.header_len + ip.payload.len()],
                ip.header_len,
                now,
                owner,
            ),
            // the dispatch point for TCP (S9). Until a TCP layer exists a segment is, honestly, an unknown protocol.
            ipv4::PROTO_TCP => self.rx_tcp_segment(&h, ip.payload, now, owner),
            _ => self.counters.rx_unknown_protocol += 1,
        }
    }

    /// A destination-unreachable quotes the start of a packet *we sent*: the IP header and the first 8 bytes of its
    /// payload. Pass it to the transport named by the quoted protocol, which is the only layer that knows what the
    /// quoted ports mean. In S8 the UDP and TCP hooks only count; S9's TCP uses its hook for hard errors (RFC 5927).
    fn rx_icmp_error(&mut self, code: u8, quoted: &[u8], sink: &mut dyn EventSink) {
        let Some(cfg) = self.cfg else {
            return;
        };
        let ihl = usize::from(quoted.first().map_or(0, |b| b & 0x0f)) * 4;
        // the quoted packet must look like one of ours: IPv4, a whole header, our source address, and room for the ports
        let ours = quoted.first().is_some_and(|b| b >> 4 == 4)
            && ihl >= ipv4::HEADER
            && quoted.len() >= ihl + 4
            && (quoted[12..16] == cfg.addr || quoted[12] == 127);
        if !ours {
            self.counters.icmp_error_malformed += 1;
            return;
        }
        let ports = &quoted[ihl..ihl + 4];
        let (src_port, dst_port) = (
            u16::from_be_bytes([ports[0], ports[1]]),
            u16::from_be_bytes([ports[2], ports[3]]),
        );
        let dst: Ip = [quoted[16], quoted[17], quoted[18], quoted[19]];
        match quoted[9] {
            ipv4::PROTO_UDP => self.udp_error(src_port, dst, dst_port, code, sink),
            ipv4::PROTO_TCP => self.tcp_error(src_port, dst, dst_port, code),
            _ => self.counters.icmp_error_other_protocol += 1,
        }
    }

    /// The UDP layer's hook: our datagram from `src_port` to `dst:dst_port` drew an unreachable of `code`.
    /// Only a port unreachable for a **connected** endpoint whose peer is the quoted destination is an error of the endpoint (NET-SPEC 6.5); any other
    /// is counted only.
    fn udp_error(
        &mut self,
        src_port: u16,
        dst: Ip,
        dst_port: u16,
        code: u8,
        sink: &mut dyn EventSink,
    ) {
        self.counters.icmp_error_udp += 1;
        if code != icmp::CODE_PORT_UNREACHABLE {
            return;
        }
        let Some(&ep) = self.udp_ports.get(&src_port) else {
            return;
        };
        if let Some(e) = self.endpoints.get_mut(&ep) {
            if e.remote == Some((dst, dst_port)) {
                e.refused = true;
                sink.event(Event::UdpError { ep });
            }
        }
    }

    /// The TCP layer's hook (S9 fills it in).
    fn tcp_error(&mut self, src_port: u16, dst: Ip, dst_port: u16, _code: u8) {
        self.counters.icmp_error_tcp += 1;
        self.tcp_soft_error(src_port, dst, dst_port);
    }

    fn rx_icmp(
        &mut self,
        src_mac: Mac,
        h: &ipv4::Header,
        body: &[u8],
        now: Instant,
        sink: &mut dyn EventSink,
    ) {
        let m = match icmp::parse(body) {
            Ok(m) => m,
            Err(_) => {
                self.counters.rx_icmp_malformed += 1;
                return;
            }
        };
        match m.kind {
            icmp::TYPE_ECHO_REQUEST => {
                // only unicast to our own address is answered, never a broadcast (no amplification)
                let Some(cfg) = self.cfg else {
                    return;
                };
                if h.dst != cfg.addr || m.body.len() > ECHO_MAX {
                    self.counters.icmp_echo_ignored += 1;
                    return;
                }
                if !self.echo_bucket.take(now) {
                    self.counters.icmp_echo_rate_limited += 1;
                    return;
                }
                let len = icmp::HEADER + m.body.len();
                self.counters.icmp_echo_replies_sent += 1;
                self.queue_ip(src_mac, cfg.addr, h.src, ipv4::PROTO_ICMP, len, |b| {
                    let _ = icmp::write_echo(b, true, m.id, m.seq, m.body);
                });
            }
            icmp::TYPE_ECHO_REPLY => match self.idents.get(&m.id) {
                Some(&ep) => sink.event(Event::EchoReply {
                    ep,
                    src: h.src,
                    seq: m.seq,
                    ttl: h.ttl,
                    payload: m.body,
                }),
                None => self.counters.icmp_unmatched += 1,
            },
            icmp::TYPE_UNREACHABLE => {
                self.counters.icmp_unreachable_received += 1;
                self.rx_icmp_error(m.code, m.body, sink)
            }
            _ => self.counters.icmp_other += 1,
        }
    }

    fn rx_udp(
        &mut self,
        src_mac: Mac,
        h: &ipv4::Header,
        whole: &[u8],
        header_len: usize,
        now: Instant,
        sink: &mut dyn EventSink,
    ) {
        let payload = whole.get(header_len..).unwrap_or(&[]);
        let u = match udp::parse(payload, h.src, h.dst) {
            Ok(u) => u,
            Err(_) => {
                self.counters.rx_udp_malformed += 1;
                return;
            }
        };
        // one look: the endpoint of the port (a port has one), then its own address and peer
        let ep = self.udp_ports.get(&u.dst_port).copied().filter(|&ep| {
            matches!(self.endpoint(ep).map(|e| e.kind), Some(Kind::Udp { addr, .. }) if addr.is_none_or(|a| a == h.dst))
        });
        if let Some(ep) = ep {
            // a connected endpoint takes its peer's datagrams only: the others are dropped here, before they are queued or charged
            if self
                .endpoint(ep)
                .and_then(|e| e.remote)
                .is_some_and(|r| r != (h.src, u.src_port))
            {
                self.counters.udp_filtered += 1;
                return;
            }
            if u.payload.len() > UDP_MAX {
                self.counters.rx_udp_malformed += 1;
                return;
            }
            self.counters.udp_delivered += 1;
            sink.event(Event::Deliver {
                ep,
                src: h.src,
                src_port: u.src_port,
                payload: u.payload,
            });
            return;
        }
        // no endpoint: a port unreachable, rate limited, never for a broadcast destination
        self.counters.udp_no_port += 1;
        let Some(cfg) = self.cfg else {
            return;
        };
        let broadcast = h.dst == BROADCAST_IP || h.dst == cfg.subnet_broadcast();
        if broadcast {
            return;
        }
        let quoted = whole.get(..whole.len().min(header_len + 8)).unwrap_or(&[]);
        // a datagram we sent to ourselves (loopback, or our own address) is refused in the same breath: the error is the sender's, with no frame, so nothing
        // is limited (Linux does not limit the loopback either: a client retrying against a dead local server is refused every time)
        if src_mac == self.mac && (h.src[0] == 127 || cfg.addr == h.src) {
            self.counters.icmp_unreachable_sent += 1;
            self.rx_icmp_error(icmp::CODE_PORT_UNREACHABLE, quoted, sink);
            return;
        }
        // a frame: per peer, and in all (Linux's `icmp_msgs_per_sec`), so that a flood of spoofed sources is no reflector
        if !self.unreach_bucket.take(now) || !self.unreachable_allowed(h.src, now) {
            self.counters.icmp_unreachable_rate_limited += 1;
            return;
        }
        let mut m = [0u8; icmp::HEADER + 28];
        if let Ok(n) = icmp::write_unreachable(&mut m, icmp::CODE_PORT_UNREACHABLE, quoted) {
            self.counters.icmp_unreachable_sent += 1;
            self.queue_ip(src_mac, cfg.addr, h.src, ipv4::PROTO_ICMP, n, |b| {
                b.copy_from_slice(&m[..n]);
            });
        }
    }
}
