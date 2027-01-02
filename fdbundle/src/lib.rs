//! The descriptor bundle (DSC2, OD428; S4-SPEC, the amendments of 2026-12-20 (second) and 2026-12-30 (sixth)): how a program passes its open
//! descriptions to a program it starts. A bundle is **a channel's worth of messages**, each message a header and records, each record one open description
//! (not one descriptor): its kind, its flags, the descriptor numbers that share it, a body the kind needs and the handles it holds.
//! The shell and the launcher pass the channel on unread; only the program that writes it and the program that reads it look inside.
//!
//! **Wire format** (little-endian, no alignment):
//!
//! ```text
//! message : version:u16 (1), reserved:u16 (0), count:u32, then `count` records
//! record  : kind:u16, handles:u16, len:u32, flags:u32, nnum:u32, then `len` bytes: nnum numbers (u32 each), then the body
//! ```
//!
//! A message holds at most [`MAX_MESSAGE_BYTES`] bytes and [`MAX_MESSAGE_HANDLES`] handles; a record's handles are in the same message as the
//! record, in order. The kinds and their bodies are in [`Body`]; [`Writer`] makes the messages and [`Decoder`] reads them.
//!
//! **The reader trusts nothing.** A record of an unknown kind, with flag bits or a body it does not understand, with a wrong number of handles,
//! with a number given twice (in the record, or by an earlier one) or past [`MAX_NUMBER`], or that the consumer refuses, is *refused*: its
//! handles are closed (through the `close` the caller passes) and the program starts without it. A refused record never refuses the program or
//! the records after it. Every handle of a message is either handed to the consumer in a record it accepted or closed here; the tests count.
//!
//! **Handles are the caller's.** The writer takes handle values and never closes one; the reader closes only what it did not hand over.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;

/// The version of a message's header. 3 (OQ4, OD464): a connected AF_UNIX stream's record (role 3) holds one handle, its socket (the one-queue design: its rights ride in the socket,
/// there is no side channel); 2 was the record with two (the socket and the side channel), and 2 before it changed the socket record (SKT3) and the unix record's options (SKT7:
/// time-outs, buffer sizes, reuse). A reader refuses any other version.
pub const VERSION: u16 = VERSION_ONE_QUEUE;
/// The first version of a header of the **one-queue design** (OQ3, OD464): a connected stream's record (role 3) holds one handle, its socket, where version 2's held two (the socket and the
/// side channel; [`unix_role_handles_at`]).
pub const VERSION_ONE_QUEUE: u16 = 3;
/// The most bytes of a message (`abi::limits::MAX_MSG_BYTES`) and the most handles (`MAX_MSG_HANDLES`).
pub const MAX_MESSAGE_BYTES: usize = abi::limits::MAX_MSG_BYTES;
pub const MAX_MESSAGE_HANDLES: usize = abi::limits::MAX_MSG_HANDLES;
/// Descriptor numbers are below this (Linux's `nr_open`, the hard limit of RLIMIT_NOFILE).
pub const MAX_NUMBER: u32 = 1 << 20;
/// The most numbers one record names: a description at more numbers has the rest in [`Body::Alias`] records.
pub const MAX_NUMBERS: usize = 4096;
/// The most registrations one [`Body::EpollRegs`] record holds.
pub const MAX_REGS: usize = 2048;
/// The longest path a record carries (a file's, or the working directory's).
pub const MAX_PATH: usize = 16 * 1024;

const MSG_HEADER: usize = 8;
const REC_HEADER: usize = 16;
const REG_BYTES: usize = 16;

/// Flag bits every kind has.
pub mod flags {
    /// `O_NONBLOCK`.
    pub const NONBLOCK: u32 = 1 << 0;
    /// A file: opened for reading, for writing; every write goes to its end (a file with no stream).
    pub const FILE_READ: u32 = 1 << 1;
    pub const FILE_WRITE: u32 = 1 << 2;
    pub const FILE_APPEND: u32 = 1 << 3;
    /// The file is a directory opened with `O_DIRECTORY` (its connection keeps the right to enumerate).
    pub const FILE_DIRECTORY: u32 = 1 << 5;
    /// A pipe's end or a standard stream: it is the terminal; it is an end of a `socketpair`. (Bits 3 and 4 were the read half's and write half's shut state: since SC3 a stream's
    /// shut halves are the kernel socket's, so those bits are not defined and a record that has them is refused.)
    pub const PIPE_TTY: u32 = 1 << 1;
    pub const PIPE_PAIR: u32 = 1 << 2;
    /// An eventfd counts like a semaphore.
    pub const EVENT_SEMAPHORE: u32 = 1 << 1;
    /// The flags the record's other bits give (`NONBLOCK`) are shared with the other holders of the description (DSC3): the **last** handle of the
    /// record is the description's event, whose user bits are the flags, and those bits, not these, are what the description's flags are. A pipe's end, a network socket, an
    /// eventfd, a timerfd, a signalfd or a pidfd can have it; a record of another kind that has it is refused.
    pub const SHARED: u32 = 1 << 31;
    /// A network socket (SKT3), the same bits as an AF_UNIX record's: its read half, its write half is shut (`shutdown`): a datagram socket's; a TCP stream's are the kernel socket's (SC3) and never set.
    pub const SOCK_SHUT_RD: u32 = 1 << 3;
    pub const SOCK_SHUT_WR: u32 = 1 << 4;
    /// An AF_UNIX socket (SKT7): `O_NONBLOCK`, and the two halves shut (a message socket's: a connected stream's are the kernel socket's, SC3).
    pub const UNIX_SHUT_RD: u32 = 1 << 3;
    pub const UNIX_SHUT_WR: u32 = 1 << 4;
    /// A pidfd whose process was known to be over when the record was made (no handle: it was not kept).
    pub const PID_ENDED: u32 = 1 << 1;
}

