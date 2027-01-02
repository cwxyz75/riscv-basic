//! The decisions of the socket shim in the C library, kept pure so they are tested on the host (S9-SPEC 9): which `errno` a
//! native outcome becomes, how `sockaddr_in` and dotted quads are read and written, which socket options are accepted, and
//! which `poll` events a descriptor's state reports. The C library (`libc/src/socket.rs`) only applies them.
#![no_std]
#![forbid(unsafe_code)]

pub mod errno {
    pub const EINTR: i32 = 4;
    pub const EBADF: i32 = 9;
    pub const EAGAIN: i32 = 11;
    pub const ENOMEM: i32 = 12;
    pub const EACCES: i32 = 13;
    pub const EFAULT: i32 = 14;
    pub const EINVAL: i32 = 22;
    pub const ENFILE: i32 = 23;
    pub const EMFILE: i32 = 24;
    pub const ENOTTY: i32 = 25;
    pub const EPIPE: i32 = 32;
    pub const ENOTSOCK: i32 = 88;
    pub const EDESTADDRREQ: i32 = 89;
    pub const EMSGSIZE: i32 = 90;
    pub const ENOPROTOOPT: i32 = 92;
    pub const EPROTONOSUPPORT: i32 = 93;
    pub const EOPNOTSUPP: i32 = 95;
    pub const EAFNOSUPPORT: i32 = 97;
    pub const EADDRINUSE: i32 = 98;
    pub const EADDRNOTAVAIL: i32 = 99;
    pub const ENETDOWN: i32 = 100;
    pub const ENETUNREACH: i32 = 101;
    pub const ECONNRESET: i32 = 104;
    pub const ECONNABORTED: i32 = 103;
    pub const ENOBUFS: i32 = 105;
    pub const EISCONN: i32 = 106;
    pub const ENOTCONN: i32 = 107;
    pub const ETIMEDOUT: i32 = 110;
    pub const ECONNREFUSED: i32 = 111;
    pub const EHOSTUNREACH: i32 = 113;
    pub const EALREADY: i32 = 114;
    pub const EINPROGRESS: i32 = 115;
}
use errno::*;

/// A native stack status (`proto::net::status`, as an `i32`) to the `errno` a C program sees (S9-SPEC 9.5).
pub fn errno_of_status(s: i32) -> i32 {
    match s {
        1 => EINVAL,        // BadRequest: a library bug
        2 => EACCES,        // Refused
        3 => EADDRINUSE,    // AddrInUse
        4 => EMSGSIZE,      // TooBig
        5 => ENETUNREACH,   // NoRoute
        6 => EMFILE,        // Quota: this process has too many
        7 => ENETDOWN,      // NotConfigured
        8 => ENOBUFS,       // NoBuffers
        9 => EOPNOTSUPP,    // NotSupported
        10 => ECONNREFUSED, // ConnRefused
        11 => ETIMEDOUT,    // TimedOut
        12 => ECONNRESET,   // ConnReset
        13 => ENOTCONN,     // NotConnected
        14 => EISCONN,      // AlreadyConnected
        15 => EHOSTUNREACH, // HostUnreachable
        16 => EINVAL,       // BadHandle: a library bug
        17 => ENOBUFS,      // NoMemory: an allocation of the stack failed
        18 => ECONNABORTED, // Aborted: the failure was already reported
        20 => EINVAL,       // NotListening: a holder ended the listening (`shutdown(SHUT_RD)`)
        -109 => ENETDOWN,   // the registry's UNAVAILABLE: the stack is gone
        _ => EINVAL,
    }
}

/// A kernel status from a socket or channel call to an `errno` (SHOULD_WAIT is `EAGAIN`; NO_MEMORY and QUOTA are `ENOBUFS`).
pub fn errno_of_kernel(s: i32) -> i32 {
    match s {
        -1 | -2 => EBADF,    // BAD_HANDLE, WRONG_TYPE
        -3 => EACCES,        // ACCESS_DENIED
        -4 => EINVAL,        // INVALID_ARGS
        -5 | -15 => ENOBUFS, // NO_MEMORY, QUOTA (OD188: the job's queued-data limit)
        -6 => EAGAIN,        // SHOULD_WAIT
        -7 => EPIPE,         // PEER_CLOSED
        -9 => EMSGSIZE,      // TOO_BIG
        -10 => EPIPE,        // BAD_STATE (a write after our own shutdown)
        -12 => ETIMEDOUT,    // TIMED_OUT
        -14 | -18 => 4,      // EINTR: INTERRUPTED, and NOT_DELIVERED (a request a signal took back)
        _ => EINVAL,
    }
}

