//! The native network protocol (S8, NET-SPEC 7): what a program says to the network stack `netd`. All integers little
//! endian; every decoder is total (no panic on any input, the tests include a mutation fuzz).
//!
//! A **service connection** (from the registry: `/svc/net`, `/svc/net-priv`, `/svc/net-config`) carries request/reply
//! messages with transaction ids; an **endpoint channel** carries the datagram messages. Authority is which name a program's
//! view contains, not an identity: the class of a connection decides which operations and flags it may use.

use crate::{new_buf, rd_u16, rd_u32, Enc};
use falloc::{FMap, FSet, FVec, NoMemory, Reserved};

/// The three classes of authority (NET-SPEC 4.4), one registry name each.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    /// `/svc/net`: info; UDP and echo endpoints on ports 1024 and up; no broadcast, no source 0.0.0.0, no configuration.
    Normal,
    /// `/svc/net-priv`: normal plus any port, limited broadcast and source 0.0.0.0 (while unconfigured).
    Privileged,
    /// `/svc/net-config`: info, the ARP table, the counters, and setting or clearing the address. No endpoints.
    Config,
}

impl Class {
    pub const NAMES: [(&'static [u8], Class); 3] = [
        (b"net", Class::Normal),
        (b"net-priv", Class::Privileged),
        (b"net-config", Class::Config),
    ];
}

pub mod op {
    pub const INFO: u16 = 1;
    pub const OPEN: u16 = 2;
    pub const SET_CONFIG: u16 = 16;
    pub const CLEAR_CONFIG: u16 = 17;
    pub const GET_ARP: u16 = 18;
    pub const GET_STATS: u16 = 19;
}

/// Reply statuses (`i32`). `UNAVAILABLE` is the registry's, not ours.
pub mod status {
    pub const OK: i32 = 0;
    pub const BAD_REQUEST: i32 = 1;
    pub const REFUSED: i32 = 2;
    pub const ADDR_IN_USE: i32 = 3;
    pub const TOO_BIG: i32 = 4;
    pub const NO_ROUTE: i32 = 5;
    pub const QUOTA: i32 = 6;
    pub const NOT_CONFIGURED: i32 = 7;
    pub const NO_BUFFERS: i32 = 8;
    pub const NOT_SUPPORTED: i32 = 9;
    // S9 (stream endpoints, S9-SPEC 8)
    pub const CONN_REFUSED: i32 = 10;
    pub const TIMED_OUT: i32 = 11;
    pub const CONN_RESET: i32 = 12;
    pub const NOT_CONNECTED: i32 = 13;
    pub const ALREADY_CONNECTED: i32 = 14;
    pub const HOST_UNREACHABLE: i32 = 15;
    /// A passed handle is not a usable socket (S9-SPEC 8.3).
    pub const BAD_HANDLE: i32 = 16;
    /// The stack's own heap cannot grow by what the request needs (the stack's job is out of memory): nothing was changed. Not a
    /// quota (`QUOTA`: an account at a limit of its own) and not the stream pool being full (`NO_BUFFERS`).
    pub const NO_MEMORY: i32 = 17;
    /// The connection failed and its error was already taken (by another holder's `SO_ERROR`, or an earlier call): Linux's `ECONNABORTED`.
    pub const ABORTED: i32 = 18;
    /// `Accept` found no connection waiting (another holder of the listener took it): the halves it carried are closed, the bit that says a connection
    /// waits is down, and the caller waits for it to rise (SKT2). Linux's `EAGAIN` for a nonblocking `accept`.
    pub const NONE_WAITING: i32 = 19;
    /// The listener was ended by a holder's `shutdown(SHUT_RD)` (an `Abort` call on its channel, SC3): no connection will come, and every holder's `Accept` gets this, at once.
    /// Linux's `EINVAL` for an `accept` of a socket that is not listening. It is the one status for which a library gives up its listening endpoint.
    pub const NOT_LISTENING: i32 = 20;
}

pub mod kind {
    pub const UDP: u16 = 1;
    pub const ICMP_ECHO: u16 = 2;
    pub const TCP_STREAM: u16 = 3;
    pub const TCP_LISTENER: u16 = 4;
}

/// How the stack sees the `kind` of an `Open`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenKind {
    Udp,
    IcmpEcho,
    TcpStream,
    TcpListener,
    /// Nothing: `BAD_REQUEST`.
    Invalid,
}

pub fn classify_open_kind(k: u16) -> OpenKind {
    match k {
        kind::UDP => OpenKind::Udp,
        kind::ICMP_ECHO => OpenKind::IcmpEcho,
        kind::TCP_STREAM => OpenKind::TcpStream,
        kind::TCP_LISTENER => OpenKind::TcpListener,
        _ => OpenKind::Invalid,
    }
}

/// `oflags` of `Open`.
pub mod oflags {
    /// May send the limited broadcast (privileged only).
    pub const BROADCAST: u32 = 1;
    /// May send from 0.0.0.0 while unconfigured (privileged only).
    pub const SRC_ANY: u32 = 2;
    /// Streams: send segments at once, do not wait to coalesce (S9-SPEC 5.4).
    pub const NODELAY: u32 = 4;
    pub const ALL: u32 = BROADCAST | SRC_ANY | NODELAY;
}

/// Limits in one place (NET-SPEC 7.4, 10; OD406, OD411).
pub mod limits {
    pub const UDP_MAX: usize = 1472;
    /// The lowest port a normal connection may bind.
    pub const FIRST_UNPRIVILEGED_PORT: u16 = 1024;
    /// The most ARP entries `GetArp` returns: the neighbour table's size (`netcore::NEIGH_MAX`, Linux's `gc_thresh3`; a unit test asserts they
    /// are equal). The reply is `4 + 16 * ARP_MAX` bytes, inside `MAX_MSG_BYTES`.
    pub const ARP_MAX: usize = 1024;
    /// Stream buffers, as Linux's sysctls: the send buffer's default (`tcp_wmem[1]`) and the receive buffer's (`tcp_rmem[1]`), the least a
    /// buffer is (`tcp_*mem[0]`), the most an explicit size gets (`wmem_max`, `rmem_max`), and what autotuning may grow a buffer to
    /// (`tcp_wmem[2]`, `tcp_rmem[2]`).
    pub const SND_BUF_DEFAULT: u32 = 16_384;
    pub const RCV_BUF_DEFAULT: u32 = 131_072;
    pub const BUF_MIN: u32 = 4_096;
    pub const BUF_SET_MAX: u32 = 212_992;
    pub const SND_BUF_AUTO_MAX: u32 = 4_194_304;
    pub const RCV_BUF_AUTO_MAX: u32 = 6_291_456;
    /// The largest listen backlog (`net.core.somaxconn`; the accept queue of a listener holds at most this many connections, half-open and
    /// established). A larger one is clamped to it, as Linux clamps `listen`'s argument.
    pub const SOMAXCONN: u32 = 4096;
}

/// The size a stream buffer starts at and the size it may grow to, for the size a client asked for (`Connect` and `Accept`'s `snd_buf` and
/// `rcv_buf`; wire unchanged). 0 is the default, autotuned: `(default, auto_max)`. Anything else is explicit, clamped to
/// `[BUF_MIN, BUF_SET_MAX]` and locked (`SO_SNDBUF` and `SO_RCVBUF`): `(v, v)`.
pub fn buf_plan(asked: u32, default: u32, auto_max: u32) -> (usize, usize) {
    if asked == 0 {
        (default as usize, auto_max as usize)
    } else {
        let v = asked.clamp(limits::BUF_MIN, limits::BUF_SET_MAX) as usize;
        (v, v)
    }
}

/// The send buffer's start and ceiling for what the client asked for (see [`buf_plan`]).
pub fn snd_buf_plan(asked: u32) -> (usize, usize) {
    buf_plan(asked, limits::SND_BUF_DEFAULT, limits::SND_BUF_AUTO_MAX)
}

/// The receive buffer's start and ceiling for what the client asked for (see [`buf_plan`]).
pub fn rcv_buf_plan(asked: u32) -> (usize, usize) {
    buf_plan(asked, limits::RCV_BUF_DEFAULT, limits::RCV_BUF_AUTO_MAX)
}

/// What `setsockopt(SO_SNDBUF | SO_RCVBUF, v)` stores: `v` clamped to `[BUF_MIN, BUF_SET_MAX]` (Linux's `rmem_max` and `wmem_max`), which goes to the
/// stack as the explicit, locked size of the next `connect` or `listen` (a negative `v` is 0 on the way in, and so `BUF_MIN`).
pub fn stored_buf(v: u32) -> u32 {
    v.clamp(limits::BUF_MIN, limits::BUF_SET_MAX)
}

/// What `getsockopt(SO_SNDBUF | SO_RCVBUF)` returns for the value stored (0: never set, so the default): twice the stored value, as Linux's
/// observable doubling.
pub fn reported_buf(stored: u32, default: u32) -> i32 {
    if stored == 0 {
        default as i32
    } else {
        stored.saturating_mul(2).min(i32::MAX as u32) as i32
    }
}

