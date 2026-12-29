//! The network stack's pure core (NET-SPEC section 6): one interface with an address, an ARP cache and its pending
//! queues, UDP and ICMP-echo endpoints, token-bucket rate limits, timers and counters. `no_std` (plus `alloc` for the
//! bounded tables), no `unsafe`, **no clock** (time is an opaque monotonic nanosecond [`Instant`] the caller passes in),
//! no blocking, and every packet is validated before it is used: nothing here allocates in proportion to a value a
//! packet claims (a frame is copied only up to the bytes actually present, at most one MTU).
//!
//! The adapter (`netd`) feeds frames to [`Core::ingress`], applies the returned [`Event`]s, calls [`Core::egress`] to
//! push built frames into free transmit slots through the [`Device`] trait, and sleeps until [`Core::next_deadline`].
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::mem::size_of;
use netwire::{arp, dhcp, eth, icmp, ipv4, udp, Ip, Mac, WireError, BROADCAST_IP, BROADCAST_MAC};
use room::{tree_room, trees_room};

pub mod counters;
mod room;
pub mod tcp;
pub use counters::Counters;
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
/// What an unresolved neighbour may hold of queued packets, in bytes (Linux's `unres_qlen_bytes`, 212,992): past it the oldest is dropped.
pub const UNRES_QLEN_BYTES: usize = 212_992;
/// What a queued packet costs beyond its length: its record and its two rows (the neighbour's queue and the endpoint index), rounded up to 64.
pub const PENDING_OVERHEAD: usize = (core::mem::size_of::<Pending>()
    + tcp::btree_slot_bytes(core::mem::size_of::<u64>() + core::mem::size_of::<Pending>())
    + tcp::btree_slot_bytes(core::mem::size_of::<(EpId, u64)>() + core::mem::size_of::<Ip>()))
.next_multiple_of(64);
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

/// Where to put frames: the transmit side of the driver rings.
pub trait Device {
    /// Hand a complete Ethernet frame (at most 1514 bytes) to the device. False: no free slot, try again later.
    fn tx(&mut self, frame: &[u8]) -> bool;
}