pub const AF_INET: u16 = 2;
pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOCK_NONBLOCK: i32 = 0o4000;
pub const SOCK_CLOEXEC: i32 = 0o2000000;
pub const SOCKADDR_IN_LEN: usize = 16;

/// `socket(domain, type, protocol)`: `Ok(kind)` with `kind` `SOCK_STREAM` or `SOCK_DGRAM`, or the `errno` (S9-SPEC 9.4).
pub fn check_socket_args(domain: i32, ty: i32, protocol: i32) -> Result<(i32, bool), i32> {
    if domain != i32::from(AF_INET) {
        return Err(EAFNOSUPPORT);
    }
    let nonblock = ty & SOCK_NONBLOCK != 0;
    let kind = ty & !(SOCK_NONBLOCK | SOCK_CLOEXEC);
    match (kind, protocol) {
        (SOCK_STREAM, 0 | 6) | (SOCK_DGRAM, 0 | 17) => Ok((kind, nonblock)),
        _ => Err(EPROTONOSUPPORT),
    }
}

/// Read a `struct sockaddr_in` (`family u16 | port be16 | addr[4] | zero[8]`): `(addr, port)`, or the `errno`.
pub fn parse_sockaddr_in(b: &[u8]) -> Result<([u8; 4], u16), i32> {
    if b.len() < SOCKADDR_IN_LEN {
        return Err(EINVAL);
    }
    if u16::from_ne_bytes([b[0], b[1]]) != AF_INET {
        return Err(EAFNOSUPPORT);
    }
    Ok(([b[4], b[5], b[6], b[7]], u16::from_be_bytes([b[2], b[3]])))
}

pub fn format_sockaddr_in(addr: [u8; 4], port: u16) -> [u8; SOCKADDR_IN_LEN] {
    let mut b = [0u8; SOCKADDR_IN_LEN];
    b[..2].copy_from_slice(&AF_INET.to_ne_bytes());
    b[2..4].copy_from_slice(&port.to_be_bytes());
    b[4..8].copy_from_slice(&addr);
    b
}

/// How long `getaddrinfo` may take, in milliseconds, as `RES_OPTIONS` (glibc's environment variable) bounds it: `timeout:N` seconds for each of
/// `attempts:M` tries (1 if not named), never more than `most`. Without `timeout:`, `most`.
pub fn resolve_bound_ms(options: &[u8], most: u64) -> u64 {
    let value = |name: &[u8]| {
        options
            .split(u8::is_ascii_whitespace)
            .filter_map(|o| o.strip_prefix(name))
            .filter_map(|v| core::str::from_utf8(v).ok()?.parse::<u64>().ok())
            .next_back()
    };
    match value(b"timeout:") {
        // (a zero is one, as glibc has it: no bound of nothing)
        Some(t) => t
            .max(1)
            .saturating_mul(value(b"attempts:").unwrap_or(1).max(1))
            .saturating_mul(1000)
            .min(most),
        None => most,
    }
}

/// `inet_pton(AF_INET, ...)`: strictly four decimal fields 0 to 255, no leading zeros beyond a lone `0`, nothing else.
pub fn inet_pton4(s: &[u8]) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut n = 0;
    for part in s.split(|&c| c == b'.') {
        if n == 4 || part.is_empty() || part.len() > 3 || (part.len() > 1 && part[0] == b'0') {
            return None;
        }
        let mut v = 0u32;
        for &c in part {
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + u32::from(c - b'0');
        }
        if v > 255 {
            return None;
        }
        out[n] = v as u8;
        n += 1;
    }
    (n == 4).then_some(out)
}