/// What a record in an ordered map or set costs the heap: the node a lone entry of `entry` bytes (key and value) may need (11 entries and 12
/// edges, and its header) is at least 5/11 full, so one record's share is that node over 5, and the nodes above it add at most a fifth;
/// the same figure as `svc::ACCOUNT_BYTES`. Rounded up to a multiple of 8.
pub const fn btree_slot_bytes(entry: usize) -> usize {
    let node = 16 + 11 * entry + 12 * 8;
    let share = node / 5;
    (share + share / 5).div_ceil(8) * 8
}

/// What a charge to an account is rounded up to.
pub const CHARGE_ROUND: usize = 64;

/// `bytes` rounded up to a multiple of [`CHARGE_ROUND`].
pub const fn round_charge(bytes: usize) -> usize {
    bytes.div_ceil(CHARGE_ROUND) * CHARGE_ROUND
}

/// What one socket the stack holds costs its two indexes (`HeldSocks`): a share of the chunks of `held` (koid and peer, 16 bytes) and of `peers`
/// (8 bytes). Part of a stream's `CONN_BYTES`.
pub const HELD_SOCK_BYTES: usize = svc::fmap_entry_bytes(16) + svc::fmap_entry_bytes(8);

/// The sockets the stack holds (S9-SPEC 8.3: a socket may serve one connection only), indexed: `admit` and `forget` each cost a few
/// map operations whatever the number held, so a stack with no count on its connections never walks a list of them.
#[derive(Default)]
pub struct HeldSocks {
    /// Each held socket's koid to its peer's.
    held: FMap<u64, u64>,
    /// The peers of the held sockets.
    peers: FSet<u64>,
    /// Map operations made (a lookup, an insert or a removal each count one): what the step-count tests read.
    #[doc(hidden)]
    pub ops: u64,
}

impl HeldSocks {
    pub fn new() -> HeldSocks {
        HeldSocks::default()
    }

    /// How many sockets are held.
    pub fn len(&self) -> usize {
        self.held.len()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// Hold the socket `koid`, whose peer is `peer`: refused (`Ok(false)`, nothing changes) for a socket already held, the peer of one held, or a
    /// socket whose peer is held; `NoMemory` (nothing changes) if the indexes cannot grow. At most 5 map operations.
    pub fn admit(&mut self, koid: u64, peer: u64) -> Result<bool, NoMemory> {
        self.ops += 3;
        if self.held.contains_key(&koid)
            || self.peers.contains(&koid)
            || self.held.contains_key(&peer)
        {
            return Ok(false);
        }
        // (room in both before either is changed: the two inserts that follow cannot fail)
        self.held.reserve(1)?;
        self.peers.reserve(1)?;
        self.ops += 2;
        self.held.insert_reserved(koid, peer).map(drop).reserved();
        self.peers.insert_reserved(peer).map(drop).reserved();
        Ok(true)
    }

    /// Let go of the socket `koid` (not held: nothing happens). At most 2 map operations; never allocates.
    pub fn forget(&mut self, koid: u64) {
        self.ops += 1;
        if let Some(peer) = self.held.remove(&koid) {
            self.ops += 1;
            self.peers.remove(&peer);
        }
    }

    /// The held sockets and their peers, by koid.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.held.iter().map(|(&k, &p)| (k, p))
    }

    /// The peers of the held sockets, in order.
    pub fn peers(&self) -> impl Iterator<Item = u64> + '_ {
        self.peers.iter().copied()
    }
}

/// Is a passed socket's `shutdown` word (the SOCKET topic's [`abi::info::socket_shutdown`] bits) one the stack may serve (S9-SPEC 8.3, OD464)? A pair made to carry rights
/// (`socket_shutdown::RIGHTS`) is refused, so the stack never meets a rights record: a read of a socket that holds one would deliver or close a handle the stack did not ask for.
/// The two shutdown bits say nothing here (a socket shut before it was sent is judged by the other checks).
pub fn socket_kind_ok(shutdown: u64) -> bool {
    shutdown & abi::info::socket_shutdown::RIGHTS == 0
}

/// The heap one connection's place in [`Parked`] takes: the room `Parked::fit` keeps for it in both indexes. The stack keeps it from the moment it admits
/// the connection, queued on a listener or not, so it is part of what the connection's record is charged (FA13).
pub const PARKED_BYTES_PER_CONN: usize = fit_entry_bytes(core::mem::size_of::<(u32, u64)>())
    + fit_entry_bytes(core::mem::size_of::<(u64, u32)>());

/// The share one entry of `entry` bytes has of the room `FMap::fit_for` keeps: `svc::fmap_entry_bytes`, and the slot the list of chunks and the list
/// of spares may each have grown to beyond what they need (they double).
pub const fn fit_entry_bytes(entry: usize) -> usize {
    let per_chunk = falloc::fmap::chunk_block_bytes(entry) + 2 * falloc::fmap::OUTER_SLOT_BYTES;
    per_chunk.div_ceil(falloc::fmap::CHUNK_SHARE)
}

/// The buffer wants a pool had no room for, each with what it costs: `cheapest` is the one to try first, and when it does not fit nothing
/// dearer does, so no want waits behind one it could pass. Every operation is one or two map steps.
#[derive(Default, Debug)]
pub struct Parked {
    by_id: FMap<u32, u64>,
    by_cost: FSet<(u64, u32)>,
}

impl Parked {
    /// Make room for `n` wants in all, kept until a smaller `n` is asked for: while no more than `n` connections are parked, `park` and
    /// `unpark` allocate nothing, so a want cannot be lost for memory. The owner asks when it makes a connection (the core says a want once).
    /// `NoMemory` changes no want.
    pub fn fit(&mut self, n: usize) -> Result<(), NoMemory> {
        self.by_id.fit_for(n)?;
        self.by_cost.fit_for(n)
    }

    /// `id` waits for `cost` bytes (replacing what it waited for). `NoMemory` (nothing changes, an earlier want of `id` included) if the
    /// indexes cannot grow.
    pub fn park(&mut self, id: u32, cost: u64) -> Result<(), NoMemory> {
        self.by_id.reserve(1)?;
        self.by_cost.reserve(1)?;
        if let Ok(Some(old)) = self.by_id.insert_reserved(id, cost) {
            self.by_cost.remove(&(old, id));
        }
        self.by_cost
            .insert_reserved((cost, id))
            .map(drop)
            .reserved();
        Ok(())
    }
    /// Never allocates.
    pub fn unpark(&mut self, id: u32) {
        if let Some(old) = self.by_id.remove(&id) {
            self.by_cost.remove(&(old, id));
        }
    }
    /// The want that costs least: `(cost, id)`.
    pub fn cheapest(&self) -> Option<(u64, u32)> {
        self.by_cost.iter().next().copied()
    }
    /// The wants, `(id, cost)` by id.
    pub fn iter(&self) -> impl Iterator<Item = (u32, u64)> + '_ {
        self.by_id.iter().map(|(&i, &c)| (i, c))
    }
    /// The wants, `(cost, id)` cheapest first.
    pub fn by_cost(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.by_cost.iter().copied()
    }
    pub fn len(&self) -> usize {
        self.by_id.len()
    }
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

/// The stack's memory for streams, worked out once at start from the machine and the room its job has (KLIM9): Linux's `tcp_mem[2]` (3/32 of
/// RAM) bounded by what the job can hold, and the ceilings of orphans and TIME-WAIT records from RAM (`tcp_init`'s `ehash / 2`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Budget {
    /// The pool `P`: the most the stack's streams may hold in buffers and records.
    pub pool: u64,
    /// The established-hash size: one slot for each 128 KiB of RAM, a power of two.
    pub ehash: u64,
    /// Most connections kept as orphans, and most TIME-WAIT records: `ehash / 2`.
    pub max_orphans: u64,
    pub max_tw: u64,
    /// What the core may hold in frames (queued packets, the transmit queue, the loopback queues): an eighth of the pool, which the stack
    /// charges to the pool at start, so that the pool's arithmetic stays exact and a datagram storm cannot grow it past its budget (NLIM4).
    pub frames: u64,
}

impl Budget {
    /// `ram` bytes of memory in the machine, `room` bytes of the stack's job that it may use (the job's room in pages times 4096, three
    /// quarters of it: a quarter stays for the stack's own heap, tables and fragmentation; see [`Budget::room_of_pages`]).
    pub fn compute(ram: u64, room: u64) -> Budget {
        let pool = (ram / 32 * 3).min(room);
        let ehash = (ram / 131_072).max(1).next_power_of_two();
        Budget {
            pool,
            ehash,
            max_orphans: (ehash / 2).max(1),
            max_tw: (ehash / 2).max(1),
            frames: pool / 8,
        }
    }

    /// The pages the stack's budget is taken from: the limit in force on its job (`pages_in_force`, the smallest `pages` limit along the
    /// job's chain, at most the machine's commit limit) less what the stack's **own** job has used. The job's `pages_room` is not used: it
    /// is the smallest `limit - usage` along the whole chain, so it falls with whatever else is committed under the same ancestors when it
    /// is read, a dead stack's pages not yet given back included, and a restarted stack would read a smaller room than its predecessor and
    /// start with a smaller pool (NLIM3). The limit in force and the stack's own use are the same for every start of the same stack.
    pub fn pages_for_budget(pages_in_force: u64, own_pages_used: u64) -> u64 {
        pages_in_force.saturating_sub(own_pages_used)
    }

