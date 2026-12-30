//! AF_UNIX sockets, the pure half (SKT7, OD398, OD434; S9-SPEC 9.2 as amended on 2026-12-20): what `libc/src/unix.rs` decides with no machine under it.
//!
//! * **Addresses** ([`Addr`]): `struct sockaddr_un` read and written the way Linux does (an unnamed socket, a path, an abstract name whose first byte is NUL).
//! * **Messages**: the one message a stream or sequenced-packet `connect` writes to a listener's channel (the *hello*: who connects, padded to one fixed size so
//!   that every connection costs a queue the same), and a datagram (the sender's name, then the bytes).
//! * **The backlog** ([`capacity_for`]): the listener sets its channel's capacity so that the kernel's WRITABLE on the writer's end is up exactly while fewer than
//!   `backlog + 1` hellos are queued.
//! * **The abstract name's node**: the bytes in hex, in a hidden directory.
//! * **Errno tables** and **poll masks** for the three kinds of end.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod record;
pub mod rights;
pub mod streamrights;

use alloc::vec::Vec;
use sockshim::{reported, Local, POLLHUP, POLLIN, POLLOUT, POLLRDHUP};

pub mod errno {
    pub use sockshim::errno::*;
    pub const ENOENT: i32 = 2;
    pub const ENOTDIR: i32 = 20;
    pub const ENAMETOOLONG: i32 = 36;
    pub const ELOOP: i32 = 40;
    pub const EPROTOTYPE: i32 = 91;
    pub const ESOCKTNOSUPPORT: i32 = 94;
}
use errno::*;

pub const AF_UNIX: u16 = 1;
/// `SOCK_STREAM`, `SOCK_DGRAM` and `SOCK_SEQPACKET` as the C library numbers them.
pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOCK_SEQPACKET: i32 = 5;
/// The bytes of `sun_path`.
pub const SUN_PATH: usize = 108;
/// The longest `struct sockaddr_un` (`sizeof`): the family and `sun_path`.
pub const SOCKADDR_UN_MAX: usize = 2 + SUN_PATH;

// ---------------------------------------------------------------------------------------------------------- types

/// A socket's type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    Stream,
    Dgram,
    SeqPacket,
}

impl Ty {
    /// The `type` of `socket(2)`, flags removed.
    pub fn of_socket_type(t: i32) -> Option<Ty> {
        match t {
            SOCK_STREAM => Some(Ty::Stream),
            SOCK_DGRAM => Some(Ty::Dgram),
            SOCK_SEQPACKET => Some(Ty::SeqPacket),
            _ => None,
        }
    }

    pub fn socket_type(self) -> i32 {
        match self {
            Ty::Stream => SOCK_STREAM,
            Ty::Dgram => SOCK_DGRAM,
            Ty::SeqPacket => SOCK_SEQPACKET,
        }
    }

    /// The node's type byte (`proto::file::sock`).
    pub fn node_type(self) -> u8 {
        match self {
            Ty::Stream => proto::file::sock::STREAM,
            Ty::Dgram => proto::file::sock::DATAGRAM,
            Ty::SeqPacket => proto::file::sock::SEQPACKET,
        }
    }

    pub fn of_node_type(t: u8) -> Option<Ty> {
        match t {
            proto::file::sock::STREAM => Some(Ty::Stream),
            proto::file::sock::DATAGRAM => Some(Ty::Dgram),
            proto::file::sock::SEQPACKET => Some(Ty::SeqPacket),
            _ => None,
        }
    }

    /// A type that keeps message boundaries: its end is a channel's.
    pub fn is_message(self) -> bool {
        self != Ty::Stream
    }
}

/// `socket(AF_UNIX, ty, protocol)`: the type and `SOCK_NONBLOCK`, or the errno (Linux's `unix_create`: another protocol than 0 is `EPROTONOSUPPORT`, another type
/// `ESOCKTNOSUPPORT`).
pub fn check_socket_args(ty: i32, protocol: i32) -> Result<(Ty, bool), i32> {
    let nonblock = ty & sockshim::SOCK_NONBLOCK != 0;
    let kind = ty & !(sockshim::SOCK_NONBLOCK | sockshim::SOCK_CLOEXEC);
    if protocol != 0 {
        return Err(EPROTONOSUPPORT);
    }
    Ty::of_socket_type(kind)
        .map(|t| (t, nonblock))
        .ok_or(ESOCKTNOSUPPORT)
}