/// `inet_ntop(AF_INET, ...)` into `out`: the bytes written (no NUL), or `None` if `out` is too small.
pub fn inet_ntop4(a: [u8; 4], out: &mut [u8]) -> Option<usize> {
    let mut i = 0;
    for (k, v) in a.iter().enumerate() {
        if k > 0 {
            *out.get_mut(i)? = b'.';
            i += 1;
        }
        let digits = [*v / 100, *v / 10 % 10, *v % 10];
        let skip = if *v >= 100 {
            0
        } else if *v >= 10 {
            1
        } else {
            2
        };
        for d in &digits[skip..] {
            *out.get_mut(i)? = b'0' + d;
            i += 1;
        }
    }
    Some(i)
}

pub mod opt {
    pub const SOL_SOCKET: i32 = 1;
    pub const IPPROTO_TCP: i32 = 6;
    pub const SO_REUSEADDR: i32 = 2;
    pub const SO_TYPE: i32 = 3;
    pub const SO_ERROR: i32 = 4;
    pub const SO_BROADCAST: i32 = 6;
    pub const SO_SNDBUF: i32 = 7;
    pub const SO_RCVBUF: i32 = 8;
    pub const SO_KEEPALIVE: i32 = 9;
    pub const SO_OOBINLINE: i32 = 10;
    pub const SO_LINGER: i32 = 13;
    pub const SO_REUSEPORT: i32 = 15;
    pub const SO_RCVLOWAT: i32 = 18;
    pub const SO_RCVTIMEO: i32 = 20;
    pub const SO_SNDTIMEO: i32 = 21;
    pub const TCP_NODELAY: i32 = 1;
}

/// What `setsockopt` does with an option.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SetOpt {
    /// Accepted and meaningless (`SO_REUSEADDR`: the stack already lets a listener bind beside TIME-WAIT).
    Accept,
    /// Becomes the send or receive buffer size (clamped 4 to 64 KiB) at the next `connect` or `listen`.
    SndBuf(u32),
    RcvBuf(u32),
    /// `SO_RCVLOWAT` (T410): the receive end's low-water mark in bytes (a value below 1 is 1, as Linux's).
    RcvLowat(i32),
    /// `SO_RCVTIMEO` / `SO_SNDTIMEO` in milliseconds (0: none).
    RcvTimeoutMs(u64),
    SndTimeoutMs(u64),
    NoDelay(bool),
    /// `SO_LINGER` (every value is accepted, S9-SPEC 9.4 as amended on 2026-12-20).
    Linger(Linger),
}

/// What `SO_LINGER` asks of a close.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Linger {
    /// `l_onoff` 0, or a negative time (Linux waits for no time at all): the close drains in the background.
    #[default]
    Off,
    /// `{1, 0}`: the last close aborts the connection (an RST).
    Abort,
    /// `{1, n}`, `n > 0`: `close` waits up to `n` seconds for the peer to acknowledge every byte, then closes (`WatchDrain`).
    Wait(u32),
}