    /// The pool's share of a job's room: `pages_room` pages, three quarters of the bytes.
    pub fn room_of_pages(pages_room: u64) -> u64 {
        (u128::from(pages_room) * 4096 * 3 / 4).min(u128::from(u64::MAX)) as u64
    }

    /// The pressure marks of the pool (Linux's `tcp_mem[0..1]`): on above two thirds, off below a half.
    pub fn pressure(&self) -> Pressure {
        Pressure::new(self.pool)
    }
}

/// Memory pressure with hysteresis (Linux's `tcp_mem[1]` and `[0]`): it is on once the pool's use goes above `2P/3` and off again when
/// it falls below `P/2`. While it is on, growth is not granted (a connection's start size still is).
#[derive(Clone, Copy, Debug)]
pub struct Pressure {
    on_above: u64,
    off_below: u64,
    on: bool,
}

impl Pressure {
    pub fn new(pool: u64) -> Pressure {
        Pressure {
            on_above: (u128::from(pool) * 2 / 3) as u64,
            off_below: pool.div_ceil(2),
            on: false,
        }
    }

    /// The pool's use is now `used`: say whether pressure is on.
    pub fn update(&mut self, used: u64) -> bool {
        if self.on {
            if used < self.off_below {
                self.on = false;
            }
        } else if used > self.on_above {
            self.on = true;
        }
        self.on
    }

    pub fn is_on(&self) -> bool {
        self.on
    }
}

/// `netd`'s own counters in a `GetStats` answer (the core's are its `netcore::Counters`, numbered from 0, and the ring's follow them).
pub mod netd_stat {
    /// Times the stack's loop has run its pass: once for each time it woke, and once for each pass it made without sleeping.
    pub const WAKES: u16 = 1000;
    /// The passes that found a timer due (a TCP or ARP timer of the core, or the end of a drain).
    pub const TIMER_WAKES: u16 = 1001;
    /// Connections looked at: each stream pumped, each connection the core ran a timer for or asked for segments.
    pub const CONN_WORK: u16 = 1002;
    /// Gauges of the stream pool (NLIM2): its size `P`, what is charged to it now, whether pressure is on (0 or 1), the most orphans and
    /// TIME-WAIT records kept, and the largest receive buffer any connection has had.
    pub const POOL_BYTES: u16 = 1003;
    pub const POOL_USED: u16 = 1004;
    pub const POOL_PRESSURE: u16 = 1005;
    pub const MAX_ORPHANS: u16 = 1006;
    pub const MAX_TW: u16 = 1007;
    pub const RCV_BUF_LARGEST: u16 = 1008;
    /// Writes into a client's socket that were refused with SHOULD_WAIT or taken in part (the stream waits for the client's read: S9-SPEC 5.15 `client_write_wait`),
    /// and writes refused for quota or memory with nothing unread at the client, which reset the stream (reason 3; `client_quota_wait`).
    pub const CLIENT_WRITE_WAIT: u16 = 1009;
    pub const CLIENT_QUOTA_WAIT: u16 = 1010;
}

pub const REQUEST_HEADER: usize = 8;
pub const REPLY_HEADER: usize = 8;

/// A decoded service request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Info,
    Open {
        kind: u16,
        local_port: u16,
        local_addr: [u8; 4],
        oflags: u32,
        /// A TCP listener's backlog (netd clamps it to `[1, limits::SOMAXCONN]`) and its default buffer sizes, which the connections
        /// it queues are made with (0: the defaults, autotuned; `Connect`'s rule). Zero for every other kind.
        backlog: u32,
        snd_buf: u32,
        rcv_buf: u32,
    },
    SetConfig {
        addr: [u8; 4],
        mask: [u8; 4],
        gateway: [u8; 4],
        dns: [u8; 4],
    },
    ClearConfig,
    GetArp,
    GetStats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed {
    /// The transaction id, if the message had one (so the refusal can name it).
    pub txid: Option<u32>,
}

pub fn encode_request(txid: u32, flags: u16, r: &Request) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_request_into(out, txid, flags, r))
}

/// [`encode_request`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_request_into(
    out: &mut FVec<u8>,
    txid: u32,
    flags: u16,
    r: &Request,
) -> Result<(), NoMemory> {
    let (op, len): (u16, usize) = match r {
        Request::Info => (op::INFO, 0),
        Request::Open { .. } => (op::OPEN, 24),
        Request::SetConfig { .. } => (op::SET_CONFIG, 16),
        Request::ClearConfig => (op::CLEAR_CONFIG, 0),
        Request::GetArp => (op::GET_ARP, 0),
        Request::GetStats => (op::GET_STATS, 0),
    };
    let mut e = Enc::new(out, REQUEST_HEADER + len)?;
    e.u32(txid).u16(op).u16(flags);
    match r {
        Request::Open {
            kind,
            local_port,
            local_addr,
            oflags,
            backlog,
            snd_buf,
            rcv_buf,
        } => {
            e.u16(*kind)
                .u16(*local_port)
                .bytes(local_addr)
                .u32(*oflags)
                .u32(*backlog)
                .u32(*snd_buf)
                .u32(*rcv_buf);
        }
        Request::SetConfig {
            addr,
            mask,
            gateway,
            dns,
        } => {
            for a in [addr, mask, gateway, dns] {
                e.bytes(a);
            }
        }
        _ => {}
    }
    e.done()
}

/// Decode a service request: `(txid, flags, request)`. Total: every other length or op is `Malformed`.
pub fn decode_request(b: &[u8]) -> Result<(u32, u16, Request), Malformed> {
    let txid = rd_u32(b, 0);
    let bad = Malformed { txid };
    let (Some(t), Some(op), Some(flags)) = (txid, rd_u16(b, 4), rd_u16(b, 6)) else {
        return Err(bad);
    };
    let body = &b[REQUEST_HEADER..];
    let ip = |at: usize| -> Option<[u8; 4]> { body.get(at..at + 4)?.try_into().ok() };
    let req = match (op, body.len()) {
        (op::INFO, 0) => Request::Info,
        (op::OPEN, 24) => Request::Open {
            kind: rd_u16(body, 0).ok_or(bad)?,
            local_port: rd_u16(body, 2).ok_or(bad)?,
            local_addr: ip(4).ok_or(bad)?,
            oflags: rd_u32(body, 8).ok_or(bad)?,
            backlog: rd_u32(body, 12).ok_or(bad)?,
            snd_buf: rd_u32(body, 16).ok_or(bad)?,
            rcv_buf: rd_u32(body, 20).ok_or(bad)?,
        },
        (op::SET_CONFIG, 16) => Request::SetConfig {
            addr: ip(0).ok_or(bad)?,
            mask: ip(4).ok_or(bad)?,
            gateway: ip(8).ok_or(bad)?,
            dns: ip(12).ok_or(bad)?,
        },
        (op::CLEAR_CONFIG, 0) => Request::ClearConfig,
        (op::GET_ARP, 0) => Request::GetArp,
        (op::GET_STATS, 0) => Request::GetStats,
        _ => return Err(bad),
    };
    Ok((t, flags, req))
}

pub fn encode_reply(txid: u32, status: i32, body: &[u8]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_reply_into(out, txid, status, body))
}

/// [`encode_reply`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_reply_into(
    out: &mut FVec<u8>,
    txid: u32,
    status: i32,
    body: &[u8],
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REPLY_HEADER + body.len())?;
    e.u32(txid).i32(status).bytes(body);
    e.done()
}

/// [`encode_reply`] without an abort: the reply, else the header alone with `NO_MEMORY`, else `None` (the caller ends the connection).
pub fn try_encode_reply(txid: u32, status: i32, body: &[u8]) -> Option<FVec<u8>> {
    encode_reply(txid, status, body)
        .or_else(|_| encode_reply(txid, status::NO_MEMORY, &[]))
        .ok()
}

/// `(txid, status, body)`; `None` for anything shorter than the header.
pub fn decode_reply(b: &[u8]) -> Option<(u32, i32, &[u8])> {
    Some((rd_u32(b, 0)?, rd_u32(b, 4)? as i32, b.get(REPLY_HEADER..)?))
}

/// What `Info` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub addr: [u8; 4],
    pub mask: [u8; 4],
    pub gateway: [u8; 4],
    pub dns: [u8; 4],
    pub mac: [u8; 6],
    pub mtu: u16,
    pub link: bool,
    pub configured: bool,
}

pub const INFO_LEN: usize = 28;

pub fn encode_info(i: &Info) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_info_into(out, i))
}

/// [`encode_info`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_info_into(out: &mut FVec<u8>, i: &Info) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, INFO_LEN)?;
    for a in [&i.addr, &i.mask, &i.gateway, &i.dns] {
        e.bytes(a);
    }
    e.bytes(&i.mac)
        .u16(i.mtu)
        .u8(u8::from(i.link))
        .u8(u8::from(i.configured))
        .bytes(&[0, 0]);
    e.done()
}

pub fn decode_info(b: &[u8]) -> Option<Info> {
    if b.len() != INFO_LEN || b[26..28] != [0, 0] {
        return None;
    }
    let ip = |at: usize| -> Option<[u8; 4]> { b.get(at..at + 4)?.try_into().ok() };
    Some(Info {
        addr: ip(0)?,
        mask: ip(4)?,
        gateway: ip(8)?,
        dns: ip(12)?,
        mac: b.get(16..22)?.try_into().ok()?,
        mtu: rd_u16(b, 22)?,
        link: *b.get(24)? != 0,
        configured: *b.get(25)? != 0,
    })
}