/// Which way a pipe's end goes (the rights its handle has).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Read,
    Write,
    Duplex,
}

/// What a network socket is (SKT3), and so which handles its record holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SockKind {
    /// A stream socket with no endpoint yet (made, perhaps bound): no handle.
    Stream,
    /// A datagram socket with no endpoint yet: no handle.
    Datagram,
    /// A TCP connection (connecting, connected or over): its endpoint's channel and its socket, in that order (2 handles).
    Connection,
    /// A listening socket: the listener's channel (1 handle).
    Listener,
    /// A datagram endpoint: its channel (1 handle).
    Udp,
}

impl SockKind {
    /// How many handles the record holds beside the description event.
    pub const fn handles(self) -> usize {
        match self {
            SockKind::Stream | SockKind::Datagram => 0,
            SockKind::Listener | SockKind::Udp => 1,
            SockKind::Connection => 2,
        }
    }
}

/// What a network socket carries across a started program (SKT3): what the stack's record does not hold (`Query` gives the rest: addresses, the pending error, the options it
/// keeps). The time-outs and the time of a lingering close are copied: the receiving program's own, as after a `fork`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketBody {
    pub kind: SockKind,
    /// `SO_RCVTIMEO` and `SO_SNDTIMEO` in milliseconds (0: none).
    pub rcv_ms: u64,
    pub snd_ms: u64,
    /// `SO_LINGER`: 0 off, 1 `{1, 0}` (the stack aborts at the last close), 2 a positive time, `linger_secs`.
    pub linger: u8,
    pub linger_secs: u32,
    /// `SO_SNDBUF` and `SO_RCVBUF` as stored (0: never set) and `TCP_NODELAY`, which a socket with no endpoint still has to give to the one it makes.
    pub snd_buf: u32,
    pub rcv_buf: u32,
    pub nodelay: bool,
    /// The address it was bound to (a datagram endpoint's and a listener's port are in it).
    pub bound: Option<([u8; 4], u16)>,
}

const SOCKET_BODY: usize = 38;

/// One registration of an epoll set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reg {
    pub fd: u32,
    pub events: u32,
    pub data: u64,
}

/// A list of registrations: borrowed from the sender's own, or read from the wire.
#[derive(Clone, Copy, Debug)]
pub enum Regs<'a> {
    Slice(&'a [Reg]),
    Wire(&'a [u8]),
}

impl Regs<'_> {
    pub fn len(&self) -> usize {
        match self {
            Regs::Slice(s) => s.len(),
            Regs::Wire(b) => b.len() / REG_BYTES,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = Reg> + '_ {
        let (a, b) = match self {
            Regs::Slice(s) => (Some(s.iter().copied()), None),
            Regs::Wire(w) => (
                None,
                Some((0..w.len() / REG_BYTES).map(|i| Reg {
                    fd: rd_u32(w, i * REG_BYTES),
                    events: rd_u32(w, i * REG_BYTES + 4),
                    data: rd_u64(w, i * REG_BYTES + 8),
                })),
            ),
        };
        a.into_iter().flatten().chain(b.into_iter().flatten())
    }
}

impl PartialEq for Regs<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().zip(other.iter()).all(|(a, b)| a == b)
    }
}