/// The decision for `setsockopt(level, name, value)` where `value` is the option bytes as the C program passed them.
pub fn set_option(level: i32, name: i32, value: &[u8]) -> Result<SetOpt, i32> {
    use opt::*;
    let int = || -> Result<i32, i32> {
        value
            .get(..4)
            .map(|b| i32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or(EINVAL)
    };
    match (level, name) {
        (SOL_SOCKET, SO_REUSEADDR) => Ok(SetOpt::Accept),
        (SOL_SOCKET, SO_SNDBUF) => Ok(SetOpt::SndBuf(int()?.max(0) as u32)),
        (SOL_SOCKET, SO_RCVBUF) => Ok(SetOpt::RcvBuf(int()?.max(0) as u32)),
        (SOL_SOCKET, SO_RCVLOWAT) => Ok(SetOpt::RcvLowat(int()?.max(1))),
        (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
            // struct timeval { long tv_sec; long tv_usec } on LP64: 16 bytes
            if value.len() < 16 {
                return Err(EINVAL);
            }
            let sec = i64::from_ne_bytes(value[..8].try_into().map_err(|_| EINVAL)?);
            let usec = i64::from_ne_bytes(value[8..16].try_into().map_err(|_| EINVAL)?);
            if sec < 0 || !(0..1_000_000).contains(&usec) {
                return Err(EINVAL);
            }
            let ms = (sec as u64)
                .saturating_mul(1000)
                .saturating_add(usec as u64 / 1000);
            Ok(if name == SO_RCVTIMEO {
                SetOpt::RcvTimeoutMs(ms)
            } else {
                SetOpt::SndTimeoutMs(ms)
            })
        }
        (SOL_SOCKET, SO_LINGER) => {
            if value.len() < 8 {
                return Err(EINVAL);
            }
            let on = i32::from_ne_bytes([value[0], value[1], value[2], value[3]]);
            let secs = i32::from_ne_bytes([value[4], value[5], value[6], value[7]]);
            Ok(SetOpt::Linger(match (on, secs) {
                (0, _) => Linger::Off,
                (_, 0) => Linger::Abort,
                (_, s) if s < 0 => Linger::Off,
                (_, s) => Linger::Wait(s as u32),
            }))
        }
        (SOL_SOCKET, SO_OOBINLINE) => Err(EOPNOTSUPP),
        (SOL_SOCKET, SO_BROADCAST | SO_KEEPALIVE | SO_REUSEPORT) => Err(ENOPROTOOPT),
        (IPPROTO_TCP, TCP_NODELAY) => Ok(SetOpt::NoDelay(int()? != 0)),
        _ => Err(ENOPROTOOPT),
    }
}

pub const POLLIN: i16 = 1;
pub const POLLOUT: i16 = 4;
pub const POLLERR: i16 = 8;
pub const POLLHUP: i16 = 16;
pub const POLLNVAL: i16 = 32;

/// What a stream descriptor reports (S9-SPEC 9.3). `readable`: the data socket has bytes, or has ended; `writable`: the data
/// socket has room; `failed`: a `Reset` arrived or the control channel closed without `PeerFin`.
pub fn poll_stream(want: i16, readable: bool, writable: bool, failed: bool) -> i16 {
    let mut r = 0;
    if readable {
        r |= POLLIN;
    }
    if writable {
        r |= POLLOUT;
    }
    if failed {
        r |= POLLERR | POLLHUP;
    }
    r & (want | POLLERR | POLLHUP)
}

pub const POLLPRI: i16 = 2;
pub const POLLRDNORM: i16 = 0x40;
pub const POLLRDBAND: i16 = 0x80;
pub const POLLWRNORM: i16 = 0x100;
pub const POLLWRBAND: i16 = 0x200;
/// The peer will send no more (Linux's; `poll` and epoll).
pub const POLLRDHUP: i16 = 0x2000;

/// What a descriptor's state is to `poll` and epoll (EPL1): the events that are true, given the signals of the object that carries its
/// bytes (or its arrivals) and what the library itself knows. As on Linux.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// The read end of a `pipe`.
    PipeRead,
    /// Its write end.
    PipeWrite,
    /// A two-way stream: a `socketpair`, a connected TCP stream, a standard stream given with both rights (the terminal).
    Duplex,
    /// A listener: its channel says when a connection waits.
    Listener,
    /// A datagram socket: its channel says when a datagram waits.
    Udp,
    /// A TCP stream (SKT1, S9-SPEC 9.3 as amended on 2026-12-20): the data socket's signals, and the four bits the stack sets on it (`proto::net::bits`).
    /// Connecting, it is writable once the connect has an outcome and never readable; failed, it is `POLLERR`; reset, or its stack dead (the socket
    /// peer-closed with neither `FIN` nor `RESET`), it is `POLLERR | POLLHUP`.
    Stream,
    /// A process handle (a `pidfd`, DSC5): readable once the process has ended (Linux's `POLLIN`), never writable.
    Process,
}

/// What the library knows that no signal says. For a stream (a `socketpair`, a connected AF_UNIX stream, TCP) the shut halves are the kernel socket's (SC3, OD467: READ is the
/// peer's write side shut, WRITE_SHUT and WRITE_CLOSED say so to every holder), so `shut_rd` and `shut_wr` are false there; they are a **message socket's** (AF_UNIX datagram
/// and sequenced packet, which have no kernel shutdown): the description event's bits.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Local {
    /// `shutdown(SHUT_RD)` was made on a message socket.
    pub shut_rd: bool,
    /// `shutdown(SHUT_WR)` was made on a message socket.
    pub shut_wr: bool,
    /// A connection that was reset, or lost.
    pub failed: bool,
}