/// The reply to `Open`: the binding made.
pub const OPEN_REPLY_LEN: usize = 8;

/// The [`OPEN_REPLY_LEN`] bytes of an `Open` reply's body, for a server that reserved its reply before it made the endpoint.
pub fn open_reply_bytes(port: u16, addr: [u8; 4]) -> [u8; OPEN_REPLY_LEN] {
    let [p0, p1] = port.to_le_bytes();
    let [a, b, c, d] = addr;
    [p0, p1, 0, 0, a, b, c, d]
}

pub fn encode_open_reply(port: u16, addr: [u8; 4]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_open_reply_into(out, port, addr))
}

/// [`encode_open_reply`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_open_reply_into(
    out: &mut FVec<u8>,
    port: u16,
    addr: [u8; 4],
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, OPEN_REPLY_LEN)?;
    e.bytes(&open_reply_bytes(port, addr));
    e.done()
}

pub fn decode_open_reply(b: &[u8]) -> Option<(u16, [u8; 4])> {
    if b.len() != 8 {
        return None;
    }
    Some((rd_u16(b, 0)?, b.get(4..8)?.try_into().ok()?))
}

// ---- endpoint channel messages ----

pub mod ep {
    /// Client to stack.
    pub const SEND_UDP: u8 = 1;
    pub const SEND_ECHO: u8 = 2;
    /// Streams (S9): `Connect` carries one handle, the client's socket end; `Accept` carries two, the client's end of a new
    /// endpoint channel and its socket end.
    pub const CONNECT: u8 = 16;
    pub const ABORT: u8 = 17;
    pub const SET_OPTION: u8 = 18;
    pub const ACCEPT: u8 = 19;
    /// A call on any endpoint channel (SKT1): the state, the addresses, the buffer sizes, the options and the pending error.
    pub const QUERY: u8 = 20;
    /// Raise `bits::DRAINED` on the client's socket once the peer has acknowledged every byte the socket holds (SKT1). Nothing is shut down.
    pub const WATCH_DRAIN: u8 = 21;
    /// A call on a UDP endpoint's channel (SKT5): connect to one address and port, or disconnect (`AF_UNSPEC`). Answered at once.
    pub const CONNECT_UDP: u8 = 22;
    /// Stack to client.
    pub const RECV: u8 = 0x81;
    pub const ECHO_REPLY: u8 = 0x82;
    pub const NOTICE: u8 = 0x83;
    // (0x84, `ConnInfo`, is retired with posted accepts: `retired`)
}

/// The user bit the stack sets on a **listener's channel** (the client's end, with `object_signal_peer`) while a connection waits in its accept queue, or for good once the listener is shut
/// (SKT2, S9-SPEC 8.3 as amended on 2026-12-20): user bit 0. The stack sets it at **every** arrival (a level that is raised again, so that an
/// edge-triggered watcher hears each one) and clears it, before it answers an `Accept`, when the queue is empty. Not while the listener is shut ([`LISTENER_SHUT`]): then it stays up.
pub const LISTENER_WAITING: u32 = 1 << 24;

/// The user bit the stack sets on a **listener's channel** for good when a holder ended the listening (`Abort` on the listener's channel, SC3: `shutdown(SHUT_RD)` of a listening socket):
/// user bit 1. [`LISTENER_WAITING`] is raised with it and stays up, so that every blocked `accept` wakes, and each `Accept` is answered `NOT_LISTENING`; a library that polls the
/// listener says what Linux says of a socket that is not listening (`POLLHUP`), and one that is asked to `listen` again starts afresh.
pub const LISTENER_SHUT: u32 = 1 << 25;

/// The user bits the stack sets on the **client's socket end** with `object_signal_peer` (SKT1, S9-SPEC 8.5 as amended on 2026-12-20). Bits 0 to 3
/// are levels and are never cleared; the stack sets the bit **first** and then shuts or closes its end, so a holder that sees the shutdown or the close
/// sees the bit too. A stack that dies closes its ends with neither `FIN` nor `RESET` up, which every holder reads as a reset (N18).
pub mod bits {
    /// The connection is established.
    pub const CONNECTED: u32 = 1 << 24;
    /// The connect failed; `Query` gives the reason.
    pub const CONNECT_FAILED: u32 = 1 << 25;
    /// A clean end: the peer's FIN, after every byte before it was written into the socket.
    pub const FIN: u32 = 1 << 26;
    /// The connection was reset; `Query` gives the reason.
    pub const RESET: u32 = 1 << 27;
    /// Every byte the socket holds has been acknowledged (`WatchDrain`).
    pub const DRAINED: u32 = 1 << 28;
    /// The bits that are levels of the connection's life.
    pub const LEVELS: u32 = CONNECTED | CONNECT_FAILED | FIN | RESET;

    /// Was the connection reset, given its socket's signals (S9-SPEC 8.5)? Bit 3, or the socket peer-closed with neither bit 2 nor bit 3: a stack that
    /// died closes its ends without saying how, and every connection it held reads as reset (N18).
    pub fn is_reset(signals: u32) -> bool {
        signals & RESET != 0
            || (signals & abi::signals::PEER_CLOSED != 0 && signals & (FIN | RESET) == 0)
    }

    /// Is the end of the byte stream a clean end-of-file: bit 2 is up, whether or not bit 3 is (S9-SPEC 2026-12-20 item 6 as amended 2026-12-26, T404)? The
    /// stack sets bit 2 only when every byte before the peer's FIN is in the socket, and before it shuts its end, so a reader that sees the end sees the bit,
    /// has read every byte before the FIN, and a reset that follows does not turn that into an error (Linux's `tcp_recvmsg` checks `SOCK_DONE` first). A reset
    /// with no FIN, or the stack's death, is not a clean end.
    pub fn is_clean_end(signals: u32) -> bool {
        signals & FIN != 0
    }
}

/// Op and notice numbers that are **retired, never reused** (OD442 (4), SKT1): the notices of a stream's state, which are bits now ([`bits`]). A golden test
/// (`tests/wire.rs`) holds that no op or code takes these numbers. The notices of posted accepts (`CONNECT_FAILED` 17, `ACCEPTED` 20, `ACCEPT_STARVED` 21,
/// `ROOM` 22, `QUEUED` 23) and the op `CONN_INFO` (0x84) that carried the accepted ones went with them (SKT2): `accept` is a call, and a connection that waits is a bit
/// ([`LISTENER_WAITING`]).
pub mod retired {
    /// `Connected`: now `bits::CONNECTED`.
    pub const NOTICE_CONNECTED: u16 = 16;
    /// `PeerFin`: now `bits::FIN`.
    pub const NOTICE_PEER_FIN: u16 = 18;
    /// `Reset`: now `bits::RESET`.
    pub const NOTICE_RESET: u16 = 19;
    /// A refused posted accept.
    pub const NOTICE_CONNECT_FAILED: u16 = 17;
    /// A posted accept that became a connection.
    pub const NOTICE_ACCEPTED: u16 = 20;
    pub const NOTICE_ACCEPT_STARVED: u16 = 21;
    pub const NOTICE_ROOM: u16 = 22;
    pub const NOTICE_QUEUED: u16 = 23;
    /// The op that carried `Accepted`.
    pub const OP_CONN_INFO: u8 = 0x84;
}

/// `Notice` codes (a `netcore::notice` subset).
pub mod notice {
    pub const SEND_FAILED: u16 = 1;
    pub const LINK_DOWN: u16 = 2;
    pub const LINK_UP: u16 = 3;
    // (16 to 23 are retired: `Connected`, `PeerFin` and `Reset` are bits on the client's socket, `bits`, and the notices of posted accepts went with them: `retired`)
}

/// Messages a client sends on an endpoint channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EpRequest<'a> {
    SendUdp {
        cookie: u32,
        dst: [u8; 4],
        port: u16,
        payload: &'a [u8],
    },
    SendEcho {
        cookie: u32,
        dst: [u8; 4],
        seq: u16,
        payload: &'a [u8],
    },
    /// A call on a stream endpoint, with one handle (a socket end), answered at once: started, or refused with a status. The outcome of a started connect
    /// is `bits::CONNECTED` or `bits::CONNECT_FAILED` on the socket. Buffer sizes 0 mean the ones `SetOption` gave, else the default. It has no cookie: a
    /// second `Connect` on a stream is `ALREADY_CONNECTED` (SKT1, S9-SPEC 8.2 as amended on 2026-12-20).
    Connect {
        dst: [u8; 4],
        port: u16,
        snd_buf: u32,
        rcv_buf: u32,
    },
    /// A call on a stream endpoint, answered at once with a status (`OK`: the connection has been reset; idempotent). The stack has applied it when it answers.
    /// On a **listener's** channel (with no handle; SC3, the deviation recorded in the PR) it ends the listening for every holder: the queued connections are reset, the port is free, `LISTENER_WAITING` and
    /// `LISTENER_SHUT` go up for good, and every `Accept` is answered `NOT_LISTENING`. Idempotent; written plainly (not a call) it is a violation, as on a stream.
    Abort,
    /// A call on a stream endpoint, answered at once with a status: `OK` when the option is in force in the stack, `BAD_REQUEST` for an option or a value the
    /// stack refuses ([`option_valid`]). The stack has applied it when it answers.
    SetOption { option: u16, value: u32 },
    /// A call on any endpoint channel: answers a [`QueryReply`]. With `take_error` the pending error is taken (read and cleared) in the stack.
    Query { take_error: bool },
    /// A call on a UDP endpoint: connect it to `peer`, or (`None`, `AF_UNSPEC`) disconnect it (NET-SPEC 7.2 as amended on 2026-12-20). The stack then drops
    /// other senders' datagrams. Answered at once (`BAD_REQUEST` from an echo endpoint; on a stream endpoint it is a protocol violation).
    ConnectUdp { peer: Option<([u8; 4], u16)> },
    /// Raise `bits::DRAINED` once every byte the socket holds has been acknowledged; nothing is shut down. A call, answered `OK` after the stack has cleared a `DRAINED` left by an earlier watch.
    WatchDrain,
    /// A call on a listener's channel, with two handles: the stack's halves of a fresh endpoint channel and a fresh socket pair, which the caller made (and
    /// so pays for). Answered with the two addresses of the connection that waited, or `NONE_WAITING` with the halves closed (SKT2).
    Accept { snd_buf: u32, rcv_buf: u32 },
}