// ---------------------------------------------------------------------------------------------------------- addresses

/// An AF_UNIX address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Addr {
    /// No name (a socket never bound; a `socketpair`'s ends).
    Unnamed,
    /// A path in the file tree: the bytes before the NUL, never empty.
    Path(Vec<u8>),
    /// An abstract name: **every byte after the family, the leading NUL included** (as Linux counts it: the length is part of the name), so the name `"\0"` and `"\0\0"` differ.
    Abstract(Vec<u8>),
}

/// Read a `struct sockaddr_un` of `b.len()` bytes. A length under 2 or over 110 is `EINVAL`, as is another family. A length of exactly 2 is [`Addr::Unnamed`]
/// (an autobind, for `bind`; the other calls refuse it: [`Addr::named`]).
pub fn parse_sockaddr_un(b: &[u8]) -> Result<Addr, i32> {
    if b.len() < 2 || b.len() > SOCKADDR_UN_MAX {
        return Err(EINVAL);
    }
    if u16::from_ne_bytes([b[0], b[1]]) != AF_UNIX {
        return Err(EINVAL);
    }
    let path = &b[2..];
    if path.is_empty() {
        return Ok(Addr::Unnamed);
    }
    if path[0] == 0 {
        return Ok(Addr::Abstract(path.to_vec()));
    }
    let n = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    Ok(Addr::Path(path[..n].to_vec()))
}

/// A `struct sockaddr_un` as `getsockname` writes it: a path with its NUL, an abstract name as it is, an unnamed socket as the family alone.
pub fn format_sockaddr_un(a: &Addr) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&AF_UNIX.to_ne_bytes());
    match a {
        Addr::Unnamed => {}
        Addr::Path(p) => {
            v.extend_from_slice(p);
            v.push(0);
        }
        Addr::Abstract(n) => v.extend_from_slice(n),
    }
    v
}

impl Addr {
    /// The address of a call that needs a name (`connect`, `sendto`): the unnamed address is `EINVAL`, as Linux's.
    pub fn named(self) -> Result<Addr, i32> {
        match self {
            Addr::Unnamed => Err(EINVAL),
            a => Ok(a),
        }
    }

    fn kind_byte(&self) -> u8 {
        match self {
            Addr::Unnamed => 0,
            Addr::Path(_) => 1,
            Addr::Abstract(_) => 2,
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Addr::Unnamed => &[],
            Addr::Path(p) | Addr::Abstract(p) => p,
        }
    }

    fn of_wire(kind: u8, b: &[u8]) -> Option<Addr> {
        if b.len() > SUN_PATH {
            return None;
        }
        match kind {
            0 if b.is_empty() => Some(Addr::Unnamed),
            1 if !b.is_empty() && !b.contains(&0) => Some(Addr::Path(b.to_vec())),
            2 if !b.is_empty() && b[0] == 0 => Some(Addr::Abstract(b.to_vec())),
            _ => None,
        }
    }
}

/// The directory of the session's `/run` that holds the nodes of abstract names.
pub const ABSTRACT_DIR: &[u8] = b".abstract";

/// The name of the node of an abstract name: its bytes in lower-case hex (they may hold `/` and NUL), at most `2 * 108` bytes, within a component's 255.
pub fn abstract_node_name(name: &[u8]) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut v = Vec::with_capacity(name.len() * 2);
    for &c in name {
        v.push(HEX[usize::from(c >> 4)]);
        v.push(HEX[usize::from(c & 15)]);
    }
    v
}

/// The path of the node of an abstract name, below the session's `/run`.
pub fn abstract_node_path(name: &[u8]) -> Vec<u8> {
    let mut p = Vec::from(&b"/run/"[..]);
    p.extend_from_slice(ABSTRACT_DIR);
    p.push(b'/');
    p.extend_from_slice(&abstract_node_name(name));
    p
}

// ---------------------------------------------------------------------------------------------------------- messages

/// The version byte of a hello. 2 since the one-queue design (OQ4, OD464): a stream's hello carries one handle, its socket end (the rights ride
/// in the socket; version 1 carried two, the socket end and a side channel).
pub const WIRE_VERSION: u8 = HELLO_VERSION_ONE_QUEUE;