/// What a record says its description is, with the body the kind needs (the handles it holds are the record's `handles`).
#[derive(Clone, Debug, PartialEq)]
pub enum Body<'a> {
    /// An open file: its connection, and its stream if it has one (1 or 2 handles). `off` is the offset of a file with no stream; `path` the
    /// absolute path it was opened by, if the opener knew it.
    File { off: u64, path: Option<&'a [u8]> },
    /// A pipe's end, a standard stream or a `socketpair`'s end: the socket end (1 handle).
    Pipe { way: Way },
    /// An eventfd: its event and the VMO of its counter (2 handles, in that order).
    Event,
    /// A timerfd: the timer (1 handle) and the clock it was made on.
    Timer { clock: i32 },
    /// A signalfd (no handle): the mask. The receiver hears its own signals.
    Signal { mask: u64 },
    /// A pidfd (DSC5): the process handle (1 handle, none with [`flags::PID_ENDED`]) and the process's pid and koid (the number its `waitid(P_PIDFD)` finds a child by).
    Pid { pid: u32, koid: u64 },
    /// A memfd (DSC5): its VMO and its stream (2 handles, in that order). The seals are the VMO's own, whoever holds it.
    Memfd,
    /// An AF_UNIX socket (SKT7): `ty` (1 stream, 2 datagram, 5 sequenced packet), `role` (what it is and so which handles it holds, see [`unix_role_handles`]), its own name and its peer's, as
    /// `struct sockaddr_un` bytes (at most [`MAX_UNIX_ADDR`] each; the peer's only when `has_peer`).
    Unix {
        ty: u8,
        role: u8,
        local: &'a [u8],
        peer: Option<&'a [u8]>,
        opts: UnixOpts,
    },
    /// An epoll set (no handle). Its registrations follow, in [`Body::EpollRegs`] records, which the receiver applies last.
    Epoll,
    /// Registrations of the epoll set at descriptor `set`.
    EpollRegs { set: u32, regs: Regs<'a> },
    /// A network socket (SKT3): [`SockKind::handles`] handles.
    Socket(SocketBody),
    /// More numbers for the description that has the number `of`.
    Alias { of: u32 },
    /// The working directory (1 handle: its connection) and its path from the root. No numbers.
    Cwd { path: &'a [u8] },
    /// What an `exec` keeps of the process's own state (SGN9): the signal mask and the ignored signals (bit `n - 1` for signal `n`) and the
    /// file-creation mask. No handles, no numbers.
    Kept {
        blocked: u64,
        ignored: u64,
        umask: u32,
    },
    /// An `fcntl` lock owner (STR13): the file it locks, what it may lock and whether the receiver releases it at once (a descriptor of the file
    /// was close-on-exec). 1 handle: the owner's channel. No numbers.
    LockOwner {
        dev: u64,
        ino: u64,
        can: u32,
        release: bool,
    },
    /// The event whose koid is the process's deadlock token (1 handle). No numbers.
    LockToken,
    /// The registration with the process server of the listening socket at descriptor `at`, which an `exec` keeps (1 handle: the end the
    /// server watches). No numbers.
    Listening { at: u32 },
    /// `alarm`'s next expiry on the monotonic clock and its interval, in nanoseconds (SGN5: what `exec` hands the program). No handle, no number.
    Alarm { value: u64, period: u64 },
}

const K_FILE: u16 = 1;
const K_PIPE: u16 = 2;
const K_EVENT: u16 = 3;
const K_TIMER: u16 = 4;
const K_SIGNAL: u16 = 5;
const K_EPOLL: u16 = 6;
const K_EPOLL_REGS: u16 = 7;
const K_ALIAS: u16 = 8;
const K_CWD: u16 = 9;
const K_PID: u16 = 10;
const K_MEMFD: u16 = 11;
const K_UNIX: u16 = 12;
const K_ALARM: u16 = 14;
const K_KEPT: u16 = 15;
const K_LOCK_OWNER: u16 = 16;
const K_LOCK_TOKEN: u16 = 17;
// (18 was a child's record: the process server says what children an `exec`'s program has)
const K_LISTENING: u16 = 19;
// (20 was a wall-clock timerfd's turning, until the kernel turns it: CLK1. Not reused)

/// The longest `struct sockaddr_un` a record carries (the family and 108 bytes of path).
pub const MAX_UNIX_ADDR: usize = 110;

/// The socket options of an AF_UNIX description that a started program keeps (`SO_RCVTIMEO` and `SO_SNDTIMEO` in milliseconds, the buffer sizes as set (0: never set), `SO_REUSEADDR`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnixOpts {
    pub rcv_ms: u64,
    pub snd_ms: u64,
    pub rcvbuf: u32,
    pub sndbuf: u32,
    pub reuse: bool,
    /// Not an option: the peer's PID as this description has resolved it (`SO_PEERCRED`; 0: not known).
    pub peer_pid: u32,
}

/// The bytes the options take in a record.
const UNIX_OPTS_BYTES: usize = 29;

/// How many handles an AF_UNIX record of `role` holds (the shared flags' event not counted), or `None` for a role that does not exist, in a record of this build's header [`VERSION`]
/// ([`unix_role_handles_at`]). The roles: 0 a socket that was only made, 1 bound, 2 listening
/// (1 handle, the channel it reads), 3 a connected stream (its kernel socket: one handle, its rights ride in it), 4 a message socket whose one channel end is both its reading and its writing end, 5 one
/// that reads one channel and writes another (2), 6 one that only reads, 7 one that only writes (1), 8 neither. **Bit 7 of the role** ([`UNIX_RECORD`], D31): the description has a record in `unixd`,
/// and its handle `R` is one more, the last of the role's.
pub const fn unix_role_handles(role: u8) -> Option<usize> {
    unix_role_handles_at(VERSION, role)
}

/// [`unix_role_handles`] for a record of header `version`: from the one-queue version ([`VERSION_ONE_QUEUE`], 3) on a connected stream (role 3) holds one handle, its socket; before it, two (the
/// socket and its side channel).
pub const fn unix_role_handles_at(version: u16, role: u8) -> Option<usize> {
    let more = (role >> 7) as usize;
    match role & 0x7f {
        0 | 8 => Some(more),
        1 | 2 | 4 | 6 | 7 => Some(1 + more),
        3 if version >= VERSION_ONE_QUEUE => Some(1 + more),
        3 | 5 => Some(2 + more),
        _ => None,
    }
}

/// The bit of an AF_UNIX record's role that says the description has a record in `unixd` and holds `R`, the last of its handles (D31).
pub const UNIX_RECORD: u8 = 0x80;
const K_SOCKET: u16 = 13;

/// Why a record or a message could not be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A record that cannot fit in one message (a path over [`MAX_PATH`], more handles than a message holds).
    TooBig,
    /// A record that no reader would accept (a number past [`MAX_NUMBER`], none, or one given twice).
    Invalid,
    NoMemory,
}

fn rd_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn rd_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn rd_u64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

fn put(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
    out.try_reserve(bytes.len()).map_err(|_| Error::NoMemory)?;
    out.extend_from_slice(bytes);
    Ok(())
}

/// A message: its bytes and the handles that go with it (in the order the records name them).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub bytes: Vec<u8>,
    pub handles: Vec<u64>,
}

/// What [`without_skipped`] made of a message.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stripped {
    /// The message with only the records whose handles all came.
    pub message: Message,
    /// Handles that belonged to a record that was left out (their record had a handle that was skipped): the caller closes them.
    pub unused: Vec<u64>,
    /// At least one record was left out.
    pub dropped: bool,
}