/// Stream options for `SetOption`.
///
/// **A stream's endpoint channel carries calls and answers and nothing else** (S9-SPEC 8.2, the amendment of 2026-12-26 (seventh)): every request on it
/// (`Connect`, `Query`, `Abort`, `SetOption`, `WatchDrain`, and `Accept` on a listener's) is a `channel_call` the stack answers with `status i32 | body`
/// (`encode_ep_reply`), and the stack sends no message of its own on it (a request written plainly, not as a call, is a protocol violation and ends the connection); what it says on its own goes in bits on the socket. So a call that returned was
/// applied, and nothing the client sent is still queued behind it.
pub mod option {
    pub const NODELAY: u16 = 1;
    /// `SO_SNDBUF`, the size as stored (`stored_buf`; 0 the default): kept for `Query`, and used by a `Connect` that carries 0.
    pub const SND_BUF: u16 = 2;
    /// `SO_RCVBUF`, as `SND_BUF`.
    pub const RCV_BUF: u16 = 3;
    /// At the last holder's close of the endpoint channel the connection is aborted (an RST) instead of drained (`SO_LINGER` with a zero time).
    pub const LINGER_ABORT: u16 = 4;
}

/// `kind u8 | pad[3] | cookie u32 | dst_addr u32 | dst_port_or_seq u16 | pad u16 | payload`.
pub fn encode_send_udp(
    cookie: u32,
    dst: [u8; 4],
    port: u16,
    payload: &[u8],
) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_send_udp_into(out, cookie, dst, port, payload))
}

/// [`encode_send_udp`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_send_udp_into(
    out: &mut FVec<u8>,
    cookie: u32,
    dst: [u8; 4],
    port: u16,
    payload: &[u8],
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, EP_SEND_HEADER + payload.len())?;
    e.bytes(&[ep::SEND_UDP, 0, 0, 0])
        .u32(cookie)
        .bytes(&dst)
        .u16(port)
        .u16(0)
        .bytes(payload);
    e.done()
}

pub fn encode_send_echo(
    cookie: u32,
    dst: [u8; 4],
    seq: u16,
    payload: &[u8],
) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_send_echo_into(out, cookie, dst, seq, payload))
}

/// [`encode_send_echo`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_send_echo_into(
    out: &mut FVec<u8>,
    cookie: u32,
    dst: [u8; 4],
    seq: u16,
    payload: &[u8],
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, EP_SEND_HEADER + payload.len())?;
    e.bytes(&[ep::SEND_ECHO, 0, 0, 0])
        .u32(cookie)
        .bytes(&dst)
        .u16(seq)
        .u16(0)
        .bytes(payload);
    e.done()
}

pub const EP_SEND_HEADER: usize = 16;

/// `Connect`: `op u8 | pad[3] | dst u32 | port u16 | pad u16 | snd_buf u32 | rcv_buf u32` (20 bytes).
pub fn encode_connect(
    dst: [u8; 4],
    port: u16,
    snd_buf: u32,
    rcv_buf: u32,
) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_connect_into(out, dst, port, snd_buf, rcv_buf))
}

/// [`encode_connect`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_connect_into(
    out: &mut FVec<u8>,
    dst: [u8; 4],
    port: u16,
    snd_buf: u32,
    rcv_buf: u32,
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 20)?;
    e.bytes(&[ep::CONNECT, 0, 0, 0])
        .bytes(&dst)
        .u16(port)
        .u16(0)
        .u32(snd_buf)
        .u32(rcv_buf);
    e.done()
}

pub fn encode_abort() -> Result<FVec<u8>, NoMemory> {
    new_buf(encode_abort_into)
}

/// [`encode_abort`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_abort_into(out: &mut FVec<u8>) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 4)?;
    e.bytes(&[ep::ABORT, 0, 0, 0]);
    e.done()
}

/// Whether the stack keeps `option` at `value`: `NODELAY` and `LINGER_ABORT` take 0 or 1, a buffer size 0 (the default) or one in `[BUF_MIN, BUF_SET_MAX]` (what
/// `stored_buf` gives); any other option is unknown. The stack answers `BAD_REQUEST` to a `SetOption` for which this is false.
pub fn option_valid(option: u16, value: u32) -> bool {
    match option {
        option::NODELAY | option::LINGER_ABORT => value <= 1,
        option::SND_BUF | option::RCV_BUF => {
            value == 0 || (limits::BUF_MIN..=limits::BUF_SET_MAX).contains(&value)
        }
        _ => false,
    }
}

/// `SetOption`: `op u8 | pad[3] | option u16 | pad u16 | value u32` (12 bytes).
pub fn encode_set_option(option: u16, value: u32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_set_option_into(out, option, value))
}

/// [`encode_set_option`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_set_option_into(out: &mut FVec<u8>, option: u16, value: u32) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 12)?;
    e.bytes(&[ep::SET_OPTION, 0, 0, 0])
        .u16(option)
        .u16(0)
        .u32(value);
    e.done()
}

/// `Query`: `op u8 | pad[3] | flags u32` (8 bytes); flag bit 0 takes the pending error.
pub fn encode_query(take_error: bool) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_query_into(out, take_error))
}

/// [`encode_query`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_query_into(out: &mut FVec<u8>, take_error: bool) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 8)?;
    e.bytes(&[ep::QUERY, 0, 0, 0]).u32(u32::from(take_error));
    e.done()
}

/// The user bit the stack sets on a **connected UDP endpoint's channel** (the client's end) when a port unreachable arrives for it (SKT5, NET-SPEC 7.2): the
/// endpoint's pending error is `CONN_REFUSED`. A level: the stack lowers it when `Query` takes the error, as Linux clears `POLLERR` once `SO_ERROR` is read
/// (OD442 (3)). `poll` gives it as `POLLERR`.
pub mod udp_bits {
    pub const ERROR: u32 = 1 << 24;
}

/// `ConnectUdp`: `op u8 | pad[3] | addr u32 | port u16 | flags u16` (12 bytes). `flags` bit 0 disconnects (`addr` and `port` are then 0).
pub fn encode_connect_udp(peer: Option<([u8; 4], u16)>) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_connect_udp_into(out, peer))
}

/// [`encode_connect_udp`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_connect_udp_into(
    out: &mut FVec<u8>,
    peer: Option<([u8; 4], u16)>,
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 12)?;
    let ((addr, port), flags) = match peer {
        Some(p) => (p, 0u16),
        None => (([0; 4], 0), 1),
    };
    e.bytes(&[ep::CONNECT_UDP, 0, 0, 0])
        .bytes(&addr)
        .u16(port)
        .u16(flags);
    e.done()
}

/// `WatchDrain`: `op u8 | pad[3]` (4 bytes).
pub fn encode_watch_drain() -> Result<FVec<u8>, NoMemory> {
    new_buf(encode_watch_drain_into)
}

/// [`encode_watch_drain`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_watch_drain_into(out: &mut FVec<u8>) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 4)?;
    e.bytes(&[ep::WATCH_DRAIN, 0, 0, 0]);
    e.done()
}

/// What `Query` answers about an endpoint (SKT1): the state of the stack's record of it, which is kept until its channel closes, the two addresses (zero
/// until known), the options and buffer sizes as set (0: unset), and the pending error, a status, which the request took if it asked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryReply {
    /// `query_state`: where the endpoint is in its life.
    pub state: u8,
    pub nodelay: bool,
    pub linger_abort: bool,
    pub local: ([u8; 4], u16),
    pub remote: ([u8; 4], u16),
    pub snd_buf: u32,
    pub rcv_buf: u32,
    /// A status (`status::*`), 0 for none. Taken once: the holder that asks first with `take_error` has it, and every holder reads 0 after.
    pub error: i32,
    /// A stream's bytes the stack holds that the peer has not acknowledged (the unsent and the in flight: `SIOCOUTQ`, T408); 0 for any other endpoint.
    pub unacked: u32,
    /// Of `unacked`, the bytes not yet sent (`SIOCOUTQNSD`); 0 for any other endpoint.
    pub unsent: u32,
}