/// The version byte of a datagram's header (it did not change with the hello: OQ3).
pub const DGRAM_VERSION: u8 = 1;

/// A datagram's header whose message's **last handle is the sender's ticket** (`SCM_CREDENTIALS`, SGN7): [`DGRAM_VERSION`]'s layout.
pub const DGRAM_WITH_TICKET: u8 = 2;

/// The first version byte of a hello of the **one-queue design** (OQ3, OD464): a stream's hello carries one handle, its socket end, where version 1's carried two (the socket end and the side
/// channel).
pub const HELLO_VERSION_ONE_QUEUE: u8 = 2;

/// Which sort of connection a hello asks for (and so how many handles ride with it: a stream's socket end, a sequenced-packet's channel end).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelloKind {
    Stream,
    SeqPacket,
}

impl HelloKind {
    /// The handles that travel with the hello of this build's [`WIRE_VERSION`].
    pub fn handles(self) -> usize {
        self.handles_at(WIRE_VERSION)
    }

    /// The handles that travel with a hello of `version`: a stream's is one from the one-queue version ([`HELLO_VERSION_ONE_QUEUE`]) on, two before it (the socket end and the side channel).
    pub fn handles_at(self, version: u8) -> usize {
        match self {
            HelloKind::Stream if version < HELLO_VERSION_ONE_QUEUE => 2,
            _ => 1,
        }
    }

    pub fn of_ty(t: Ty) -> Option<HelloKind> {
        match t {
            Ty::Stream => Some(HelloKind::Stream),
            Ty::SeqPacket => Some(HelloKind::SeqPacket),
            Ty::Dgram => None,
        }
    }
}

/// The size of every hello, whatever the name: a listener's queue then holds `backlog + 1` of equal cost, which is what makes the backlog exact ([`capacity_for`]).
pub const HELLO_BYTES: usize = 128;
const HELLO_HEADER: usize = 6;

/// The hello a `connect` writes: `version, kind, name kind, 0, name length (u16 LE), name`, zero-padded to [`HELLO_BYTES`].
pub fn encode_hello(kind: HelloKind, from: &Addr) -> Result<[u8; HELLO_BYTES], i32> {
    encode_hello_at(WIRE_VERSION, kind, from)
}

/// [`encode_hello`] with the hello's `version` ([`WIRE_VERSION`] or [`HELLO_VERSION_ONE_QUEUE`]; the layout is the same).
pub fn encode_hello_at(
    version: u8,
    kind: HelloKind,
    from: &Addr,
) -> Result<[u8; HELLO_BYTES], i32> {
    let name = from.bytes();
    if name.len() > SUN_PATH {
        return Err(EINVAL);
    }
    let mut b = [0u8; HELLO_BYTES];
    b[0] = version;
    b[1] = match kind {
        HelloKind::Stream => 1,
        HelloKind::SeqPacket => 2,
    };
    b[2] = from.kind_byte();
    b[4..6].copy_from_slice(&(name.len() as u16).to_le_bytes());
    b[HELLO_HEADER..HELLO_HEADER + name.len()].copy_from_slice(name);
    Ok(b)
}

/// A hello read back, or `None` for anything the writer would not have made: the wrong size or version, an unknown kind, a name that does not fit its kind, padding that is
/// not zero. (A connector is any program that holds the node's handle: a listener trusts nothing in it.)
pub fn decode_hello(b: &[u8]) -> Option<(HelloKind, Addr)> {
    decode_hello_at(WIRE_VERSION, b)
}

/// [`decode_hello`] for a hello of exactly `version`: any other is refused.
pub fn decode_hello_at(version: u8, b: &[u8]) -> Option<(HelloKind, Addr)> {
    if b.len() != HELLO_BYTES || b[0] != version || b[3] != 0 {
        return None;
    }
    let kind = match b[1] {
        1 => HelloKind::Stream,
        2 => HelloKind::SeqPacket,
        _ => return None,
    };
    let n = usize::from(u16::from_le_bytes([b[4], b[5]]));
    if n > SUN_PATH {
        return None;
    }
    if b[HELLO_HEADER + n..].iter().any(|&c| c != 0) {
        return None;
    }
    Some((
        kind,
        Addr::of_wire(b[2], &b[HELLO_HEADER..HELLO_HEADER + n])?,
    ))
}