/// A message `bytes` of a bundle and `handles`, the duplicates of the message's handles in order, in which **0 stands for a handle that was skipped** (a `channel_read` PEEK|DUP
/// does not duplicate a handle without DUPLICATE): the message without the records that name a skipped handle, so that the handles it still has are the ones its records say (a
/// record's handles follow one another in the message's list). `None` for a message that is not a well-formed one of this [`VERSION`] (the caller closes every handle).
pub fn without_skipped(bytes: &[u8], handles: &[u64]) -> Option<Stripped> {
    if bytes.len() < MSG_HEADER || rd_u16(bytes, 0) != VERSION || rd_u16(bytes, 2) != 0 {
        return None;
    }
    let count = rd_u32(bytes, 4);
    let mut out = Stripped::default();
    out.message.bytes.try_reserve(bytes.len()).ok()?;
    out.message.bytes.extend_from_slice(&bytes[..MSG_HEADER]);
    let (mut at, mut next, mut kept) = (MSG_HEADER, 0usize, 0u32);
    for _ in 0..count {
        if bytes.len() - at < REC_HEADER {
            return None;
        }
        let nh = rd_u16(bytes, at + 2) as usize;
        let len = rd_u32(bytes, at + 4) as usize;
        if len > bytes.len() - at - REC_HEADER || nh > handles.len() - next {
            return None;
        }
        let rec = &bytes[at..at + REC_HEADER + len];
        let mine = &handles[next..next + nh];
        at += REC_HEADER + len;
        next += nh;
        if mine.contains(&0) {
            out.unused.try_reserve(nh).ok()?;
            out.unused.extend(mine.iter().copied().filter(|&h| h != 0));
            out.dropped = true;
        } else {
            out.message.bytes.try_reserve(rec.len()).ok()?;
            out.message.bytes.extend_from_slice(rec);
            out.message.handles.try_reserve(nh).ok()?;
            out.message.handles.extend_from_slice(mine);
            kept += 1;
        }
    }
    // (handles the records did not name are the message's own and kept as they come: the decoder closes them)
    let rest = &handles[next..];
    out.message.handles.try_reserve(rest.len()).ok()?;
    out.message
        .handles
        .extend(rest.iter().copied().filter(|&h| h != 0));
    out.message.bytes[4..8].copy_from_slice(&kept.to_le_bytes());
    Some(out)
}

/// One standard stream for [`Writer::standard`]: a pipe's or the terminal's end, which way it goes (the rights its handle has) and whether it is the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct End {
    pub handle: u64,
    pub way: Way,
    pub tty: bool,
}

/// An open file for [`Writer::given`]: its connection, its stream (0: a file with no stored data, read and written by message) and what it was opened for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileEnd<'a> {
    pub conn: u64,
    pub stream: u64,
    pub read: bool,
    pub write: bool,
    pub append: bool,
    /// The offset of a file with no stream (a file with one has the stream's).
    pub off: u64,
    /// The absolute path it was opened by.
    pub path: &'a [u8],
}

/// What [`Writer::given`] is given at one of descriptors 0, 1 and 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Given<'a> {
    End(End),
    File(FileEnd<'a>),
}

impl Given<'_> {
    /// The handle that says which description it is.
    fn handle(&self) -> u64 {
        match self {
            Given::End(e) => e.handle,
            Given::File(f) => f.conn,
        }
    }
}

/// Makes the messages of a bundle.
#[derive(Default)]
pub struct Writer {
    done: Vec<Message>,
    cur: Message,
    count: u32,
}

impl Writer {
    pub fn new() -> Writer {
        Writer::default()
    }