/// `QueryReply::state`.
pub mod query_state {
    /// Opened, no connect yet (a stream), or a datagram endpoint or a listener (which have no phases).
    pub const FRESH: u8 = 0;
    pub const CONNECTING: u8 = 1;
    pub const ESTABLISHED: u8 = 2;
    /// The connection ended (failed, reset or finished): the record stays, for its address and its error, until the channel closes.
    pub const OVER: u8 = 3;
    // (4 was a posted accept: retired with them, SKT2)
    pub const LISTENING: u8 = 5;
}

pub const QUERY_REPLY_LEN: usize = 36;

/// The [`QUERY_REPLY_LEN`] bytes of a [`QueryReply`], for a server that reserved its reply before it took what the reply says (the error).
pub fn query_reply_bytes(q: &QueryReply) -> [u8; QUERY_REPLY_LEN] {
    let mut b = [0u8; QUERY_REPLY_LEN];
    b[0] = q.state;
    b[1] = u8::from(q.nodelay) | u8::from(q.linger_abort) << 1;
    b[4..8].copy_from_slice(&q.local.0);
    b[8..10].copy_from_slice(&q.local.1.to_le_bytes());
    b[10..12].copy_from_slice(&q.remote.1.to_le_bytes());
    b[12..16].copy_from_slice(&q.remote.0);
    b[16..20].copy_from_slice(&q.snd_buf.to_le_bytes());
    b[20..24].copy_from_slice(&q.rcv_buf.to_le_bytes());
    b[24..28].copy_from_slice(&q.error.to_le_bytes());
    b[28..32].copy_from_slice(&q.unacked.to_le_bytes());
    b[32..36].copy_from_slice(&q.unsent.to_le_bytes());
    b
}

/// `state u8 | flags u8 (bit 0 nodelay, bit 1 linger_abort) | pad u16 | local_addr u32 | local_port u16 | remote_port u16 | remote_addr u32 |
/// snd_buf u32 | rcv_buf u32 | error i32 | unacked u32 | unsent u32` (36 bytes).
pub fn encode_query_reply(q: &QueryReply) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_query_reply_into(out, q))
}

/// [`encode_query_reply`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_query_reply_into(out: &mut FVec<u8>, q: &QueryReply) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, QUERY_REPLY_LEN)?;
    e.bytes(&query_reply_bytes(q));
    e.done()
}

pub fn decode_query_reply(b: &[u8]) -> Option<QueryReply> {
    if b.len() != QUERY_REPLY_LEN || b[1] & !3 != 0 || b[2..4] != [0, 0] {
        return None;
    }
    if rd_u32(b, 32)? > rd_u32(b, 28)? {
        return None;
    }
    Some(QueryReply {
        state: b[0],
        nodelay: b[1] & 1 != 0,
        linger_abort: b[1] & 2 != 0,
        local: (b.get(4..8)?.try_into().ok()?, rd_u16(b, 8)?),
        remote: (b.get(12..16)?.try_into().ok()?, rd_u16(b, 10)?),
        snd_buf: rd_u32(b, 16)?,
        rcv_buf: rd_u32(b, 20)?,
        error: rd_u32(b, 24)? as i32,
        unacked: rd_u32(b, 28)?,
        unsent: rd_u32(b, 32)?,
    })
}

/// The answer to a call on an endpoint channel (`Connect`, `Query`, `Accept`'s successor): `status i32 | body`. The call's reply id is its identity, so
/// there is no `txid`.
pub fn encode_ep_reply(status: i32, body: &[u8]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_ep_reply_into(out, status, body))
}

/// [`encode_ep_reply`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_ep_reply_into(out: &mut FVec<u8>, status: i32, body: &[u8]) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 4 + body.len())?;
    e.i32(status).bytes(body);
    e.done()
}

/// [`encode_ep_reply`] without an abort: the reply, else the status `NO_MEMORY` alone, else `None` (the caller ends the connection).
pub fn try_encode_ep_reply(status: i32, body: &[u8]) -> Option<FVec<u8>> {
    encode_ep_reply(status, body)
        .or_else(|_| encode_ep_reply(status::NO_MEMORY, &[]))
        .ok()
}

/// `(status, body)`; `None` for anything shorter than the status.
pub fn decode_ep_reply(b: &[u8]) -> Option<(i32, &[u8])> {
    Some((rd_u32(b, 0)? as i32, b.get(4..)?))
}

/// `Accept`: `op u8 | pad[3] | snd_buf u32 | rcv_buf u32` (12 bytes).
pub fn encode_accept(snd_buf: u32, rcv_buf: u32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_accept_into(out, snd_buf, rcv_buf))
}

/// [`encode_accept`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_accept_into(out: &mut FVec<u8>, snd_buf: u32, rcv_buf: u32) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 12)?;
    e.bytes(&[ep::ACCEPT, 0, 0, 0]).u32(snd_buf).u32(rcv_buf);
    e.done()
}

pub const ACCEPT_REPLY_LEN: usize = 12;

/// The body of an `Accept`'s `OK` answer: the connection's two addresses, `local_addr u32 | local_port u16 | remote_port u16 | remote_addr u32` (12 bytes).
pub fn encode_accept_reply(
    local: ([u8; 4], u16),
    remote: ([u8; 4], u16),
) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_accept_reply_into(out, local, remote))
}

/// [`encode_accept_reply`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_accept_reply_into(
    out: &mut FVec<u8>,
    local: ([u8; 4], u16),
    remote: ([u8; 4], u16),
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, ACCEPT_REPLY_LEN)?;
    e.bytes(&local.0)
        .u16(local.1)
        .u16(remote.1)
        .bytes(&remote.0);
    e.done()
}

/// The two addresses of an accept's reply: the listener's side (local) and the peer's (remote).
pub type AcceptAddrs = (([u8; 4], u16), ([u8; 4], u16));

pub fn decode_accept_reply(b: &[u8]) -> Option<AcceptAddrs> {
    if b.len() != ACCEPT_REPLY_LEN {
        return None;
    }
    Some((
        (b.get(0..4)?.try_into().ok()?, rd_u16(b, 4)?),
        (b.get(8..12)?.try_into().ok()?, rd_u16(b, 6)?),
    ))
}

/// Decode a client message on an endpoint channel. Total: anything malformed is `None`.
pub fn decode_ep_request(b: &[u8]) -> Option<EpRequest<'_>> {
    if b.len() < 4 || b[1..4] != [0, 0, 0] {
        return None;
    }
    match b[0] {
        ep::SEND_UDP | ep::SEND_ECHO => {
            if b.len() < EP_SEND_HEADER || b[14..16] != [0, 0] {
                return None;
            }
            let cookie = rd_u32(b, 4)?;
            let dst: [u8; 4] = b.get(8..12)?.try_into().ok()?;
            let n = rd_u16(b, 12)?;
            let payload = b.get(EP_SEND_HEADER..)?;
            match b[0] {
                ep::SEND_UDP if payload.len() <= limits::UDP_MAX => Some(EpRequest::SendUdp {
                    cookie,
                    dst,
                    port: n,
                    payload,
                }),
                ep::SEND_ECHO if payload.len() <= limits::UDP_MAX - 8 => {
                    Some(EpRequest::SendEcho {
                        cookie,
                        dst,
                        seq: n,
                        payload,
                    })
                }
                _ => None,
            }
        }
        ep::CONNECT if b.len() == 20 && b[10..12] == [0, 0] => Some(EpRequest::Connect {
            dst: b.get(4..8)?.try_into().ok()?,
            port: rd_u16(b, 8)?,
            snd_buf: rd_u32(b, 12)?,
            rcv_buf: rd_u32(b, 16)?,
        }),
        ep::ABORT if b.len() == 4 => Some(EpRequest::Abort),
        ep::QUERY if b.len() == 8 && rd_u32(b, 4)? <= 1 => Some(EpRequest::Query {
            take_error: rd_u32(b, 4)? == 1,
        }),
        ep::WATCH_DRAIN if b.len() == 4 => Some(EpRequest::WatchDrain),
        ep::CONNECT_UDP if b.len() == 12 => {
            let (addr, port): ([u8; 4], u16) = (b.get(4..8)?.try_into().ok()?, rd_u16(b, 8)?);
            match rd_u16(b, 10)? {
                0 => Some(EpRequest::ConnectUdp {
                    peer: Some((addr, port)),
                }),
                1 if (addr, port) == ([0; 4], 0) => Some(EpRequest::ConnectUdp { peer: None }),
                _ => None,
            }
        }
        ep::SET_OPTION if b.len() == 12 && b[6..8] == [0, 0] => Some(EpRequest::SetOption {
            option: rd_u16(b, 4)?,
            value: rd_u32(b, 8)?,
        }),
        ep::ACCEPT if b.len() == 12 => Some(EpRequest::Accept {
            snd_buf: rd_u32(b, 4)?,
            rcv_buf: rd_u32(b, 8)?,
        }),
        _ => None,
    }
}

/// What a datagram receive got out of one message of the endpoint channel (NET-SPEC 7.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// A datagram: its payload is in the caller's buffer, as much as fitted; `len` is the real length (`MSG_TRUNC`).
    Datagram {
        dropped: u32,
        src: [u8; 4],
        port: u16,
        len: usize,
    },
    /// A notice, which a receive passes over.
    Notice,
    /// Not a message of the stack's.
    Garbled,
}