/// Every event that is true of a `kind` with these signals (`abi::signals`), asked for or not.
pub fn events(kind: Kind, signals: u32, local: Local) -> i16 {
    use abi::signals as s;
    use proto::net::bits::{CONNECTED, CONNECT_FAILED, FIN, RESET};
    let has = |m: u32| signals & m != 0;
    let gone = has(s::PEER_CLOSED);
    let ended = has(s::PEER_CLOSED | s::WRITE_CLOSED);
    let mut r = 0;
    let mut set = |on: bool, e: i16| {
        if on {
            r |= e;
        }
    };
    match kind {
        Kind::PipeRead => {
            set(has(s::READABLE), POLLIN);
            set(ended, POLLHUP);
        }
        Kind::PipeWrite => {
            // (with the reader gone a write does not wait either)
            set(has(s::WRITABLE) || gone, POLLOUT);
            set(gone, POLLERR);
        }
        Kind::Duplex => {
            // (SC3: WRITE_SHUT is this end's own write side shut, by its `SHUT_WR` or the peer's `SHUT_RD`: a write would fail at once, so it does not wait)
            let shut_wr = local.shut_wr || has(s::WRITE_SHUT);
            set(ended || has(s::READABLE) || local.shut_rd, POLLIN);
            set(has(s::WRITABLE) || gone || shut_wr, POLLOUT);
            set(ended || local.shut_rd, POLLRDHUP);
            set(gone || ((ended || local.shut_rd) && shut_wr), POLLHUP);
            set(local.failed, POLLERR | POLLHUP);
        }
        Kind::Stream => {
            let bit = |b: u32| signals & b != 0;
            let up = bit(CONNECTED);
            let failed_connect = bit(CONNECT_FAILED);
            // (the stack's death: the socket gone with the connection neither finished nor reset)
            let dead = gone && !bit(FIN) && !bit(RESET);
            if !up && !failed_connect && !dead {
                // connecting (or never told): nothing, whatever the socket's own room says
            } else if !up {
                // the connect failed: the outcome is known, and it is an error
                set(true, POLLOUT | POLLERR);
            } else {
                let shut_wr = local.shut_wr || has(s::WRITE_SHUT);
                set(ended || has(s::READABLE) || local.shut_rd, POLLIN);
                set(has(s::WRITABLE) || gone || shut_wr, POLLOUT);
                set(ended || local.shut_rd, POLLRDHUP);
                set(gone || ((ended || local.shut_rd) && shut_wr), POLLHUP);
                set(bit(RESET) || dead, POLLERR | POLLHUP);
            }
        }
        Kind::Listener => {
            // (a connection waits: the stack's bit on the listener's channel, which it raises at every arrival and lowers when the queue is empty)
            // (a listener a holder ended (SC3, `shutdown(SHUT_RD)`) is what Linux's is: not readable, writable, hung up. The bit that says a connection waits stays up with it, for the accept that wakes)
            if has(proto::net::LISTENER_SHUT) {
                set(true, POLLOUT | POLLHUP);
            } else {
                set(has(proto::net::LISTENER_WAITING), POLLIN);
            }
            set(gone, POLLHUP);
        }
        Kind::Udp => {
            set(true, POLLOUT);
            set(has(s::READABLE), POLLIN);
            // a port unreachable came back for a connected socket (`proto::net::udp_bits::ERROR`; NET-SPEC 7.2): it is read with the error
            set(has(proto::net::udp_bits::ERROR), POLLERR);
            set(gone, POLLHUP);
        }
        Kind::Process => {
            set(has(s::TERMINATED), POLLIN);
        }
    }
    r
}

/// What is told of `all` events to a caller that asked for `want`: what it asked for, and errors and hangups whether it did or not. The
/// `NORM` names are the plain ones' other names.
pub fn reported(all: i16, want: i16) -> i16 {
    let mut all = all;
    if all & POLLIN != 0 {
        all |= POLLRDNORM;
    }
    if all & POLLOUT != 0 {
        all |= POLLWRNORM;
    }
    all & (want | POLLERR | POLLHUP)
}