    fn start(&mut self) -> Result<(), Error> {
        if self.cur.bytes.is_empty() {
            put(&mut self.cur.bytes, &[0; MSG_HEADER])?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Error> {
        if self.count == 0 {
            return Ok(());
        }
        self.cur.bytes[0..2].copy_from_slice(&VERSION.to_le_bytes());
        self.cur.bytes[4..8].copy_from_slice(&self.count.to_le_bytes());
        self.done.try_reserve(1).map_err(|_| Error::NoMemory)?;
        self.done.push(core::mem::take(&mut self.cur));
        self.count = 0;
        Ok(())
    }

    /// Append one record. A record that does not fit what is left of the message starts the next one.
    fn record(
        &mut self,
        kind: u16,
        flags: u32,
        numbers: &[u32],
        body: &[u8],
        handles: &[u64],
    ) -> Result<(), Error> {
        let len = numbers.len() * 4 + body.len();
        if MSG_HEADER + REC_HEADER + len > MAX_MESSAGE_BYTES || handles.len() > MAX_MESSAGE_HANDLES
        {
            return Err(Error::TooBig);
        }
        if self.cur.bytes.len() + REC_HEADER + len > MAX_MESSAGE_BYTES
            || self.cur.handles.len() + handles.len() > MAX_MESSAGE_HANDLES
        {
            self.flush()?;
        }
        self.start()?;
        let mut head = [0u8; REC_HEADER];
        head[0..2].copy_from_slice(&kind.to_le_bytes());
        head[2..4].copy_from_slice(&(handles.len() as u16).to_le_bytes());
        head[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        head[8..12].copy_from_slice(&flags.to_le_bytes());
        head[12..16].copy_from_slice(&(numbers.len() as u32).to_le_bytes());
        self.cur
            .handles
            .try_reserve(handles.len())
            .map_err(|_| Error::NoMemory)?;
        self.cur
            .bytes
            .try_reserve(REC_HEADER + len)
            .map_err(|_| Error::NoMemory)?;
        self.cur.bytes.extend_from_slice(&head);
        for n in numbers {
            self.cur.bytes.extend_from_slice(&n.to_le_bytes());
        }
        self.cur.bytes.extend_from_slice(body);
        self.cur.handles.extend_from_slice(handles);
        self.count += 1;
        Ok(())
    }

    /// Write the description `body` at `numbers` (at least one, each below [`MAX_NUMBER`], none twice), holding `handles`. A description at more
    /// than [`MAX_NUMBERS`] numbers has the rest in alias records. [`Body::Alias`] and [`Body::Cwd`] are written by their own calls, and
    /// [`Body::EpollRegs`] by [`Writer::epoll_regs`].
    pub fn description(
        &mut self,
        flags: u32,
        numbers: &[u32],
        body: &Body<'_>,
        handles: &[u64],
    ) -> Result<(), Error> {
        if numbers.is_empty() || numbers.iter().any(|&n| n >= MAX_NUMBER) {
            return Err(Error::Invalid);
        }
        let mut b = Vec::new();
        let kind = match body {
            Body::File { off, path } => {
                put(&mut b, &off.to_le_bytes())?;
                let p = path.unwrap_or(&[]);
                if p.len() > MAX_PATH {
                    return Err(Error::TooBig);
                }
                put(&mut b, &[u8::from(path.is_some())])?;
                put(&mut b, &(p.len() as u32).to_le_bytes())?;
                put(&mut b, p)?;
                K_FILE
            }
            Body::Pipe { way } => {
                let w = match way {
                    Way::Read => 0,
                    Way::Write => 1,
                    Way::Duplex => 2,
                };
                put(&mut b, &[w])?;
                K_PIPE
            }
            Body::Event => K_EVENT,
            Body::Timer { clock } => {
                put(&mut b, &clock.to_le_bytes())?;
                K_TIMER
            }
            Body::Signal { mask } => {
                put(&mut b, &mask.to_le_bytes())?;
                K_SIGNAL
            }
            Body::Pid { pid, koid } => {
                put(&mut b, &pid.to_le_bytes())?;
                put(&mut b, &koid.to_le_bytes())?;
                K_PID
            }
            Body::Memfd => K_MEMFD,
            Body::Unix {
                ty,
                role,
                local,
                peer,
                opts,
            } => {
                let p = peer.unwrap_or(&[]);
                if local.len() > MAX_UNIX_ADDR || p.len() > MAX_UNIX_ADDR {
                    return Err(Error::TooBig);
                }
                put(
                    &mut b,
                    &[
                        *ty,
                        *role,
                        local.len() as u8,
                        u8::from(peer.is_some()),
                        p.len() as u8,
                    ],
                )?;
                put(&mut b, &opts.rcv_ms.to_le_bytes())?;
                put(&mut b, &opts.snd_ms.to_le_bytes())?;
                put(&mut b, &opts.rcvbuf.to_le_bytes())?;
                put(&mut b, &opts.sndbuf.to_le_bytes())?;
                put(&mut b, &[u8::from(opts.reuse)])?;
                put(&mut b, &opts.peer_pid.to_le_bytes())?;
                put(&mut b, local)?;
                put(&mut b, p)?;
                K_UNIX
            }
            Body::Socket(k) => {
                if handles.len() != k.kind.handles() + usize::from(flags & flags::SHARED != 0) {
                    return Err(Error::Invalid);
                }
                put(
                    &mut b,
                    &[
                        match k.kind {
                            SockKind::Stream => 0,
                            SockKind::Datagram => 1,
                            SockKind::Connection => 2,
                            SockKind::Listener => 3,
                            SockKind::Udp => 4,
                        },
                        k.linger,
                        u8::from(k.nodelay),
                        u8::from(k.bound.is_some()),
                    ],
                )?;
                put(&mut b, &k.rcv_ms.to_le_bytes())?;
                put(&mut b, &k.snd_ms.to_le_bytes())?;
                put(&mut b, &k.linger_secs.to_le_bytes())?;
                put(&mut b, &k.snd_buf.to_le_bytes())?;
                put(&mut b, &k.rcv_buf.to_le_bytes())?;
                let (a, p) = k.bound.unwrap_or(([0; 4], 0));
                put(&mut b, &a)?;
                put(&mut b, &p.to_le_bytes())?;
                K_SOCKET
            }
            Body::Epoll => K_EPOLL,
            Body::EpollRegs { .. }
            | Body::Alias { .. }
            | Body::Cwd { .. }
            | Body::Alarm { .. }
            | Body::Kept { .. }
            | Body::LockOwner { .. }
            | Body::LockToken
            | Body::Listening { .. } => return Err(Error::Invalid),
        };
        let first = numbers.len().min(MAX_NUMBERS);
        self.record(kind, flags, &numbers[..first], &b, handles)?;
        for chunk in numbers[first..].chunks(MAX_NUMBERS) {
            self.record(K_ALIAS, 0, chunk, &(numbers[0].to_le_bytes()), &[])?;
        }
        Ok(())
    }

    /// The registrations of the epoll set at `set`, in records of at most [`MAX_REGS`]. Written after every description, so the reader applies
    /// them when what they name is there.
    pub fn epoll_regs(&mut self, set: u32, regs: &[Reg]) -> Result<(), Error> {
        for chunk in regs.chunks(MAX_REGS) {
            let mut b = Vec::new();
            put(&mut b, &set.to_le_bytes())?;
            for r in chunk {
                put(&mut b, &r.fd.to_le_bytes())?;
                put(&mut b, &r.events.to_le_bytes())?;
                put(&mut b, &r.data.to_le_bytes())?;
            }
            self.record(K_EPOLL_REGS, 0, &[], &b, &[])?;
        }
        Ok(())
    }

    /// The common case of a starter without the C library's table: descriptors 0, 1 and 2 (`None`: nothing is given there) and the working directory. Ends that name the
    /// same handle are one description at each of their numbers (`2>&1`), which the first of them says the way and the terminal of.
    pub fn standard(
        &mut self,
        std: &[Option<End>; 3],
        cwd: Option<(&[u8], u64)>,
    ) -> Result<(), Error> {
        self.given(&std.map(|e| e.map(Given::End)), cwd)
    }

    /// [`Writer::standard`], where a descriptor may also be an open file (a redirection). Entries with the same handle (a file's is its connection) are one description.
    pub fn given(
        &mut self,
        std: &[Option<Given<'_>>; 3],
        cwd: Option<(&[u8], u64)>,
    ) -> Result<(), Error> {
        for (i, entry) in std.iter().enumerate() {
            let Some(entry) = entry else { continue };
            let same = |e: &Option<Given<'_>>| e.is_some_and(|e| e.handle() == entry.handle());
            if std[..i].iter().any(same) {
                continue;
            }
            let mut numbers = [0u32; 3];
            let mut n = 0;
            for (j, _) in std.iter().enumerate().skip(i).filter(|(_, e)| same(e)) {
                numbers[n] = j as u32;
                n += 1;
            }
            match *entry {
                Given::End(end) => {
                    let flags = if end.tty { flags::PIPE_TTY } else { 0 };
                    self.description(
                        flags,
                        &numbers[..n],
                        &Body::Pipe { way: end.way },
                        &[end.handle],
                    )?;
                }
                Given::File(f) => {
                    let mut flags = 0;
                    for (on, bit) in [
                        (f.read, flags::FILE_READ),
                        (f.write, flags::FILE_WRITE),
                        (f.append, flags::FILE_APPEND),
                    ] {
                        if on {
                            flags |= bit;
                        }
                    }
                    let handles = [f.conn, f.stream];
                    self.description(
                        flags,
                        &numbers[..n],
                        &Body::File {
                            off: f.off,
                            path: Some(f.path),
                        },
                        &handles[..if f.stream == 0 { 1 } else { 2 }],
                    )?;
                }
            }
        }
        if let Some((path, handle)) = cwd {
            self.cwd(path, handle)?;
        }
        Ok(())
    }

    /// The working directory: its connection `handle` and its `path` from the root.
    pub fn cwd(&mut self, path: &[u8], handle: u64) -> Result<(), Error> {
        if path.len() > MAX_PATH {
            return Err(Error::TooBig);
        }
        self.record(K_CWD, 0, &[], path, &[handle])
    }

    /// A record of no numbers about the process itself: [`Body::Kept`], [`Body::LockOwner`], [`Body::LockToken`] or [`Body::Listening`], with
    /// its `handles`.
    pub fn process(&mut self, body: &Body<'_>, handles: &[u64]) -> Result<(), Error> {
        let mut b = Vec::new();
        let kind = match *body {
            Body::Kept {
                blocked,
                ignored,
                umask,
            } => {
                put(&mut b, &blocked.to_le_bytes())?;
                put(&mut b, &ignored.to_le_bytes())?;
                put(&mut b, &umask.to_le_bytes())?;
                K_KEPT
            }
            Body::LockOwner {
                dev,
                ino,
                can,
                release,
            } => {
                put(&mut b, &dev.to_le_bytes())?;
                put(&mut b, &ino.to_le_bytes())?;
                put(&mut b, &can.to_le_bytes())?;
                put(&mut b, &[u8::from(release)])?;
                K_LOCK_OWNER
            }
            Body::LockToken => K_LOCK_TOKEN,
            Body::Listening { at } => {
                put(&mut b, &at.to_le_bytes())?;
                K_LISTENING
            }
            _ => return Err(Error::Invalid),
        };
        self.record(kind, 0, &[], &b, handles)
    }

    /// The time left on `alarm` and its interval, ns (`value` 0 is no alarm, and is not written).
    pub fn alarm(&mut self, value: u64, period: u64) -> Result<(), Error> {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&value.to_le_bytes());
        b[8..].copy_from_slice(&period.to_le_bytes());
        self.record(K_ALARM, 0, &[], &b, &[])
    }

    /// The messages, in order.
    pub fn finish(mut self) -> Result<Vec<Message>, Error> {
        self.flush()?;
        Ok(self.done)
    }
}

/// The numbers of a record read from the wire.
#[derive(Clone, Copy, Debug)]
pub struct Numbers<'a>(&'a [u8]);

impl Numbers<'_> {
    pub fn len(&self) -> usize {
        self.0.len() / 4
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.0.len() / 4).map(|i| rd_u32(self.0, i * 4))
    }
}