/// The most bytes of a datagram's header: `version, name kind, name length (u16 LE)` and a name of [`SUN_PATH`] bytes.
pub const DGRAM_HEADER_MAX: usize = 4 + SUN_PATH;
/// The largest datagram a program may send: the channel's largest message (`abi::limits::MAX_MSG_BYTES`) less the longest header. More is `EMSGSIZE`.
pub const DGRAM_MAX: usize = abi::limits::MAX_MSG_BYTES - DGRAM_HEADER_MAX;

/// The header of a datagram from `from`.
pub fn encode_dgram_header(from: &Addr, out: &mut Vec<u8>) -> Result<(), i32> {
    let name = from.bytes();
    if name.len() > SUN_PATH {
        return Err(EINVAL);
    }
    out.extend_from_slice(&[DGRAM_VERSION, from.kind_byte()]);
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(name);
    Ok(())
}

/// A datagram message read back: the sender's address and where the bytes start, or `None` for a message no sender here would make (a holder of the node's handle may write
/// anything: the receiver drops it).
pub fn decode_dgram(b: &[u8]) -> Option<(Addr, usize)> {
    if b.len() < 4 || (b[0] != DGRAM_VERSION && b[0] != DGRAM_WITH_TICKET) {
        return None;
    }
    let n = usize::from(u16::from_le_bytes([b[2], b[3]]));
    if n > SUN_PATH || b.len() < 4 + n {
        return None;
    }
    Some((Addr::of_wire(b[1], &b[4..4 + n])?, 4 + n))
}

// ---------------------------------------------------------------------------------------------------------- the backlog

/// Linux's `net.core.somaxconn`.
pub const SOMAXCONN: u32 = 4096;

/// The backlog `listen(fd, n)` means: a negative one is the largest, as Linux's unsigned compare makes it; one above the largest is the largest.
pub fn clamp_backlog(n: i32) -> u32 {
    if n < 0 {
        SOMAXCONN
    } else {
        (n as u32).min(SOMAXCONN)
    }
}

/// The capacity to set on a listener's channel, given the backlog, the cost of one hello in the queue (`ChannelInfo::queued_cost` with one queued) and the
/// channel's least capacity (`CHANNEL_CAPACITY_MIN`).
///
/// The kernel raises WRITABLE on the writer's end while the queue has room for `min` of cost beside what it holds: with `n` hellos queued, while
/// `n * cost + min <= min + backlog * cost`, that is `n <= backlog`. So a connector that waits for WRITABLE sees room while fewer than `backlog + 1` connections wait,
/// which is Linux's rule for `AF_UNIX` (`sk_receive_queue` longer than `sk_max_ack_backlog` is full). Connectors that pass the check together may queue more.
pub fn capacity_for(backlog: u32, hello_cost: u64, min: u64) -> u64 {
    min.saturating_add(u64::from(backlog).saturating_mul(hello_cost))
}

// ---------------------------------------------------------------------------------------------------------- user bits

/// The user bits of a channel end of an AF_UNIX socket, set on the **other** end with `object_signal_peer` (`abi::signals::USER_MASK`; bits 24 to 31 of the end's own signals).
pub mod bits {
    /// On the write end a node holds: the owner is listening (set by `listen`).
    pub const LISTENING: u32 = 1 << 24;
    /// The peer shut down its write side: no message follows the ones queued.
    pub const PEER_SHUT_WR: u32 = 1 << 25;
    /// The peer shut down its read side: a send to it fails with `EPIPE`.
    pub const PEER_SHUT_RD: u32 = 1 << 26;
}

// ---------------------------------------------------------------------------------------------------------- errno tables

/// A file-protocol status (`proto::file::status`) of the `MKSOCK` of a `bind`: the name taken is `EADDRINUSE`, a server that cannot hold a channel `EOPNOTSUPP`; the rest as a
/// `mkdir` of the same path would fail.
pub fn bind_errno(status: i32) -> Option<i32> {
    use proto::file::status as st;
    Some(match status {
        st::EXISTS => EADDRINUSE,
        -11 => EOPNOTSUPP, // NOT_SUPPORTED
        st::NOT_FOUND => ENOENT,
        st::NOT_DIRECTORY => ENOTDIR,
        st::NAME_TOO_LONG => ENAMETOOLONG,
        _ => return None,
    })
}