/// The signals to bind for a caller that asked for `want`: those that each, coming up, add something it is told. So a binding is never
/// ready with nothing to report (which would make a wait spin), and nothing it would be told comes without one of them
/// (`tests/shim.rs`, every case).
pub fn signals_to_watch(kind: Kind, want: i16, local: Local, now: u32) -> u32 {
    use abi::signals as s;
    // (a stream's hangup is two levels together, the other end's write side shut (WRITE_CLOSED, or PEER_CLOSED) and this end's (WRITE_SHUT), SC3, and one call can raise both (a
    // shutdown of both halves): a level that is up is the baseline and is not watched (it cannot rise again), and each that is missing is watched when its rising changes what is
    // reported with the others up as well as with them as they are, so neither is missed. The one that rises first, alone, makes one look and no more)
    let linked = s::PEER_CLOSED | s::WRITE_CLOSED | s::WRITE_SHUT;
    let up = if kind == Kind::Duplex {
        now & linked
    } else {
        0
    };
    let all = if kind == Kind::Duplex {
        s::WRITE_CLOSED | s::WRITE_SHUT
    } else {
        0
    };
    let shown = |bits: u32| reported(events(kind, bits, local), want);
    [
        s::READABLE,
        s::WRITABLE,
        s::PEER_CLOSED,
        s::WRITE_CLOSED,
        s::TERMINATED,
        s::WRITE_SHUT,
        proto::net::udp_bits::ERROR,
        proto::net::LISTENER_WAITING,
        proto::net::LISTENER_SHUT,
    ]
    .into_iter()
    .filter(|&bit| {
        up & bit == 0
            && (shown(up | bit) != shown(up) || shown(up | all | bit) != shown(up | (all & !bit)))
    })
    .fold(0, |m, bit| m | bit)
}

/// What is true of a TCP stream whatever its socket's kernel signals say: its connection's own levels (`CONNECTED`, `CONNECT_FAILED`, `FIN`, `RESET`) are never cleared,
/// so a failed connect or a reset is ready with no rise to wait for. A registration told nothing by a binding (a level whose watched signals are all down, or
/// none: `stream_signals_to_watch` leaves out what cannot change what is reported) is still told this by its look.
pub fn stream_events_always(signals: u32, local: Local) -> i16 {
    // (the shut halves never come down, and one that is up is not watched (`stream_signals_to_watch`): what they say is told here, SC3)
    let linked = abi::signals::PEER_CLOSED | abi::signals::WRITE_CLOSED | abi::signals::WRITE_SHUT;
    events(
        Kind::Stream,
        signals & (proto::net::bits::LEVELS | linked),
        local,
    )
}

/// `signals_to_watch` for a TCP stream, given the signals of its data socket now (SKT1): its answer depends on which of the stream's bits are up, so the
/// baseline is what is up, not nothing. A kernel signal is watched when its rising changes what is reported (from the bits' state). A bit that is not up
/// is watched when its rising changes what is reported with the socket's own signals as they are now, **or** with every one of them up (a connecting
/// socket is writable, and `CONNECTED` is what makes it `POLLOUT`; a `POLLIN` request wakes for `CONNECTED` too, because the bytes that come after it
/// are watched only once it is up: the wake is one look, never a spin, since a bit that is up is a level that does not rise again and is not
/// watched).
pub fn stream_signals_to_watch(want: i16, local: Local, now: u32) -> u32 {
    use abi::signals as s;
    use proto::net::bits::{CONNECTED, CONNECT_FAILED, FIN, LEVELS, RESET};
    let kernel_bits = [
        s::READABLE,
        s::WRITABLE,
        s::PEER_CLOSED,
        s::WRITE_CLOSED,
        s::WRITE_SHUT,
    ];
    let all_kernel = kernel_bits.iter().fold(0, |m, b| m | b);
    // (SC3: the hangup of a stream is two levels together, the other side's write shut (WRITE_CLOSED, or PEER_CLOSED) and this end's (WRITE_SHUT), and each never comes down: the ones that
    // are up are part of the baseline and are not watched (a level that is up fires at the bind, and the look that tells it is `stream_events_always`'s), and each that is missing is
    // watched when its rising changes what is reported with the other up as well as with it as it is, whichever request `want` is: a hangup is reported for any)
    let linked = s::PEER_CLOSED | s::WRITE_CLOSED | s::WRITE_SHUT;
    let both = s::WRITE_CLOSED | s::WRITE_SHUT;
    let up = (now & LEVELS) | (now & linked);
    let shown = |bits: u32| reported(events(Kind::Stream, bits, local), want);
    let base = shown(up);
    let mut mask = kernel_bits
        .into_iter()
        .filter(|&bit| {
            if bit & linked == 0 {
                shown(up | bit) != base
            } else {
                up & bit == 0
                    && (shown(up | bit) != base
                        || shown(up | both | bit) != shown(up | (both & !bit)))
            }
        })
        .fold(0, |m, bit| m | bit);
    for bit in [CONNECTED, CONNECT_FAILED, FIN, RESET] {
        if up & bit != 0 {
            continue;
        }
        let rises = |kernel: u32| {
            reported(events(Kind::Stream, up | kernel | bit, local), want)
                != reported(events(Kind::Stream, up | kernel, local), want)
        };
        if rises(now & all_kernel) || rises(all_kernel) {
            mask |= bit;
        }
    }
    mask
}