/// A record the reader found whole and well formed: its handles, if the consumer accepts it, are the consumer's.
#[derive(Debug)]
pub struct Entry<'a> {
    pub flags: u32,
    pub numbers: Numbers<'a>,
    pub body: Body<'a>,
    pub handles: &'a [u64],
    /// The description event of the shared flags ([`flags::SHARED`]), if the record has one: a handle the consumer takes with the others.
    pub event: Option<u64>,
}

/// What a consumer says of a record.
pub type Accept = Result<(), ()>;

/// Reads the messages of one bundle, one at a time, remembering the numbers that came.
#[derive(Default)]
pub struct Decoder {
    /// Bit `n` is set when number `n` was given by an accepted record.
    seen: Vec<u64>,
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder::default()
    }

    /// Whether an accepted record has given number `n`.
    pub fn has(&self, n: u32) -> bool {
        self.seen
            .get(n as usize / 64)
            .is_some_and(|w| w >> (n % 64) & 1 != 0)
    }

    fn mark(&mut self, n: u32) -> bool {
        let w = n as usize / 64;
        if self.seen.len() <= w {
            if self.seen.try_reserve(w + 1 - self.seen.len()).is_err() {
                return false;
            }
            self.seen.resize(w + 1, 0);
        }
        self.seen[w] |= 1 << (n % 64);
        true
    }

    /// Read one message. `accept` is called for each record that is well formed (with its handles, which it takes if it returns `Ok`); every
    /// other handle, those of a refused record and any the records did not name, goes to `close`.
    pub fn message(
        &mut self,
        bytes: &[u8],
        handles: &[u64],
        accept: &mut dyn FnMut(Entry<'_>) -> Accept,
        close: &mut dyn FnMut(u64),
    ) {
        let mut next_handle = 0usize;
        self.records(bytes, handles, &mut next_handle, accept, close);
        for &h in &handles[next_handle.min(handles.len())..] {
            close(h);
        }
    }

    fn records(
        &mut self,
        bytes: &[u8],
        handles: &[u64],
        next_handle: &mut usize,
        accept: &mut dyn FnMut(Entry<'_>) -> Accept,
        close: &mut dyn FnMut(u64),
    ) {
        if bytes.len() < MSG_HEADER || rd_u16(bytes, 0) != VERSION || rd_u16(bytes, 2) != 0 {
            return;
        }
        let count = rd_u32(bytes, 4);
        let mut at = MSG_HEADER;
        for _ in 0..count {
            if bytes.len() - at < REC_HEADER {
                return;
            }
            let kind = rd_u16(bytes, at);
            let nh = rd_u16(bytes, at + 2) as usize;
            let len = rd_u32(bytes, at + 4) as usize;
            let flags = rd_u32(bytes, at + 8);
            let nnum = rd_u32(bytes, at + 12) as usize;
            at += REC_HEADER;
            if len > bytes.len() - at {
                // (the rest of the message cannot be told apart from noise)
                return;
            }
            let rec = &bytes[at..at + len];
            at += len;
            // (a record that names more handles than are left owns none of them: the next ones are read from where the handles are)
            let have = nh <= handles.len() - (*next_handle).min(handles.len());
            let mine: &[u64] = if have {
                let s = &handles[*next_handle..*next_handle + nh];
                *next_handle += nh;
                s
            } else {
                &[]
            };
            let ok = have && self.one(kind, flags, nnum, rec, mine, accept);
            if !ok {
                for &h in mine {
                    close(h);
                }
            }
        }
    }

    /// Check and offer one record. True if the consumer took it.
    fn one(
        &mut self,
        kind: u16,
        flags: u32,
        nnum: usize,
        rec: &[u8],
        handles: &[u64],
        accept: &mut dyn FnMut(Entry<'_>) -> Accept,
    ) -> bool {
        if nnum > MAX_NUMBERS || nnum * 4 > rec.len() {
            return false;
        }
        let (nums, body) = rec.split_at(nnum * 4);
        let numbers = Numbers(nums);
        // (the shared flags' event is a handle beyond the kind's own)
        let shared = flags & flags::SHARED != 0;
        let (flags, handles, event) = if shared
            && matches!(
                kind,
                K_PIPE | K_EVENT | K_TIMER | K_SIGNAL | K_PID | K_UNIX | K_SOCKET
            ) {
            match handles.split_last() {
                Some((&ev, rest)) => (flags & !flags::SHARED, rest, Some(ev)),
                None => return false,
            }
        } else {
            (flags, handles, None)
        };
        let (nh_ok, flag_mask, wants_numbers) = match kind {
            K_FILE => (
                matches!(handles.len(), 1 | 2),
                flags::NONBLOCK
                    | flags::FILE_READ
                    | flags::FILE_WRITE
                    | flags::FILE_APPEND
                    | flags::FILE_DIRECTORY,
                true,
            ),
            K_PIPE => (
                handles.len() == 1,
                flags::NONBLOCK | flags::PIPE_TTY | flags::PIPE_PAIR,
                true,
            ),
            K_EVENT => (
                handles.len() == 2,
                flags::NONBLOCK | flags::EVENT_SEMAPHORE,
                true,
            ),
            K_TIMER => (handles.len() == 1, flags::NONBLOCK, true),
            K_SIGNAL => (handles.is_empty(), flags::NONBLOCK, true),
            // (a pidfd has its handle exactly when it was not known to be over)
            K_PID => (
                handles.len() == usize::from(flags & flags::PID_ENDED == 0),
                flags::NONBLOCK | flags::PID_ENDED,
                true,
            ),
            K_MEMFD => (handles.len() == 2, 0, true),
            // (the role says how many handles; `body` checks the role itself, and here the count is made to agree)
            K_UNIX => (
                body.get(1)
                    .and_then(|&r| unix_role_handles_at(VERSION, r))
                    .is_some_and(|n| n == handles.len()),
                flags::NONBLOCK | flags::UNIX_SHUT_RD | flags::UNIX_SHUT_WR,
                true,
            ),
            // (the handles it needs are checked with the body, which says the kind)
            K_SOCKET => (
                handles.len() <= 2,
                flags::NONBLOCK | flags::SOCK_SHUT_RD | flags::SOCK_SHUT_WR,
                true,
            ),
            K_EPOLL => (handles.is_empty(), 0, true),
            K_ALIAS => (handles.is_empty(), 0, true),
            K_EPOLL_REGS => (handles.is_empty(), 0, false),
            K_CWD => (handles.len() == 1, 0, false),
            K_KEPT => (handles.is_empty(), 0, false),
            K_LOCK_OWNER | K_LOCK_TOKEN | K_LISTENING => (handles.len() == 1, 0, false),
            K_ALARM => (handles.is_empty(), 0, false),
            _ => return false,
        };
        if !nh_ok || flags & !flag_mask != 0 || (nnum == 0) == wants_numbers {
            return false;
        }
        let body = match self.body(kind, body) {
            Some(b) => b,
            None => return false,
        };
        if let Body::Socket(k) = &body {
            if handles.len() != k.kind.handles() {
                return false;
            }
        }
        // the numbers: each below the limit, none twice (a sorted copy: linear in memory, n log n in time), none already given
        let mut sorted: Vec<u32> = Vec::new();
        if sorted.try_reserve_exact(numbers.len()).is_err() {
            return false;
        }
        let mut prev_ok = true;
        for n in numbers.iter() {
            if n >= MAX_NUMBER || self.has(n) {
                prev_ok = false;
                break;
            }
            sorted.push(n);
        }
        if prev_ok {
            sorted.sort_unstable();
            prev_ok = sorted.windows(2).all(|w| w[0] != w[1]);
        }
        if !prev_ok {
            return false;
        }
        match &body {
            Body::Alias { of } if !self.has(*of) => return false,
            Body::EpollRegs { set, .. } if !self.has(*set) => return false,
            _ => {}
        }
        let e = Entry {
            flags,
            numbers,
            body,
            handles,
            event,
        };
        if accept(e).is_err() {
            return false;
        }
        for n in numbers.iter() {
            if !self.mark(n) {
                // (no room to remember: later records may repeat a number; the consumer has installed these, so nothing worse than that)
                break;
            }
        }
        true
    }

    fn body<'a>(&self, kind: u16, b: &'a [u8]) -> Option<Body<'a>> {
        Some(match kind {
            K_FILE => {
                if b.len() < 13 {
                    return None;
                }
                let off = rd_u64(b, 0);
                let has = *b.get(8)?;
                let n = rd_u32(b, 9) as usize;
                let path = b.get(13..)?;
                if has > 1 || path.len() != n || n > MAX_PATH || (has == 0 && n != 0) {
                    return None;
                }
                Body::File {
                    off,
                    path: (has == 1).then_some(path),
                }
            }
            K_PIPE => {
                if b.len() != 1 {
                    return None;
                }
                Body::Pipe {
                    way: match b[0] {
                        0 => Way::Read,
                        1 => Way::Write,
                        2 => Way::Duplex,
                        _ => return None,
                    },
                }
            }
            K_EVENT | K_EPOLL | K_MEMFD => {
                if !b.is_empty() {
                    return None;
                }
                match kind {
                    K_EVENT => Body::Event,
                    K_MEMFD => Body::Memfd,
                    _ => Body::Epoll,
                }
            }
            K_UNIX => {
                if b.len() < 5 {
                    return None;
                }
                let (ty, role, ln, has, pn) = (b[0], b[1], b[2] as usize, b[3], b[4] as usize);
                if !matches!(ty, 1 | 2 | 5)
                    || unix_role_handles_at(VERSION, role).is_none()
                    || has > 1
                    || (has == 0 && pn != 0)
                    || ln > MAX_UNIX_ADDR
                    || pn > MAX_UNIX_ADDR
                    || b.len() != 5 + UNIX_OPTS_BYTES + ln + pn
                    || b[5 + 24] > 1
                {
                    return None;
                }
                let o = 5;
                let at = 5 + UNIX_OPTS_BYTES;
                Body::Unix {
                    ty,
                    role,
                    local: &b[at..at + ln],
                    peer: (has == 1).then(|| &b[at + ln..]),
                    opts: UnixOpts {
                        rcv_ms: rd_u64(b, o),
                        snd_ms: rd_u64(b, o + 8),
                        rcvbuf: rd_u32(b, o + 16),
                        sndbuf: rd_u32(b, o + 20),
                        reuse: b[o + 24] == 1,
                        peer_pid: rd_u32(b, o + 25),
                    },
                }
            }
            K_PID => {
                if b.len() != 12 {
                    return None;
                }
                Body::Pid {
                    pid: rd_u32(b, 0),
                    koid: rd_u64(b, 4),
                }
            }
            K_TIMER => {
                if b.len() != 4 {
                    return None;
                }
                Body::Timer {
                    clock: rd_u32(b, 0) as i32,
                }
            }
            K_SIGNAL => {
                if b.len() != 8 {
                    return None;
                }
                Body::Signal { mask: rd_u64(b, 0) }
            }
            K_SOCKET => {
                if b.len() != SOCKET_BODY {
                    return None;
                }
                let kind = match b[0] {
                    0 => SockKind::Stream,
                    1 => SockKind::Datagram,
                    2 => SockKind::Connection,
                    3 => SockKind::Listener,
                    4 => SockKind::Udp,
                    _ => return None,
                };
                if b[1] > 2 || b[2] > 1 || b[3] > 1 {
                    return None;
                }
                let mut a = [0u8; 4];
                a.copy_from_slice(&b[32..36]);
                Body::Socket(SocketBody {
                    kind,
                    rcv_ms: rd_u64(b, 4),
                    snd_ms: rd_u64(b, 12),
                    linger: b[1],
                    linger_secs: rd_u32(b, 20),
                    snd_buf: rd_u32(b, 24),
                    rcv_buf: rd_u32(b, 28),
                    nodelay: b[2] == 1,
                    bound: (b[3] == 1).then(|| (a, rd_u16(b, 36))),
                })
            }
            K_EPOLL_REGS => {
                if b.len() < 4
                    || !(b.len() - 4).is_multiple_of(REG_BYTES)
                    || (b.len() - 4) / REG_BYTES > MAX_REGS
                {
                    return None;
                }
                Body::EpollRegs {
                    set: rd_u32(b, 0),
                    regs: Regs::Wire(&b[4..]),
                }
            }
            K_ALIAS => {
                if b.len() != 4 {
                    return None;
                }
                Body::Alias { of: rd_u32(b, 0) }
            }
            K_CWD => {
                if b.is_empty() || b.len() > MAX_PATH {
                    return None;
                }
                Body::Cwd { path: b }
            }
            K_KEPT => {
                if b.len() != 20 {
                    return None;
                }
                Body::Kept {
                    blocked: rd_u64(b, 0),
                    ignored: rd_u64(b, 8),
                    umask: rd_u32(b, 16),
                }
            }
            K_LOCK_OWNER => {
                if b.len() != 21 || b[20] > 1 {
                    return None;
                }
                Body::LockOwner {
                    dev: rd_u64(b, 0),
                    ino: rd_u64(b, 8),
                    can: rd_u32(b, 16),
                    release: b[20] == 1,
                }
            }
            K_LOCK_TOKEN => {
                if !b.is_empty() {
                    return None;
                }
                Body::LockToken
            }
            K_LISTENING => {
                if b.len() != 4 {
                    return None;
                }
                Body::Listening { at: rd_u32(b, 0) }
            }
            K_ALARM => {
                if b.len() != 16 || rd_u64(b, 0) == 0 {
                    return None;
                }
                Body::Alarm {
                    value: rd_u64(b, 0),
                    period: rd_u64(b, 8),
                }
            }
            _ => return None,
        })
    }
}