/// A file-protocol status of the `CONNSOCK` of a `connect` or a `sendto`. A node that is not a socket (a file, a directory) is `ECONNREFUSED`, as Linux's; a name that is not
/// there is `ENOENT`.
pub fn connect_errno(status: i32) -> Option<i32> {
    use proto::file::status as st;
    Some(match status {
        st::BAD_REQUEST | st::IS_DIRECTORY | st::IS_SOCKET => ECONNREFUSED,
        st::NOT_FOUND => ENOENT,
        st::NOT_DIRECTORY => ENOTDIR,
        st::NAME_TOO_LONG => ENAMETOOLONG,
        st::SYMLINK => ELOOP,
        -11 => ECONNREFUSED, // a server that holds no sockets has none to connect to
        _ => return None,
    })
}

/// The errno of a kernel status from a channel write or read on an AF_UNIX end: a closed peer on a connect or a datagram send is `ECONNREFUSED` (`connecting`) or `EPIPE`.
pub fn write_errno(status: i32, connecting: bool) -> i32 {
    match status {
        -7 => {
            if connecting {
                ECONNREFUSED
            } else {
                EPIPE
            }
        }
        -6 => EAGAIN,
        -9 => EMSGSIZE,
        -5 | -15 => ENOBUFS,
        s => sockshim::errno_of_kernel(s),
    }
}

// ---------------------------------------------------------------------------------------------------------- poll

/// What a descriptor of AF_UNIX is to `poll`: the signals of the channel an end reads (`rx`) and of the one it writes (`tx`, `None`: an unconnected datagram socket, which can
/// always send), and what the library knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsgKind {
    /// A bound listener: `POLLIN` while a connection waits.
    Listener,
    /// A datagram or sequenced-packet end.
    Message,
}

pub fn events(kind: MsgKind, rx: u32, tx: Option<u32>, local: Local) -> i16 {
    use abi::signals as s;
    let has = |m: u32| rx & m != 0;
    let mut r = 0;
    match kind {
        MsgKind::Listener => {
            // (no hangup: the write end's other holders going away, an unlinked name, is not the listener's end, as on Linux)
            if has(s::READABLE) {
                r |= POLLIN;
            }
        }
        MsgKind::Message => {
            let ended = has(s::PEER_CLOSED) || has(bits::PEER_SHUT_WR);
            if has(s::READABLE) || ended || local.shut_rd {
                r |= POLLIN;
            }
            if ended || local.shut_rd {
                r |= POLLRDHUP;
            }
            let (writable, gone) = match tx {
                Some(t) => (
                    t & s::WRITABLE != 0 || t & s::PEER_CLOSED != 0 || t & bits::PEER_SHUT_RD != 0,
                    has(s::PEER_CLOSED),
                ),
                None => (true, false),
            };
            if writable || local.shut_wr {
                r |= POLLOUT;
            }
            if gone || ((ended || local.shut_rd) && local.shut_wr) {
                r |= POLLHUP;
            }
        }
    }
    r
}

/// The signals to watch on each channel for a caller that asked for `want`: those whose rising adds something it is told (as `sockshim::signals_to_watch`).
pub fn signals_to_watch(kind: MsgKind, want: i16, has_tx: bool, local: Local) -> (u32, u32) {
    use abi::signals as s;
    let rx_all = [s::READABLE, s::PEER_CLOSED, bits::PEER_SHUT_WR];
    let tx_all = [s::WRITABLE, s::PEER_CLOSED, bits::PEER_SHUT_RD];
    let base_tx = if has_tx { Some(0) } else { None };
    let now = reported(events(kind, 0, base_tx, local), want);
    let rx = rx_all
        .into_iter()
        .filter(|&b| reported(events(kind, b, base_tx, local), want) != now)
        .fold(0, |m, b| m | b);
    let tx = if has_tx {
        tx_all
            .into_iter()
            .filter(|&b| reported(events(kind, 0, Some(b), local), want) != now)
            .fold(0, |m, b| m | b)
    } else {
        0
    };
    (rx, tx)
}