/// How a stream's options reach the stack when `setsockopt` and `connect` race on one descriptor (SC1b). The invariant: **once every `setsockopt` and a
/// `connect` have returned, the stack's value of each option the stack keeps equals the last value a `setsockopt` accepted** (the library's own copy, under its
/// lock). The library never holds a lock across a call to the stack (CONCURRENCY rule 4), so the copy and the stack are two places and this protocol keeps
/// them together (the loop of step 2 is lock-free, not wait-free: it runs again only when a store landed during a call, so it ends once stores stop):
///
/// 1. A `setsockopt` changes the copy and calls [`bump`] in **one** hold of the lock that also says whether the socket has an endpoint, so it is wholly
///    before or wholly after the endpoint becomes the socket's.
/// 2. With an endpoint, it then calls the stack with the value [`read`] gives and, when the call returns, asks [`unchanged`]; if another `setsockopt` changed the
///    copy meanwhile, it calls again with the new value (the loop ends when no one changed it during a call: it runs once more only for each concurrent store).
/// 3. Without an endpoint it does nothing more; a `connect` records the generation when it reads the options for `begin_connect`, and after the endpoint is
///    the socket's it sends the options again if [`unchanged`] says the generation moved.
pub mod optsync {
    /// The options the stack keeps for every holder of a stream.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Opt {
        NoDelay,
        SndBuf,
        RcvBuf,
        LingerAbort,
    }

    /// Every option, in the order a `connect` sends them.
    pub const ALL: [Opt; 4] = [Opt::NoDelay, Opt::SndBuf, Opt::RcvBuf, Opt::LingerAbort];

    /// The library's copy of the options and the count of its changes.
    pub trait Stored {
        /// The copy's value of `o`, as the stack takes it (`proto::net::option`).
        fn value(&self, o: Opt) -> u32;
        fn generation(&self) -> u64;
        fn set_generation(&mut self, g: u64);
    }

    /// The copy was changed: its generation moves. Returns the new one.
    pub fn bump<S: Stored>(s: &mut S) -> u64 {
        let g = s.generation().wrapping_add(1);
        s.set_generation(g);
        g
    }

    /// The generation and the value of `o` together (one hold of the lock).
    pub fn read<S: Stored>(s: &S, o: Opt) -> (u64, u32) {
        (s.generation(), s.value(o))
    }

    /// Whether the copy is still as it was at generation `g`.
    pub fn unchanged<S: Stored>(s: &S, g: u64) -> bool {
        s.generation() == g
    }

    /// The call to the stack until no change of the copy overlaps it. `read` takes the generation and the value together (under the library's lock),
    /// `unchanged` asks whether the generation is still current (under it too), `tell` is the call to the stack. A failed call ends it with its error.
    pub fn converge<E>(
        mut read: impl FnMut() -> (u64, u32),
        mut unchanged: impl FnMut(u64) -> bool,
        mut tell: impl FnMut(u32) -> Result<(), E>,
    ) -> Result<(), E> {
        loop {
            let (g, v) = read();
            tell(v)?;
            if unchanged(g) {
                return Ok(());
            }
        }
    }
}