/// An endpoint handle: stable until closed, never reused while live.
pub type EpId = u32;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Event {
    Deliver {
        ep: EpId,
        src: Ip,
        src_port: u16,
        payload: Vec<u8>,
    },
    EchoReply {
        ep: EpId,
        src: Ip,
        seq: u16,
        ttl: u8,
        payload: Vec<u8>,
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SendError {
    Refused,
    TooBig,
    NoRoute,
    NotConfigured,
    /// The neighbour table is full of neighbours being resolved (ENOBUFS).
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
    tcp::btree_slot_bytes(size_of::<EpId>() + size_of::<Endpoint>())
        + tcp::btree_slot_bytes(size_of::<u16>() + size_of::<EpId>())
}

struct ArpEntry {
    mac: Mac,
    expires: Instant,
}

struct Pending {
    packet: Vec<u8>,
    cookie: Option<(EpId, u32)>,
}

/// A neighbour being resolved: its requests so far, when the next is due, and the packets waiting for it, numbered by a counter that only
/// grows (the oldest is the first), with their lengths summed in `bytes`.
struct Resolving {
    requests: u8,
    next: Instant,
    queue: BTreeMap<u64, Pending>,
    bytes: usize,
}

/// What a frame held in a queue of the core counts against the frame budget: a frame of the transmit queue or a loopback queue is its
/// length; a packet waiting for a neighbour is its length and [`PENDING_OVERHEAD`].
const fn pending_cost(packet_len: usize) -> usize {
    packet_len + PENDING_OVERHEAD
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
    arp: BTreeMap<Ip, ArpEntry>,
    arp_expiry: BTreeSet<(Instant, Ip)>,
    /// The neighbours being resolved, and their next request times ordered.
    resolving: BTreeMap<Ip, Resolving>,
    resolve_timers: BTreeSet<(Instant, Ip)>,
    /// Each queued packet that carries a cookie (a UDP or echo send), by its endpoint and number, with its neighbour: a close reads only these.
    pending_by_ep: BTreeMap<(EpId, u64), Ip>,
    next_seq: u64,
    /// Bytes of every frame the core holds (transmit queue, queued packets with their overhead, both loopback queues), and the packets
    /// waiting for a neighbour: running counts, adjusted at every enqueue and dequeue (never a sum).
    frame_bytes: usize,
    pending_frames: usize,
    frame_budget: usize,
    neigh_visits: u64,
    endpoints: BTreeMap<EpId, Endpoint>,
    /// The UDP endpoint of a port, and the echo endpoint of an ICMP identifier: a datagram finds its endpoint in one look (T332).
    udp_ports: BTreeMap<u16, EpId>,
    idents: BTreeMap<u16, EpId>,
    next_ep: EpId,
    next_port: u16,
    next_ident: u16,
    ip_id: u16,
    outq: VecDeque<Vec<u8>>,
    echo_bucket: Bucket,
    /// All the port unreachables sent as frames, whoever the peer.
    unreach_bucket: Bucket,
    /// The port-unreachable allowance of each peer, and the same by when each was last used (the front is the one to forget).
    peer_limits: BTreeMap<Ip, PeerLimit>,
    peer_order: BTreeSet<(Instant, Ip)>,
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
            arp: BTreeMap::new(),
            arp_expiry: BTreeSet::new(),
            resolving: BTreeMap::new(),
            resolve_timers: BTreeSet::new(),
            pending_by_ep: BTreeMap::new(),
            next_seq: 0,
            frame_bytes: 0,
            pending_frames: 0,
            frame_budget: usize::MAX,
            neigh_visits: 0,
            endpoints: BTreeMap::new(),
            udp_ports: BTreeMap::new(),
            idents: BTreeMap::new(),
            next_ep: 1,
            next_port: EPHEMERAL.0,
            next_ident: 1,
            ip_id: 1,
            outq: VecDeque::new(),
            echo_bucket: Bucket::new(ECHO_REPLIES_PER_SEC),
            unreach_bucket: Bucket::new(UNREACHABLES_PER_SEC),
            peer_limits: BTreeMap::new(),
            peer_order: BTreeSet::new(),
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
    /// The bytes of every frame the core holds (the transmit queue, the packets waiting for a neighbour with their overhead, and the
    /// loopback queues): a running count, `O(1)`.
    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }
    /// Bound the bytes of frames the core holds; past it a new frame is dropped and counted (`frame_budget_drops`). The default is no bound.
    pub fn set_frame_budget(&mut self, bytes: usize) {
        self.frame_budget = bytes;
    }
    /// Neighbour rows and queued packets read so far by the neighbour table (a test's step count, as `tcp_visits` is).
    pub fn neigh_visits(&self) -> u64 {
        self.neigh_visits
    }
    /// The ARP table as `(ip, mac, age_ms)` for `GetArp`, in address order (a neighbour that has expired is not listed).
    pub fn arp_table(&self, now: Instant) -> Vec<(Ip, Mac, u32)> {
        self.arp
            .iter()
            .filter(|(_, e)| e.expires > now)
            .map(|(&ip, e)| {
                let age = ARP_ENTRY_LIFE.saturating_sub(e.expires.saturating_sub(now)) / MS;
                (ip, e.mac, age.min(u64::from(u32::MAX)) as u32)
            })
            .collect()
    }

    /// Is there room for a frame of `bytes` more under the frame budget?
    pub(crate) fn frame_room(&self, bytes: usize) -> bool {
        self.frame_bytes.saturating_add(bytes) <= self.frame_budget
    }

    /// Both running counts against a scan of every queue, and the indices of the neighbour table against what they index (a test's oracle,
    /// as `tcp_check_indices` is; never called by the stack).
    #[doc(hidden)]
    pub fn check_frame_bytes(&self) -> Result<(), String> {
        use alloc::format;
        let mut bytes = self.outq.iter().map(Vec::len).sum::<usize>();
        let mut frames = 0usize;
        let mut rows = 0usize;
        for (ip, r) in &self.resolving {
            let mut sum = 0;
            for (seq, p) in &r.queue {
                sum += p.packet.len();
                frames += 1;
                bytes += pending_cost(p.packet.len());
                if let Some((ep, _)) = p.cookie {
                    rows += 1;
                    if self.pending_by_ep.get(&(ep, *seq)) != Some(ip) {
                        return Err(format!("packet {seq} of {ip:?} has no row of its endpoint"));
                    }
                }
            }
            if sum != r.bytes {
                return Err(format!(
                    "neighbour {ip:?} says {} bytes, holds {sum}",
                    r.bytes
                ));
            }
            if r.queue.is_empty() {
                return Err(format!("neighbour {ip:?} is resolving with nothing queued"));
            }
            if !self.resolve_timers.contains(&(r.next, *ip)) {
                return Err(format!("neighbour {ip:?} has no timer row"));
            }
        }
        if rows != self.pending_by_ep.len() {
            return Err(format!(
                "{} endpoint rows for {rows} packets with a cookie",
                self.pending_by_ep.len()
            ));
        }
        if self.resolve_timers.len() != self.resolving.len() {
            return Err(format!(
                "{} timer rows for {} neighbours",
                self.resolve_timers.len(),
                self.resolving.len()
            ));
        }
        if self.arp_expiry.len() != self.arp.len()
            || self
                .arp
                .iter()
                .any(|(ip, e)| !self.arp_expiry.contains(&(e.expires, *ip)))
        {
            return Err(String::from("the expiry order and the table disagree"));
        }
        bytes += self.tcp_loopback_bytes();
        if frames != self.pending_frames {
            return Err(format!(
                "pending_frames says {}, the queues hold {frames}",
                self.pending_frames
            ));
        }
        if bytes != self.frame_bytes {
            return Err(format!(
                "frame_bytes says {}, the queues hold {bytes}",
                self.frame_bytes
            ));
        }
        Ok(())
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

    /// Forget every neighbour being resolved and what waits for it.
    fn drop_resolving(&mut self) {
        let held: usize = self
            .resolving
            .values()
            .flat_map(|r| r.queue.values())
            .map(|p| pending_cost(p.packet.len()))
            .sum();
        self.frame_bytes -= held;
        self.pending_frames = 0;
        self.resolving.clear();
        self.resolve_timers.clear();
        self.pending_by_ep.clear();
    }

    /// The link went up or down. Down: everything queued is dropped. Returns a `LinkDown`/`LinkUp` notice for every
    /// endpoint.
    pub fn link(&mut self, up: bool) -> Vec<Event> {
        if self.link == up {
            return Vec::new();
        }
        self.link = up;
        if !up {
            self.frame_bytes -= self.outq.iter().map(Vec::len).sum::<usize>();
            self.outq.clear();
            self.drop_resolving();
        }
        let code = if up {
            notice::LINK_UP
        } else {
            notice::LINK_DOWN
        };
        self.endpoints
            .keys()
            .map(|&ep| Event::Notice {
                ep,
                code,
                cookie: 0,
                detail: 0,
            })
            .collect()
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
        self.endpoints.insert(
            id,
            Endpoint {
                kind: Kind::Udp { port, addr },
                privileged,
                remote: None,
                refused: false,
            },
        );
        self.udp_ports.insert(port, id);
        Ok((id, port))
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
            None if self.peer_limits.len() >= PEER_LIMITS_MAX => {
                if let Some(&(stamp, oldest)) = self.peer_order.iter().next() {
                    self.peer_order.remove(&(stamp, oldest));
                    self.peer_limits.remove(&oldest);
                }
            }
            None => {}
        }
        let allowed = tokens >= SEC;
        if allowed {
            tokens -= SEC;
        }
        self.peer_limits
            .insert(peer, PeerLimit { tokens, stamp: now });
        self.peer_order.insert((now, peer));
        allowed
    }

    /// An ICMP echo endpoint. Returns its id and the ICMP identifier the core chose (unique among live endpoints).
    pub fn open_echo(&mut self, privileged: bool) -> Result<(EpId, u16), BindError> {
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
        self.endpoints.insert(
            id,
            Endpoint {
                kind: Kind::Echo { ident },
                privileged,
                remote: None,
                refused: false,
            },
        );
        self.idents.insert(ident, id);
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

    /// Close an endpoint: the port or identifier is free at once and any send still waiting for ARP is forgotten.
    pub fn close(&mut self, ep: EpId) {
        match self.endpoints.remove(&ep).map(|e| e.kind) {
            Some(Kind::Udp { port, .. }) => {
                self.udp_ports.remove(&port);
            }
            Some(Kind::Echo { ident }) => {
                self.idents.remove(&ident);
            }
            None => {}
        }
        // only the closing endpoint's own packets are read: its rows in the index, and each packet in its neighbour's queue
        while let Some((&(_, seq), &ip)) = self.pending_by_ep.range((ep, 0)..=(ep, u64::MAX)).next()
        {
            self.neigh_visits += 1;
            if self.remove_pending(ip, seq).is_none() {
                self.pending_by_ep.remove(&(ep, seq)); // (cannot happen: the row never outlives its packet)
            }
        }
    }

    /// Take packet `seq` out of the queue of the neighbour `ip`, with its row, its bytes and its place in the counts. A neighbour left with
    /// nothing queued is forgotten.
    fn remove_pending(&mut self, ip: Ip, seq: u64) -> Option<Pending> {
        self.neigh_visits += 1;
        let r = self.resolving.get_mut(&ip)?;
        let p = r.queue.remove(&seq)?;
        r.bytes -= p.packet.len();
        let (empty, next) = (r.queue.is_empty(), r.next);
        self.account_pending_gone(seq, &p);
        if empty {
            self.resolving.remove(&ip);
            self.resolve_timers.remove(&(next, ip));
        }
        Some(p)
    }

    /// The counts and the endpoint row of a packet that has left its queue.
    fn account_pending_gone(&mut self, seq: u64, p: &Pending) {
        if let Some((ep, _)) = p.cookie {
            self.pending_by_ep.remove(&(ep, seq));
        }
        self.pending_frames -= 1;
        self.frame_bytes -= pending_cost(p.packet.len());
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
        let mut d = vec![0u8; udp::HEADER + payload.len()];
        let n =
            udp::write(&mut d, src, dst, port, dst_port, payload).map_err(|_| SendError::TooBig)?;
        d.truncate(n);
        self.send_ip(ep, cookie, src, dst, ipv4::PROTO_UDP, d, broadcast, now)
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
        let mut m = vec![0u8; icmp::HEADER + payload.len()];
        let n =
            icmp::write_echo(&mut m, false, ident, seq, payload).map_err(|_| SendError::TooBig)?;
        m.truncate(n);
        self.send_ip(ep, cookie, src, dst, ipv4::PROTO_ICMP, m, false, now)
    }

    #[allow(clippy::too_many_arguments)]
    fn send_ip(
        &mut self,
        ep: EpId,
        cookie: u32,
        src: Ip,
        dst: Ip,
        proto: u8,
        payload: Vec<u8>,
        broadcast: bool,
        now: Instant,
    ) -> Result<(), SendError> {
        // a datagram to ourselves (our own address or 127.x) is delivered on the next poll and never reaches the device
        if proto == ipv4::PROTO_UDP
            && !broadcast
            && (dst[0] == 127 || self.cfg.is_some_and(|c| c.addr == dst))
        {
            if self.tcp.udp_loop.len() >= tcp::LOOPBACK_QUEUE {
                self.counters.tcp_loopback_dropped += 1;
            } else if !self.frame_room(payload.len()) {
                self.counters.frame_budget_drops += 1;
            } else {
                self.frame_bytes += payload.len();
                self.tcp.udp_loop.push_back((src, dst, payload));
            }
            return Ok(());
        }
        let packet = self.ip_packet(src, dst, proto, 64, &payload);
        if broadcast {
            self.queue_frame(BROADCAST_MAC, eth::ETHERTYPE_IPV4, &packet);
            return Ok(());
        }
        let cfg = self.cfg.ok_or(SendError::NotConfigured)?;
        let next_hop = if cfg.on_link(dst) {
            dst
        } else if cfg.gateway != [0; 4] {
            cfg.gateway
        } else {
            return Err(SendError::NoRoute);
        };
        self.route(next_hop, packet, Some((ep, cookie)), now)
    }

    fn ip_packet(&mut self, src: Ip, dst: Ip, proto: u8, ttl: u8, payload: &[u8]) -> Vec<u8> {
        let id = self.ip_id;
        self.ip_id = self.ip_id.wrapping_add(1);
        let h = ipv4::Header {
            tos: 0,
            id,
            flags_frag: ipv4::FLAG_DF,
            ttl,
            proto,
            src,
            dst,
        };
        let mut p = vec![0u8; ipv4::HEADER + payload.len()];
        if ipv4::write_header(&mut p, &h, payload.len()).is_ok() {
            p[ipv4::HEADER..].copy_from_slice(payload);
        }
        p
    }

    /// Deliver an IP packet to the next hop: use the cache, or queue it and start resolving. A refusal (`NoBuffers`: the table is full of
    /// neighbours being resolved; `NoMemory`: the heap has no room for the queued packet's rows) drops the packet; the frame queues' own
    /// drops (the transmit queue, the byte budget) are counted and say nothing, as a device queue's do.
    fn route(
        &mut self,
        next_hop: Ip,
        packet: Vec<u8>,
        cookie: Option<(EpId, u32)>,
        now: Instant,
    ) -> Result<(), SendError> {
        if let Some(mac) = self.lookup(next_hop, now) {
            self.queue_frame(mac, eth::ETHERTYPE_IPV4, &packet);
            return Ok(());
        }
        let cost = pending_cost(packet.len());
        let new = !self.resolving.contains_key(&next_hop);
        // (everything that can refuse is asked before anything changes: a refused send costs the table nothing)
        let room = self.tcp.room;
        let queue_row = size_of::<u64>() + size_of::<Pending>();
        let qlen = self.resolving.get(&next_hop).map_or(0, |r| r.queue.len());
        let enough = tree_room(room, queue_row, qlen)
            && (cookie.is_none()
                || tree_room(
                    room,
                    size_of::<(EpId, u64)>() + size_of::<Ip>(),
                    self.pending_by_ep.len(),
                ))
            && (!new
                || trees_room(
                    room,
                    &[
                        (
                            size_of::<Ip>() + size_of::<Resolving>(),
                            self.resolving.len(),
                        ),
                        (size_of::<(Instant, Ip)>(), self.resolve_timers.len()),
                    ],
                ));
        if !enough {
            self.counters.arp_no_memory += 1;
            return Err(SendError::NoMemory);
        }
        // a neighbour being resolved counts toward the table as a resolved one does (Linux counts the incomplete ones): a full table gives
        // up the resolved entry that expires soonest, and with none left refuses the new neighbour
        let full = self.arp.len() + self.resolving.len() >= NEIGH_MAX;
        if new && full && self.arp_expiry.is_empty() {
            self.counters.arp_table_full += 1;
            return Err(SendError::NoBuffers);
        }
        // the queue holds at most `UNRES_QLEN_BYTES`: the oldest packets are dropped to make room for this one
        while self
            .resolving
            .get(&next_hop)
            .is_some_and(|r| r.bytes + packet.len() > UNRES_QLEN_BYTES && !r.queue.is_empty())
        {
            let Some(seq) = self
                .resolving
                .get(&next_hop)
                .and_then(|r| r.queue.keys().next().copied())
            else {
                break;
            };
            self.remove_pending_keep(next_hop, seq);
            self.counters.arp_queue_dropped += 1;
        }
        if !self.frame_room(cost) {
            self.counters.frame_budget_drops += 1;
            self.forget_if_empty(next_hop);
            return Ok(());
        }
        if new {
            if full {
                self.evict_soonest();
            }
            self.resolving.insert(
                next_hop,
                Resolving {
                    requests: 0,
                    next: now,
                    queue: BTreeMap::new(),
                    bytes: 0,
                },
            );
            self.resolve_timers.insert((now, next_hop));
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let Some(r) = self.resolving.get_mut(&next_hop) else {
            return Ok(()); // (cannot happen: the neighbour is there, made above)
        };
        r.bytes += packet.len();
        let first = r.requests == 0;
        r.queue.insert(seq, Pending { packet, cookie });
        if let Some((ep, _)) = cookie {
            self.pending_by_ep.insert((ep, seq), next_hop);
        }
        self.pending_frames += 1;
        self.frame_bytes += cost;
        if first {
            self.arp_request(next_hop, now);
        }
        Ok(())
    }

    /// Forget a neighbour that has nothing queued.
    fn forget_if_empty(&mut self, ip: Ip) {
        if self.resolving.get(&ip).is_some_and(|r| r.queue.is_empty()) {
            if let Some(r) = self.resolving.remove(&ip) {
                self.resolve_timers.remove(&(r.next, ip));
            }
        }
    }

    /// Give up the resolved neighbour that expires soonest. False when there is none.
    fn evict_soonest(&mut self) -> bool {
        self.neigh_visits += 1;
        let Some((_, ip)) = self.arp_expiry.pop_first() else {
            return false;
        };
        self.arp.remove(&ip);
        self.counters.arp_evictions += 1;
        true
    }

    /// As `remove_pending`, but the neighbour stays even if its queue is left empty (the caller is about to queue another packet).
    fn remove_pending_keep(&mut self, ip: Ip, seq: u64) {
        self.neigh_visits += 1;
        let Some(r) = self.resolving.get_mut(&ip) else {
            return;
        };
        let Some(p) = r.queue.remove(&seq) else {
            return;
        };
        r.bytes -= p.packet.len();
        self.account_pending_gone(seq, &p);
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
        self.resolve_timers.remove(&(old, ip));
        self.resolve_timers.insert((next, ip));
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
        let mut p = [0u8; arp::LEN];
        if arp::write(&mut p, a).is_ok() {
            self.queue_frame(dst, eth::ETHERTYPE_ARP, &p);
        }
    }

    fn queue_frame(&mut self, dst: Mac, ethertype: u16, payload: &[u8]) {
        if !self.link {
            self.counters.tx_link_down += 1;
            return;
        }
        if self.outq.len() >= TX_QUEUE_MAX {
            self.counters.tx_queue_full += 1;
            return;
        }
        let len = (eth::HEADER + payload.len()).max(60);
        if len > eth::FRAME_MAX {
            self.counters.tx_too_big += 1;
            return;
        }
        if !self.frame_room(len) {
            self.counters.frame_budget_drops += 1;
            return;
        }
        let mut f = vec![0u8; len];
        if eth::write_header(&mut f, dst, self.mac, ethertype).is_ok() {
            f[eth::HEADER..eth::HEADER + payload.len()].copy_from_slice(payload);
            self.frame_bytes += len;
            self.outq.push_back(f);
        }
    }

    // ---- the ARP cache ----

    /// Pop the neighbours that have expired from the front of the expiry order (each costs one visit; the rest of the table is not read).
    fn expire_neighbours(&mut self, now: Instant) {
        while let Some(&(t, ip)) = self.arp_expiry.first() {
            if t > now {
                break;
            }
            self.arp_expiry.pop_first();
            self.arp.remove(&ip);
            self.neigh_visits += 1;
        }
    }

    fn lookup(&mut self, ip: Ip, now: Instant) -> Option<Mac> {
        self.expire_neighbours(now);
        self.neigh_visits += 1;
        self.arp.get(&ip).map(|e| e.mac)
    }

    fn learn(&mut self, ip: Ip, mac: Mac, now: Instant) -> Vec<Event> {
        let Some(cfg) = self.cfg else {
            return Vec::new();
        };
        // only addresses on our subnet, never a broadcast or multicast sender
        if !cfg.on_link(ip)
            || ip == [0; 4]
            || ip == BROADCAST_IP
            || ip == cfg.subnet_broadcast()
            || mac[0] & 1 == 1
        {
            return Vec::new();
        }
        self.expire_neighbours(now);
        self.neigh_visits += 1;
        let expires = now + ARP_ENTRY_LIFE;
        if let Some(e) = self.arp.get_mut(&ip) {
            e.mac = mac;
            let old = core::mem::replace(&mut e.expires, expires);
            self.arp_expiry.remove(&(old, ip));
            self.arp_expiry.insert((expires, ip));
        } else {
            // (the heap is asked first: a refusal leaves everything as it was, and what waited is sent when the next answer comes, or
            // fails when its time is up)
            let room = self.tcp.room;
            if !tree_room(
                room,
                size_of::<Ip>() + size_of::<ArpEntry>(),
                self.arp.len(),
            ) || !tree_room(room, size_of::<(Instant, Ip)>(), self.arp_expiry.len())
            {
                self.counters.arp_no_memory += 1;
                return Vec::new();
            }
            // (a neighbour that was being resolved becomes a resolved one: it makes room for itself)
            let waiting = self.resolving.remove(&ip);
            if let Some(r) = &waiting {
                self.resolve_timers.remove(&(r.next, ip));
            }
            if self.arp.len() + self.resolving.len() >= NEIGH_MAX && !self.evict_soonest() {
                // (only neighbours being resolved are left, and this is not one of them)
                self.counters.arp_table_full += 1;
                return Vec::new();
            }
            self.arp.insert(ip, ArpEntry { mac, expires });
            self.arp_expiry.insert((expires, ip));
            // anything waiting for this address goes out now, oldest first
            if let Some(r) = waiting {
                self.flush(mac, r);
            }
            return Vec::new();
        }
        // anything waiting for this address goes out now
        if let Some(r) = self.resolving.remove(&ip) {
            self.resolve_timers.remove(&(r.next, ip));
            self.flush(mac, r);
        }
        Vec::new()
    }

    /// Send what waited for a neighbour that has been resolved: every packet leaves the queue, oldest first, and its place in the counts.
    fn flush(&mut self, mac: Mac, r: Resolving) {
        for (seq, p) in r.queue {
            self.neigh_visits += 1;
            self.account_pending_gone(seq, &p);
            self.queue_frame(mac, eth::ETHERTYPE_IPV4, &p.packet);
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
        [self.resolve_timers.first().map(|t| t.0), tcp]
            .into_iter()
            .flatten()
            .min()
    }

    /// Run the timers due at `now` (ARP retries; after the third unanswered request the queue is dropped and each
    /// cookie-tagged send gets a `NoRoute` notice).
    pub fn poll(&mut self, now: Instant) -> Vec<Event> {
        self.poll_with(now, &mut Unlimited)
    }

    /// `poll` with the owner's admission of passive connections (loopback segments are delivered here).
    pub fn poll_with(&mut self, now: Instant, adm: &mut dyn Admission) -> Vec<Event> {
        let mut events = self.tcp_poll(now, adm);
        // the neighbours whose request is due: another request, or after the last the packets are given up
        while let Some(&(t, ip)) = self.resolve_timers.first() {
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
            self.resolve_timers.pop_first();
            let Some(r) = self.resolving.remove(&ip) else {
                continue;
            };
            self.counters.arp_failed += 1;
            for (seq, p) in r.queue {
                self.neigh_visits += 1;
                self.account_pending_gone(seq, &p);
                if let Some((ep, cookie)) = p.cookie {
                    events.push(Event::Notice {
                        ep,
                        code: notice::SEND_FAILED,
                        cookie,
                        detail: status::NO_ROUTE as u32,
                    });
                }
            }
        }
        events
    }

    /// Push at most `max` built frames into the device, running the timers first. Returns how many went out.
    pub fn egress(
        &mut self,
        dev: &mut impl Device,
        now: Instant,
        max: usize,
    ) -> (usize, Vec<Event>) {
        self.egress_with(dev, now, max, &mut Unlimited)
    }

    /// `egress` with the owner's admission of passive connections (loopback segments are delivered by its timers pass).
    pub fn egress_with(
        &mut self,
        dev: &mut impl Device,
        now: Instant,
        max: usize,
        adm: &mut dyn Admission,
    ) -> (usize, Vec<Event>) {
        let events = self.poll_with(now, adm);
        let mut sent = 0;
        while sent < max {
            let Some(f) = self.outq.front() else { break };
            if !dev.tx(f) {
                break;
            }
            self.counters.tx_frames += 1;
            if let Some(f) = self.outq.pop_front() {
                self.frame_bytes -= f.len();
            }
            // (a queue that has been emptied gives its room back: a burst does not leave a thousand slots held)
            if self.outq.is_empty() && self.outq.capacity() > 64 {
                self.outq = VecDeque::new();
            }
            sent += 1;
        }
        (sent, events)
    }

    // ---- receive ----

    /// Process one received frame. The first failing check drops it and counts exactly one counter (6.3).
    pub fn ingress(&mut self, frame: &[u8], now: Instant) -> Vec<Event> {
        self.ingress_with(frame, now, &mut Unlimited)
    }

    /// `ingress` with the owner's admission of passive connections (a SYN, and the last ACK of a handshake, ask it for their bytes).
    pub fn ingress_with(
        &mut self,
        frame: &[u8],
        now: Instant,
        adm: &mut dyn Admission,
    ) -> Vec<Event> {
        self.counters.rx_frames += 1;
        if !self.link || frame.len() < eth::HEADER {
            self.counters.rx_runt += 1;
            return Vec::new();
        }
        let Ok(e) = eth::parse(frame) else {
            self.counters.rx_runt += 1;
            return Vec::new();
        };
        if e.dst != self.mac && e.dst != BROADCAST_MAC {
            self.counters.rx_not_for_us += 1;
            return Vec::new();
        }
        match e.ethertype {
            eth::ETHERTYPE_ARP => self.rx_arp(e.payload, now),
            eth::ETHERTYPE_IPV4 => self.rx_ipv4(e.src, e.dst == BROADCAST_MAC, e.payload, now, adm),
            _ => {
                self.counters.rx_unknown_ethertype += 1;
                Vec::new()
            }
        }
    }

    fn rx_arp(&mut self, p: &[u8], now: Instant) -> Vec<Event> {
        let Ok(a) = arp::parse(p) else {
            self.counters.rx_arp_malformed += 1;
            return Vec::new();
        };
        let Some(cfg) = self.cfg else {
            self.counters.rx_arp_unconfigured += 1;
            return Vec::new();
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
        Vec::new()
    }

    fn rx_ipv4(
        &mut self,
        src_mac: Mac,
        l2_broadcast: bool,
        p: &[u8],
        now: Instant,
        adm: &mut dyn Admission,
    ) -> Vec<Event> {
        let ip = match ipv4::parse(p) {
            Ok(ip) => ip,
            Err(WireError::BadChecksum) => {
                self.counters.rx_ip_checksum += 1;
                return Vec::new();
            }
            Err(WireError::Fragment) => {
                self.counters.rx_fragment += 1;
                return Vec::new();
            }
            Err(_) => {
                self.counters.rx_ip_malformed += 1;
                return Vec::new();
            }
        };
        let h = ip.header;
        if h.ttl == 0 {
            self.counters.rx_ttl += 1;
            return Vec::new();
        }
        // a packet from the wire that says it is from the loopback is a lie (the loopback never reaches here: it enters at `rx_udp` from the poll)
        if h.src[0] == 127 {
            self.counters.rx_martian += 1;
            return Vec::new();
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
            return Vec::new();
        }
        match h.proto {
            ipv4::PROTO_ICMP => self.rx_icmp(src_mac, &h, ip.payload, now),
            ipv4::PROTO_UDP => self.rx_udp(
                src_mac,
                &h,
                &p[..ip.header_len + ip.payload.len()],
                ip.header_len,
                now,
            ),
            // the dispatch point for TCP (S9). Until a TCP layer exists a segment is, honestly, an unknown protocol.
            ipv4::PROTO_TCP => {
                self.rx_tcp_segment(&h, ip.payload, now, adm);
                Vec::new()
            }
            _ => {
                self.counters.rx_unknown_protocol += 1;
                Vec::new()
            }
        }
    }

    /// A destination-unreachable quotes the start of a packet *we sent*: the IP header and the first 8 bytes of its
    /// payload. Pass it to the transport named by the quoted protocol, which is the only layer that knows what the
    /// quoted ports mean. In S8 the UDP and TCP hooks only count; S9's TCP uses its hook for hard errors (RFC 5927).
    fn rx_icmp_error(&mut self, code: u8, quoted: &[u8]) -> Vec<Event> {
        let Some(cfg) = self.cfg else {
            return Vec::new();
        };
        let ihl = usize::from(quoted.first().map_or(0, |b| b & 0x0f)) * 4;
        // the quoted packet must look like one of ours: IPv4, a whole header, our source address, and room for the ports
        let ours = quoted.first().is_some_and(|b| b >> 4 == 4)
            && ihl >= ipv4::HEADER
            && quoted.len() >= ihl + 4
            && (quoted[12..16] == cfg.addr || quoted[12] == 127);
        if !ours {
            self.counters.icmp_error_malformed += 1;
            return Vec::new();
        }
        let ports = &quoted[ihl..ihl + 4];
        let (src_port, dst_port) = (
            u16::from_be_bytes([ports[0], ports[1]]),
            u16::from_be_bytes([ports[2], ports[3]]),
        );
        let dst: Ip = [quoted[16], quoted[17], quoted[18], quoted[19]];
        match quoted[9] {
            ipv4::PROTO_UDP => self.udp_error(src_port, dst, dst_port, code),
            ipv4::PROTO_TCP => self.tcp_error(src_port, dst, dst_port, code),
            _ => {
                self.counters.icmp_error_other_protocol += 1;
                Vec::new()
            }
        }
    }

    /// The UDP layer's hook: our datagram from `src_port` to `dst:dst_port` drew an unreachable of `code`.
    /// Only a port unreachable for a **connected** endpoint whose peer is the quoted destination is an error of the endpoint (NET-SPEC 6.5); any other
    /// is counted only.
    fn udp_error(&mut self, src_port: u16, dst: Ip, dst_port: u16, code: u8) -> Vec<Event> {
        self.counters.icmp_error_udp += 1;
        if code != icmp::CODE_PORT_UNREACHABLE {
            return Vec::new();
        }
        let Some(&ep) = self.udp_ports.get(&src_port) else {
            return Vec::new();
        };
        match self.endpoints.get_mut(&ep) {
            Some(e) if e.remote == Some((dst, dst_port)) => {
                e.refused = true;
                vec![Event::UdpError { ep }]
            }
            _ => Vec::new(),
        }
    }

    /// The TCP layer's hook (S9 fills it in).
    fn tcp_error(&mut self, src_port: u16, dst: Ip, dst_port: u16, _code: u8) -> Vec<Event> {
        self.counters.icmp_error_tcp += 1;
        self.tcp_soft_error(src_port, dst, dst_port);
        Vec::new()
    }

    fn rx_icmp(&mut self, src_mac: Mac, h: &ipv4::Header, body: &[u8], now: Instant) -> Vec<Event> {
        let m = match icmp::parse(body) {
            Ok(m) => m,
            Err(_) => {
                self.counters.rx_icmp_malformed += 1;
                return Vec::new();
            }
        };
        match m.kind {
            icmp::TYPE_ECHO_REQUEST => {
                // only unicast to our own address is answered, never a broadcast (no amplification)
                let Some(cfg) = self.cfg else {
                    return Vec::new();
                };
                if h.dst != cfg.addr || m.body.len() > ECHO_MAX {
                    self.counters.icmp_echo_ignored += 1;
                    return Vec::new();
                }
                if !self.echo_bucket.take(now) {
                    self.counters.icmp_echo_rate_limited += 1;
                    return Vec::new();
                }
                let mut r = vec![0u8; icmp::HEADER + m.body.len()];
                if let Ok(n) = icmp::write_echo(&mut r, true, m.id, m.seq, m.body) {
                    r.truncate(n);
                    let packet = self.ip_packet(cfg.addr, h.src, ipv4::PROTO_ICMP, 64, &r);
                    self.counters.icmp_echo_replies_sent += 1;
                    self.queue_frame(src_mac, eth::ETHERTYPE_IPV4, &packet);
                }
                Vec::new()
            }
            icmp::TYPE_ECHO_REPLY => {
                let ep = self.idents.get(&m.id).copied();
                match ep {
                    Some(ep) => vec![Event::EchoReply {
                        ep,
                        src: h.src,
                        seq: m.seq,
                        ttl: h.ttl,
                        payload: m.body.to_vec(),
                    }],
                    None => {
                        self.counters.icmp_unmatched += 1;
                        Vec::new()
                    }
                }
            }
            icmp::TYPE_UNREACHABLE => {
                self.counters.icmp_unreachable_received += 1;
                self.rx_icmp_error(m.code, m.body)
            }
            _ => {
                self.counters.icmp_other += 1;
                Vec::new()
            }
        }
    }

    fn rx_udp(
        &mut self,
        src_mac: Mac,
        h: &ipv4::Header,
        whole: &[u8],
        header_len: usize,
        now: Instant,
    ) -> Vec<Event> {
        let payload = whole.get(header_len..).unwrap_or(&[]);
        let u = match udp::parse(payload, h.src, h.dst) {
            Ok(u) => u,
            Err(_) => {
                self.counters.rx_udp_malformed += 1;
                return Vec::new();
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
                return Vec::new();
            }
            if u.payload.len() > UDP_MAX {
                self.counters.rx_udp_malformed += 1;
                return Vec::new();
            }
            self.counters.udp_delivered += 1;
            return vec![Event::Deliver {
                ep,
                src: h.src,
                src_port: u.src_port,
                payload: u.payload.to_vec(),
            }];
        }
        // no endpoint: a port unreachable, rate limited, never for a broadcast destination
        self.counters.udp_no_port += 1;
        let Some(cfg) = self.cfg else {
            return Vec::new();
        };
        let broadcast = h.dst == BROADCAST_IP || h.dst == cfg.subnet_broadcast();
        if broadcast {
            return Vec::new();
        }
        let quoted = whole.get(..whole.len().min(header_len + 8)).unwrap_or(&[]);
        // a datagram we sent to ourselves (loopback, or our own address) is refused in the same breath: the error is the sender's, with no frame, so nothing
        // is limited (Linux does not limit the loopback either: a client retrying against a dead local server is refused every time)
        if src_mac == self.mac && (h.src[0] == 127 || cfg.addr == h.src) {
            self.counters.icmp_unreachable_sent += 1;
            return self.rx_icmp_error(icmp::CODE_PORT_UNREACHABLE, quoted);
        }
        // a frame: per peer, and in all (Linux's `icmp_msgs_per_sec`), so that a flood of spoofed sources is no reflector
        if !self.unreach_bucket.take(now) || !self.unreachable_allowed(h.src, now) {
            self.counters.icmp_unreachable_rate_limited += 1;
            return Vec::new();
        }
        let mut m = [0u8; icmp::HEADER + 28];
        if let Ok(n) = icmp::write_unreachable(&mut m, icmp::CODE_PORT_UNREACHABLE, quoted) {
            let packet = self.ip_packet(cfg.addr, h.src, ipv4::PROTO_ICMP, 64, &m[..n]);
            self.counters.icmp_unreachable_sent += 1;
            self.queue_frame(src_mac, eth::ETHERTYPE_IPV4, &packet);
        }
        Vec::new()
    }
}