/// Parse one message of an endpoint channel in place and copy a datagram's payload into `buf`: **nothing is allocated** (a host test holds it with the
/// failing allocator armed). What does not fit is left out.
pub fn take_datagram(msg: &[u8], buf: &mut [u8]) -> Taken {
    match decode_ep_event(msg) {
        Some(EpEvent::Recv {
            dropped,
            src,
            port,
            payload,
        }) => {
            let n = payload.len().min(buf.len());
            buf[..n].copy_from_slice(&payload[..n]);
            Taken::Datagram {
                dropped,
                src,
                port,
                len: payload.len(),
            }
        }
        Some(EpEvent::Notice { .. }) => Taken::Notice,
        _ => Taken::Garbled,
    }
}

/// Messages the stack sends on an endpoint channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EpEvent<'a> {
    Recv {
        dropped: u32,
        src: [u8; 4],
        port: u16,
        payload: &'a [u8],
    },
    EchoReply {
        dropped: u32,
        src: [u8; 4],
        seq: u16,
        ttl: u8,
        payload: &'a [u8],
    },
    Notice {
        code: u16,
        cookie: u32,
        detail: u32,
    },
}

/// `kind u8 | pad[3] | dropped u32 | src u32 | port_or_seq u16 | ttl u8 | pad u8 | payload`.
pub fn encode_recv(
    dropped: u32,
    src: [u8; 4],
    port: u16,
    payload: &[u8],
) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_recv_into(out, dropped, src, port, payload))
}

/// [`encode_recv`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_recv_into(
    out: &mut FVec<u8>,
    dropped: u32,
    src: [u8; 4],
    port: u16,
    payload: &[u8],
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, EP_EVENT_HEADER + payload.len())?;
    e.bytes(&[ep::RECV, 0, 0, 0])
        .u32(dropped)
        .bytes(&src)
        .u16(port)
        .u16(0)
        .bytes(payload);
    e.done()
}

pub fn encode_echo_reply(
    dropped: u32,
    src: [u8; 4],
    seq: u16,
    ttl: u8,
    payload: &[u8],
) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_echo_reply_into(out, dropped, src, seq, ttl, payload))
}

/// [`encode_echo_reply`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_echo_reply_into(
    out: &mut FVec<u8>,
    dropped: u32,
    src: [u8; 4],
    seq: u16,
    ttl: u8,
    payload: &[u8],
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, EP_EVENT_HEADER + payload.len())?;
    e.bytes(&[ep::ECHO_REPLY, 0, 0, 0])
        .u32(dropped)
        .bytes(&src)
        .u16(seq)
        .u8(ttl)
        .u8(0)
        .bytes(payload);
    e.done()
}

pub fn encode_notice(code: u16, cookie: u32, detail: u32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_notice_into(out, code, cookie, detail))
}

/// [`encode_notice`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_notice_into(
    out: &mut FVec<u8>,
    code: u16,
    cookie: u32,
    detail: u32,
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 16)?;
    e.bytes(&[ep::NOTICE, 0, 0, 0])
        .u16(code)
        .u16(0)
        .u32(cookie)
        .u32(detail);
    e.done()
}

pub const EP_EVENT_HEADER: usize = 16;

pub fn decode_ep_event(b: &[u8]) -> Option<EpEvent<'_>> {
    match *b.first()? {
        ep::RECV | ep::ECHO_REPLY => {
            if b.len() < EP_EVENT_HEADER || b[1..4] != [0, 0, 0] {
                return None;
            }
            let dropped = rd_u32(b, 4)?;
            let src: [u8; 4] = b.get(8..12)?.try_into().ok()?;
            let n = rd_u16(b, 12)?;
            let payload = b.get(EP_EVENT_HEADER..)?;
            if b[0] == ep::RECV {
                (b[15] == 0).then_some(EpEvent::Recv {
                    dropped,
                    src,
                    port: n,
                    payload,
                })
            } else {
                Some(EpEvent::EchoReply {
                    dropped,
                    src,
                    seq: n,
                    ttl: b[14],
                    payload,
                })
            }
        }
        ep::NOTICE => {
            if b.len() != 16 || b[1..4] != [0, 0, 0] {
                return None;
            }
            Some(EpEvent::Notice {
                code: rd_u16(b, 4)?,
                cookie: rd_u32(b, 8)?,
                detail: rd_u32(b, 12)?,
            })
        }
        _ => None,
    }
}

/// `GetArp`: a count then `ip u32, mac[6], pad u16, age_ms u32` entries (16 bytes each).
/// One ARP table row: address, hardware address, age in milliseconds.
pub type ArpRow = ([u8; 4], [u8; 6], u32);

pub fn encode_arp(entries: &[ArpRow]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_arp_into(out, entries))
}

/// [`encode_arp`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_arp_into(out: &mut FVec<u8>, entries: &[ArpRow]) -> Result<(), NoMemory> {
    let n = entries.len().min(limits::ARP_MAX);
    let mut e = Enc::new(out, 4 + 16 * n)?;
    e.u32(n as u32);
    for (ip, mac, age) in &entries[..n] {
        e.bytes(ip).bytes(mac).u16(0).u32(*age);
    }
    e.done()
}

/// The rows of a `GetArp` answer, borrowed from the message (`None`: malformed).
pub fn decode_arp(b: &[u8]) -> Option<impl Iterator<Item = ArpRow> + '_> {
    let n = rd_u32(b, 0)? as usize;
    if n > limits::ARP_MAX || b.len() != 4 + 16 * n {
        return None;
    }
    Some(b[4..].as_chunks::<16>().0.iter().map(|e| {
        let mut row: ArpRow = ([0; 4], [0; 6], 0);
        row.0.copy_from_slice(&e[0..4]);
        row.1.copy_from_slice(&e[4..10]);
        row.2 = u32::from_le_bytes([e[12], e[13], e[14], e[15]]);
        row
    }))
}

/// `GetStats`: a count, then `name_id u16, pad u16, value u64` entries (12 bytes each).
pub fn encode_stats(pairs: &[(u16, u64)]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_stats_into(out, pairs))
}

/// [`encode_stats`] appended to a buffer the caller keeps (`NoMemory` leaves it as it was).
pub fn encode_stats_into(out: &mut FVec<u8>, pairs: &[(u16, u64)]) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 4 + 12 * pairs.len())?;
    e.u32(pairs.len() as u32);
    for (id, v) in pairs {
        e.u16(*id).u16(0).u64(*v);
    }
    e.done()
}

/// The `(name_id, value)` pairs of a `GetStats` answer, borrowed from the message (`None`: malformed).
pub fn decode_stats(b: &[u8]) -> Option<impl Iterator<Item = (u16, u64)> + '_> {
    let n = rd_u32(b, 0)? as usize;
    if n > 1024 || b.len() != 4 + 12 * n {
        return None;
    }
    Some(b[4..].as_chunks::<12>().0.iter().map(|e| {
        let mut v = [0u8; 8];
        v.copy_from_slice(&e[4..12]);
        (u16::from_le_bytes([e[0], e[1]]), u64::from_le_bytes(v))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn a_socket_made_to_carry_rights_is_not_served() {
        use abi::info::socket_shutdown::{READ, RIGHTS, WRITE};
        for (shutdown, ok) in [
            (0, true),
            (WRITE, true),
            (READ, true),
            (WRITE | READ, true),
            (RIGHTS, false),
            (RIGHTS | WRITE, false),
            (RIGHTS | READ, false),
            (RIGHTS | WRITE | READ, false),
        ] {
            assert_eq!(socket_kind_ok(shutdown), ok, "shutdown word {shutdown:#x}");
        }
    }

    #[test]
    fn requests_round_trip_and_have_goldens() {
        for r in [
            Request::Info,
            Request::Open {
                kind: kind::UDP,
                local_port: 7777,
                local_addr: [0; 4],
                oflags: oflags::BROADCAST,
                backlog: 0,
                snd_buf: 0,
                rcv_buf: 0,
            },
            Request::Open {
                kind: kind::TCP_LISTENER,
                local_port: 80,
                local_addr: [0; 4],
                oflags: 0,
                backlog: limits::SOMAXCONN,
                snd_buf: 4096,
                rcv_buf: 8192,
            },
            Request::SetConfig {
                addr: [10, 0, 2, 15],
                mask: [255, 255, 255, 0],
                gateway: [10, 0, 2, 2],
                dns: [10, 0, 2, 3],
            },
            Request::ClearConfig,
            Request::GetArp,
            Request::GetStats,
        ] {
            let b = encode_request(9, 0, &r).unwrap();
            assert_eq!(decode_request(&b), Ok((9, 0, r)));
        }
        assert_eq!(
            encode_request(7, 0, &Request::Info).unwrap(),
            [7, 0, 0, 0, 1, 0, 0, 0]
        );
        assert_eq!(
            encode_request(
                1,
                0,
                &Request::Open {
                    kind: 1,
                    local_port: 0x1e61,
                    local_addr: [0; 4],
                    oflags: 2,
                    backlog: 4096,
                    snd_buf: 0,
                    rcv_buf: 0,
                }
            )
            .unwrap(),
            [
                1, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0x61, 0x1e, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0x10, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0
            ]
        );
    }

    #[test]
    fn malformed_requests_are_errors_that_keep_the_txid() {
        assert_eq!(decode_request(&[]), Err(Malformed { txid: None }));
        assert_eq!(
            decode_request(&[5, 0, 0, 0, 1, 0]),
            Err(Malformed { txid: Some(5) })
        );
        assert_eq!(
            decode_request(&[5, 0, 0, 0, 99, 0, 0, 0]),
            Err(Malformed { txid: Some(5) }),
            "an unknown op"
        );
        assert_eq!(
            decode_request(&[5, 0, 0, 0, 1, 0, 0, 0, 0]),
            Err(Malformed { txid: Some(5) }),
            "Info has no body"
        );
        let mut open = encode_request(
            5,
            0,
            &Request::Open {
                kind: 1,
                local_port: 1,
                local_addr: [0; 4],
                oflags: 0,
                backlog: 0,
                snd_buf: 0,
                rcv_buf: 0,
            },
        )
        .unwrap();
        open.pop();
        assert_eq!(decode_request(&open), Err(Malformed { txid: Some(5) }));
    }

    #[test]
    fn replies_and_info_round_trip() {
        let i = Info {
            addr: [10, 0, 2, 15],
            mask: [255, 255, 255, 0],
            gateway: [10, 0, 2, 2],
            dns: [10, 0, 2, 3],
            mac: [1, 2, 3, 4, 5, 6],
            mtu: 1500,
            link: true,
            configured: true,
        };
        let b = encode_info(&i).unwrap();
        assert_eq!(b.len(), INFO_LEN);
        assert_eq!(decode_info(&b), Some(i));
        assert_eq!(decode_info(&b[..27]), None);
        let r = encode_reply(3, status::QUOTA, &b).unwrap();
        assert_eq!(decode_reply(&r), Some((3, status::QUOTA, &b[..])));
        assert_eq!(decode_reply(&[1, 2, 3]), None);
        assert_eq!(
            decode_open_reply(&encode_open_reply(49152, [0; 4]).unwrap()),
            Some((49152, [0; 4]))
        );
    }

    #[test]
    fn endpoint_messages_round_trip() {
        let s = encode_send_udp(5, [10, 0, 2, 2], 7, b"hello").unwrap();
        assert_eq!(
            decode_ep_request(&s),
            Some(EpRequest::SendUdp {
                cookie: 5,
                dst: [10, 0, 2, 2],
                port: 7,
                payload: b"hello"
            })
        );
        let e = encode_send_echo(6, [10, 0, 2, 2], 3, b"x").unwrap();
        assert_eq!(
            decode_ep_request(&e),
            Some(EpRequest::SendEcho {
                cookie: 6,
                dst: [10, 0, 2, 2],
                seq: 3,
                payload: b"x"
            })
        );
        assert_eq!(
            decode_ep_request(&encode_send_udp(1, [0; 4], 1, &vec![0; 1473]).unwrap()),
            None,
            "an oversize payload"
        );
        assert!(
            decode_ep_request(&encode_send_udp(1, [0; 4], 1, &vec![0; 1472]).unwrap()).is_some()
        );
        let r = encode_recv(2, [10, 0, 2, 2], 4000, b"abc").unwrap();
        assert_eq!(
            decode_ep_event(&r),
            Some(EpEvent::Recv {
                dropped: 2,
                src: [10, 0, 2, 2],
                port: 4000,
                payload: b"abc"
            })
        );
        let r = encode_echo_reply(0, [10, 0, 2, 2], 9, 64, b"pp").unwrap();
        assert_eq!(
            decode_ep_event(&r),
            Some(EpEvent::EchoReply {
                dropped: 0,
                src: [10, 0, 2, 2],
                seq: 9,
                ttl: 64,
                payload: b"pp"
            })
        );
        let n = encode_notice(notice::SEND_FAILED, 7, 5).unwrap();
        assert_eq!(
            decode_ep_event(&n),
            Some(EpEvent::Notice {
                code: 1,
                cookie: 7,
                detail: 5
            })
        );
        assert_eq!(decode_ep_event(&n[..15]), None);
        assert_eq!(decode_ep_event(&[0x77]), None);
        assert_eq!(decode_ep_event(&[]), None);
    }

    #[test]
    fn a_full_arp_table_round_trips_and_one_more_is_refused() {
        use super::limits::ARP_MAX;
        assert_eq!(
            ARP_MAX,
            netcore::NEIGH_MAX,
            "GetArp can say the whole neighbour table"
        );
        let rows: Vec<ArpRow> = (0..ARP_MAX as u32)
            .map(|i| {
                (
                    [10, 0, (i >> 8) as u8, i as u8],
                    [2, 0, 0, 0, 0, i as u8],
                    i,
                )
            })
            .collect();
        let b = encode_arp(&rows).unwrap();
        assert_eq!(b.len(), 4 + 16 * ARP_MAX, "16,388 bytes");
        assert!(b.len() <= abi::limits::MAX_MSG_BYTES);
        assert_eq!(
            decode_arp(&b).map(|r| r.collect::<Vec<_>>()),
            Some(rows.clone())
        );
        // a count of 1,025 is refused, whatever follows it
        let mut over = vec![0u8; 4 + 16 * (ARP_MAX + 1)];
        over[..4].copy_from_slice(&(ARP_MAX as u32 + 1).to_le_bytes());
        assert!(decode_arp(&over).is_none());
        // and an encoder given more than the table holds says only the table's worth
        let mut more = rows;
        more.push(([9; 4], [9; 6], 9));
        assert_eq!(
            decode_arp(&encode_arp(&more).unwrap()).map(|r| r.count()),
            Some(ARP_MAX)
        );
    }

    #[test]
    fn tables_round_trip() {
        let arp = vec![
            ([10, 0, 2, 2], [1, 2, 3, 4, 5, 6], 1234u32),
            ([10, 0, 2, 3], [6, 5, 4, 3, 2, 1], 0),
        ];
        assert_eq!(
            decode_arp(&encode_arp(&arp).unwrap()).map(|r| r.collect::<Vec<_>>()),
            Some(arp)
        );
        assert!(
            decode_arp(&[1, 0, 0, 0]).is_none(),
            "a count with no entries"
        );
        assert!(
            decode_arp(&[65, 0, 0, 0]).is_none(),
            "a count with no rows behind it"
        );
        let st = vec![(0u16, 5u64), (7, u64::MAX)];
        assert_eq!(
            decode_stats(&encode_stats(&st).unwrap()).map(|r| r.collect::<Vec<_>>()),
            Some(st)
        );
        assert!(decode_stats(&[2, 0, 0, 0, 0]).is_none());
    }

    #[test]
    fn no_decoder_panics_on_random_or_mutated_input() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let valid: Vec<Vec<u8>> = vec![
            encode_request(
                1,
                0,
                &Request::Open {
                    kind: 1,
                    local_port: 7,
                    local_addr: [1; 4],
                    oflags: 3,
                    backlog: 5,
                    snd_buf: 6,
                    rcv_buf: 7,
                },
            )
            .unwrap()
            .to_vec(),
            encode_request(
                2,
                0,
                &Request::SetConfig {
                    addr: [1; 4],
                    mask: [2; 4],
                    gateway: [3; 4],
                    dns: [4; 4],
                },
            )
            .unwrap()
            .to_vec(),
            encode_send_udp(1, [1; 4], 5, b"payload").unwrap().to_vec(),
            encode_recv(1, [1; 4], 5, b"payload").unwrap().to_vec(),
            encode_notice(1, 2, 3).unwrap().to_vec(),
            encode_arp(&[([1; 4], [2; 6], 3)]).unwrap().to_vec(),
            encode_stats(&[(1, 2)]).unwrap().to_vec(),
            encode_info(&Info {
                addr: [1; 4],
                mask: [2; 4],
                gateway: [3; 4],
                dns: [4; 4],
                mac: [5; 6],
                mtu: 1500,
                link: true,
                configured: false,
            })
            .unwrap()
            .to_vec(),
        ];
        for _ in 0..60_000 {
            let n = (next() % 100) as usize;
            let b: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            let _ = decode_request(&b);
            let _ = decode_ep_request(&b);
            let _ = decode_ep_event(&b);
            let _ = decode_reply(&b);
            let _ = decode_info(&b);
            let _ = decode_arp(&b).map(|r| r.count());
            let _ = decode_stats(&b).map(|r| r.count());
            let _ = decode_open_reply(&b);
        }
        for v in &valid {
            for cut in 0..v.len() {
                let b = &v[..cut];
                let _ = (
                    decode_request(b),
                    decode_ep_request(b),
                    decode_ep_event(b),
                    decode_info(b),
                    decode_arp(b).map(|r| r.count()),
                    decode_stats(b).map(|r| r.count()),
                );
            }
            for _ in 0..5_000 {
                let mut m = v.clone();
                let i = (next() as usize) % m.len();
                m[i] = next() as u8;
                let _ = (
                    decode_request(&m),
                    decode_ep_request(&m),
                    decode_ep_event(&m),
                    decode_info(&m),
                    decode_arp(&m).map(|r| r.count()),
                    decode_stats(&m).map(|r| r.count()),
                );
            }
        }
    }
}
