//! The file protocol (S4-SPEC section 7): framing of requests and replies, operation and
//! status numbers, rights, and path validation. The server logic lives in `memfs`.

use crate::{new_buf, rd_u16, rd_u32, rd_u64, Enc};
use falloc::{FVec, NoMemory};

pub const REQUEST_HEADER: usize = 32;
pub const REPLY_HEADER: usize = 20;
/// Largest `Read`/`Write` data.
pub const MAX_IO: usize = 32 * 1024;
/// Largest whole message: 33 KiB (S4-SPEC section 7), header plus payload of at most 32 KiB.
pub const MAX_MESSAGE: usize = 33 * 1024;
pub const MAX_COMPONENT: usize = 255;
/// Linux's `PATH_MAX`, NUL counted: the C library refuses a path of this many bytes or more (IOL1, OD410). It is not a wire
/// bound: on the wire a path is bounded only by the message ([`MAX_IO`]).
pub const PATH_MAX: usize = 4096;

/// The most bytes of entries a `READDIR` reply may carry: what the request names in `b` (0: [`MAX_IO`]), never under one entry
/// of the longest name, so that a page is empty only at the directory's end.
pub fn dir_page(b: u64) -> usize {
    match usize::try_from(b) {
        Ok(0) | Err(_) => MAX_IO,
        Ok(n) => n.clamp(ENTRY_HEADER + MAX_COMPONENT, MAX_IO),
    }
}

/// What a listing has after `cookie` (the last name the client saw; empty: all of it), for a server whose whole directory is at
/// hand in a fixed order (procd, devd). A cookie that has left the list is followed by the larger numbers and every other name, if
/// it was a number (a process that has ended), and by nothing otherwise. The entries are borrowed: nothing is copied.
pub fn entries_after<'e, 'n>(
    entries: &'e [DirEntry<'n>],
    cookie: &'e [u8],
) -> impl Iterator<Item = &'e DirEntry<'n>> + Clone {
    // (the three cases as one iterator: the tail after the cookie, the larger numbers and the others, or nothing)
    let number = |name: &[u8]| core::str::from_utf8(name).ok()?.parse::<u64>().ok();
    let (from, floor, none) = if cookie.is_empty() {
        (0, None, false)
    } else if let Some(i) = entries.iter().position(|e| e.name == cookie) {
        (i + 1, None, false)
    } else if let Some(n) = number(cookie) {
        (0, Some(n), false)
    } else {
        (0, None, true)
    };
    entries[if none { entries.len() } else { from }..]
        .iter()
        .filter(move |e| floor.is_none_or(|n| number(e.name).is_none_or(|m| m > n)))
}

/// DL9 9A's changed protocol (feature `variant`, test builds alone): what `OPEN`'s and `READ`'s numbers have added to them on the wire. Their layout changes
/// too: `a` moves from after `rights` to before it.
const RENUMBERED: u16 = 0x100;

/// Is `op` one that the `variant` build changes?
fn changed(op: u16) -> bool {
    cfg!(feature = "variant") && matches!(op, op::OPEN | op::READ)
}

/// Protocol rights (not kernel rights).
pub mod rights {
    pub const READ: u32 = 1;
    pub const WRITE: u32 = 2;
    pub const ENUMERATE: u32 = 4;
    pub const CREATE: u32 = 8;
    /// May publish and unpublish service names (the registry, slice SD). Meaningless on a filesystem.
    pub const PUBLISH: u32 = 16;
    /// May run a file of the connection (OD423, OD517): `GETVMO` with [`super::getvmo::EXEC`] answers a File with EXECUTE. It is granted and narrowed like the
    /// others, and goes with READ wherever a connection is made for a program; it is the right to run, whatever a file's mode bits say.
    pub const EXECUTE: u32 = 32;
    pub const ALL: u32 = 63;
}

/// `GETVMO`'s `flags` word. Any other bit is `BAD_REQUEST`.
pub mod getvmo {
    /// The exec form: on a connection with EXECUTE (and READ, as every `GETVMO`) the File has READ, MAP, EXECUTE, INSPECT, DUPLICATE and TRANSFER and never WRITE,
    /// whatever the connection may write. On a connection without EXECUTE the answer is the plain form's: never EXECUTE. A server that makes a File of its own for
    /// each such request charges the asking account for it (`held_bytes`) until the File has gone.
    pub const EXEC: u16 = 1;
}

/// `ACCOUNT`'s `flags` word.
pub mod account {
    /// The new root has the rights of the connection the request is sent on, which the sender need not know; the request's rights field is 0. A connection
    /// with no rights is `ACCESS_DENIED`.
    pub const SAME_RIGHTS: u16 = 1;
}

/// `Open` flags.
pub mod flags {
    pub const CREATE: u16 = 1;
    pub const EXCLUSIVE: u16 = 2;
    pub const TRUNCATE: u16 = 4;
    pub const DIRECTORY: u16 = 8;
    /// Do not follow a symlink that is the last component of the path (`OPEN`, `STAT`): act on the link itself (`lstat`,
    /// `O_NOFOLLOW`). Symlinks in the middle of a path are never followed by a server (see `status::SYMLINK`).
    pub const NOFOLLOW: u16 = 16;
    /// `OPEN` and `CLONE` of a regular file (STR9, STR17): the stream the client makes from the handle the reply carries has the APPEND flag (`O_APPEND`: every write is made at the file's end,
    /// as one piece), and the server that sends none ignores it (its client finds the end by `GETSIZE`). **The flag is the stream's, and the client sets it** when it makes the stream: the server
    /// only checks that the open has WRITE, else `BAD_REQUEST`.
    pub const APPEND: u16 = 32;
    pub const ALL: u16 = 63;
}

/// `OPEN`'s `b` word (SKT6): `OPEN_NODE` asks for the node itself, to read or set its attributes (`chmod`, `chown`). A socket node, which an open refuses (`IS_SOCKET`), is opened so,
/// and the connection answers only the attribute and stat operations; for any other node the bit changes nothing.
pub const OPEN_NODE: u64 = 1;

/// The registry's `OPEN` (slice SD, SD-SPEC.md, OD420). `OPEN`'s `a` word is the registry's own: a file server ignores it.
pub mod registry {
    /// `a & OPEN_WAIT`: the open asks to wait. For a name the connection's view allows that nobody has published, or whose service is gone, the
    /// registry answers OK at once (`a` = 1) and keeps the client's endpoint, forwarding it to the service, in the order the opens came, when the
    /// service publishes. The client's first call on its channel waits for the service's reply. A name the view hides is NOT_FOUND at once, as
    /// without the option; without it, a name nobody published is NOT_FOUND and a service that is gone is UNAVAILABLE, at once. A full service
    /// queue holds a forward for either kind of open (never UNAVAILABLE), and `UNPUBLISH` of a name closes its held endpoints.
    pub const OPEN_WAIT: u64 = 1;
}

/// Operations.
pub mod op {
    /// **What the reply of `OPEN` and `CLONE` carries (STR17, S4-SPEC amendment of 2026-12-21).** For a regular file whose server stores its data, one handle: a **File** (a duplicate of the
    /// file's lender, which the server keeps per file) with READ if the connection has READ and WRITE if it has WRITE, and MAP, INSPECT, DUPLICATE and TRANSFER. A file of the boot image has a File
    /// with READ only. The **client makes its stream from it, in its own job** (`stream_create(file, flags, 0, 0)`, then closes the handle), so what an open makes is charged to the opener and the
    /// server spends a handle duplicate. A directory, the root of an account and a connection with neither READ nor WRITE carry none, and a server with no stored data (`devd`) sends none: its
    /// client reads and writes by message. `GETVMO` answers a duplicate of the same lender.
    pub const OPEN: u16 = 1;
    pub const CLONE: u16 = 2;
    /// Like `CLONE`, but the new connection is the root of a **new account** with the limits in the request
    /// (`a`: connections in the low 32 bits and requests in flight in the high 32; `b`: bytes held for slow
    /// readers). Valid on a connection of either kind. The new account's limits may not exceed the
    /// connection's own account's (BAD_REQUEST), and everything it uses is also charged to that account.
    /// The request's rights field names the new root's rights: a subset of the connection's (more is refused as a `CLONE`
    /// refuses it; OD194). The payload is empty or the eight bytes of `c`, the account's **file bytes** (little-endian, OD197; see
    /// [`super::account_file_bytes`]): the most file data the account and every account below it may hold on a server that keeps files, with
    /// 0 for no limit of its own (held only by the accounts above); more than the connection's own account's is BAD_REQUEST, and a write past
    /// it, to a file the account made, is QUOTA. A server that does not support accounts answers NOT_SUPPORTED. (Slice R, OD84, R-SPEC.md section 3.)
    pub const ACCOUNT: u16 = 8;
    /// Registry (slice SD, SD-SPEC.md): publish a service name; `payload` is the name, the endpoint is the
    /// listener channel the registry will forward connections to. Needs the `PUBLISH` right.
    pub const PUBLISH: u16 = 16;
    /// Registry: remove a name (`payload`). Needs `PUBLISH`.
    pub const UNPUBLISH: u16 = 17;
    /// Registry: a clone whose view allows only the names in `payload` (separated by NUL bytes), each of which
    /// must already be allowed. The endpoint is the new connection.
    pub const VIEW: u16 = 18;
    pub const READDIR: u16 = 3;
    pub const MKDIR: u16 = 4;
    pub const UNLINK: u16 = 5;
    /// Move or replace an entry. `a` is the length of the old path; the payload is the old path
    /// followed by the new one (both relative to the directory connection). With `flags::EXCLUSIVE` the entry is **not** replaced: a
    /// name already at the new path (a file, a directory, a link, the entry itself) answers `status::EXISTS` and nothing is moved
    /// (`RENAME_NOREPLACE`, NR13). Every file server (memfsd, fsd) means the same by it.
    pub const RENAME: u16 = 7;
    pub const STAT: u16 = 6;
    pub const READ: u16 = 10;
    pub const WRITE: u16 = 11;
    pub const GETSIZE: u16 = 12;
    pub const SETSIZE: u16 = 13;
    pub const FSTAT: u16 = 14;
    pub const GETVMO: u16 = 15;
    // Attributes, indexes, queries and symlinks (FS-SPEC 9.1). A server that does not support them answers NOT_SUPPORTED.
    /// Set (replace) an attribute of the connection's node: `payload` is `ty:u8, name_len:u16, name, value`.
    pub const ATTR_SET: u16 = 20;
    /// `payload` is the name; the reply's `a` is the type and its payload the value.
    pub const ATTR_GET: u16 = 21;
    /// `payload` is the name.
    pub const ATTR_REMOVE: u16 = 22;
    /// `payload` is the name to continue after (empty: from the start); the reply is names as `len:u16, name`, and `a` is 1
    /// if there are more.
    pub const ATTR_LIST: u16 = 23;
    /// Create and back-fill an index (right `INDEX` is not yet defined; the server decides): `payload` is `ty:u8, name`.
    pub const MAKE_INDEX: u16 = 24;
    /// Query below the directory connection (needs `ENUMERATE`): see [`super::Query`].
    pub const QUERY: u16 = 25;
    /// Create a symlink (needs `CREATE`): `a` is the length of the path, the payload is the path then the target.
    pub const SYMLINK: u16 = 26;
    /// `payload` is a path; the reply payload is the link's target.
    pub const READLINK: u16 = 27;
    /// Make everything written so far durable (`fsync`/`sync`): the reply comes when the volume has committed. Valid on a
    /// connection of either kind; a server with nothing to flush answers Ok.
    pub const SYNC: u16 = 28;
    // 29 and 30 were `DATA_VMO` (the file's pager VMO and state page, held by the client: SIO4) and `APPEND` (a write at the file's end by message): STR11 deleted both, and the numbers are not reused.
    // Advisory locks of a file (STR13; S4-SPEC section 7, as amended 2026-12-20, item 6). A server of regular files keeps two kinds that do not see each other: the
    // **whole-file** locks of `flock`, which belong to the file connection a `LOCK` is sent on, and the **range** locks of `fcntl`, which belong to an *owner*: the
    // connection `LOCK_OWNER` made, which a process keeps one of for each file and sends its range locks on, so that they go when it closes it (by its own act or
    // by its death). Every one of these answers at once; none is held open. The ranges are `a..b` (`b` exclusive; [`lock::END`] for the file's end).
    /// Make a lock owner: the endpoint the request carries becomes a connection to this file whose only operations are the lock operations below, and which owns
    /// the range locks sent on it. `a` is the process's token (a number that names it to every owner it makes, which the server uses to find circles of processes
    /// waiting for each other), `b` the process id `TESTLOCK` reports. Needs READ or WRITE on this connection. The owner keeps those rights: a shared lock needs READ, an exclusive one WRITE, else `ACCESS_DENIED`
    /// (as for a read-only descriptor and `F_WRLCK`); [`LOCK_RIGHTS`] adds a later descriptor's. A directory connection takes lock operations too. The new connection counts against the account's connection limit.
    pub const LOCK_OWNER: u16 = 31;
    /// Ask for a lock on `a..b` of the kind in the payload's one byte ([`super::lock::SHARED`], [`super::lock::EXCLUSIVE`]), never waiting. On a file connection it is
    /// `flock`'s (the range must be the whole file, `0..END`); on a lock owner, `fcntl`'s. The reply's status is OK (granted), `LOCK_BUSY` (another owner holds a
    /// conflicting range, or an earlier request that is still waiting would, which this one would have to wait behind), `LOCK_LIMIT` or `NO_MEMORY`.
    pub const LOCK: u16 = 32;
    /// As [`LOCK`], but the request carries one endpoint of a channel, and a request that conflicts **waits**: the reply is OK and its `a` is a ticket (not 0), and
    /// when the lock is granted the server writes one message of one byte to the endpoint and closes it. If the request ends otherwise (cancelled, its owner
    /// closed, or the server cannot send), the server closes the endpoint without a message. A request that is granted at once, or refused, answers as `LOCK` does,
    /// with `a` 0, and closes the endpoint. A request that would close a circle of processes waiting for each other on this server answers `DEADLOCK` (not for
    /// `flock`'s). One wait is one channel: nothing else may share it.
    pub const LOCK_WAIT: u16 = 33;
    /// Let go of `a..b` (a lock owner: range locks cut as POSIX says, which may need memory: `NO_MEMORY`; a file connection: the whole-file lock, whatever the
    /// range says).
    pub const UNLOCK: u16 = 34;
    /// Is `a..b` free for a lock of the kind in the payload (a lock owner only)? OK with `a` the start of the first range of another owner that conflicts and a payload
    /// of 17 bytes (see [`super::lock::Conflict`]), or OK with an empty payload when there is none.
    pub const TESTLOCK: u16 = 35;
    /// End the waiting request `a` (a ticket from `LOCK_WAIT`) of this owner or connection: the reply's `a` is 1 if it was still waiting (the server closed its endpoint
    /// without a message), 0 if it is not (it was granted, and its message is sent).
    pub const LOCK_CANCEL: u16 = 36;
    /// Give the lock owner whose channel's other end this request carries the READ and WRITE rights of this file connection too (a process has one owner for each
    /// file, made from the first descriptor that locked it; a later descriptor with more rights adds them, so that what an owner may lock is the most of its
    /// descriptors'). The endpoint is a duplicate of the client's end of the owner's channel: holding it is the proof that the owner is the caller's. The server closes it.
    /// `BAD_REQUEST` if it is not the peer of an owner of this file. Sent on a file connection with READ or WRITE.
    pub const LOCK_RIGHTS: u16 = 37;
    /// Ask the server to make a write of a range possible (`MakeRoom`, STR10, OD451; S4-SPEC section 7, as amended 2026-12-21 (second)). Valid on a connection with WRITE. `a` is the range's offset
    /// ([`super::room::AT_END`]: "the end", for an append: the server uses the file's end as it is when it allows the range), `b` its length in bytes, and `flags` **why** ([`super::room::BUDGET`]: the
    /// server's own budget refused the write; [`super::room::QUOTA`]: the writer's job is at its limit). The reply comes when the server has made room (it serves others meanwhile): its `a` is how
    /// many bytes from the start of the range are now allowed, and its payload eight bytes, how many bytes were written back ([`super::room::Answer`]). A server with nothing waiting answers at once
    /// (`memfsd`: everything is allowed, nothing was written back). The file library makes the request, and only when a refusal said that it can help; a program never does.
    pub const MAKE_ROOM: u16 = 38;
    /// Make a socket node (SKT6, OD434; S4-SPEC section 7, as amended 2026-12-20 (fourth)): an operation of a directory connection that carries exactly one handle, the write end of the bound socket's
    /// channel. It needs `CREATE`. `payload` is the name (one component, as `MKDIR`'s), `a` the mode (the permission and set-id bits, as `chmod` says them), and `b` the socket's type and flags
    /// ([`super::sock::operand`]). A name that is taken is `EXISTS`. The server keeps the handle and never reads or writes through it; it closes it when the node goes. A server that cannot hold a
    /// channel (`fsd`: a disk cannot) answers `NOT_SUPPORTED`.
    pub const MKSOCK: u16 = 39;
    /// Reach a socket node (SKT6): an operation of a directory connection, which needs `WRITE`, as an `OPEN` for writing does. `payload` is the node's path below the connection (a link on it stops the walk as for
    /// `STAT`). The reply's `a` is the node's type ([`super::sock::STREAM`] and the others) and its handle a duplicate of the node's, with WRITE, WAIT, INSPECT, SIGNAL_PEER, TRANSFER and DUPLICATE. It never waits for the
    /// socket's owner: one that is gone shows as the channel's peer closed.
    pub const CONNSOCK: u16 = 40;

    /// `procd` alone (SGN6): the connection is the process `a`'s: `/proc` through it (and through its clones) shows what that process sees,
    /// and `self` is it. A connection may only be tagged with a process it sees already, so a tag never widens a view.
    pub const TAG: u16 = 41;

    /// How many handles a request with this op carries (`None`: unknown op).
    pub fn handles(op: u16) -> Option<usize> {
        match op {
            OPEN | CLONE | ACCOUNT | PUBLISH | VIEW | LOCK_OWNER | LOCK_WAIT | LOCK_RIGHTS
            | MKSOCK => Some(1),
            READDIR | MKDIR | UNLINK | RENAME | STAT | READ | WRITE | GETSIZE | SETSIZE | FSTAT
            | GETVMO | UNPUBLISH | ATTR_SET | ATTR_GET | ATTR_REMOVE | ATTR_LIST | MAKE_INDEX
            | QUERY | SYMLINK | READLINK | SYNC | LOCK | UNLOCK | TESTLOCK | LOCK_CANCEL
            | MAKE_ROOM | CONNSOCK | TAG => Some(0),
            _ => None,
        }
    }

    /// Is this one of the lock operations (STR13)? A lock owner's connection takes these and no others.
    pub fn is_lock_op(op: u16) -> bool {
        matches!(
            op,
            LOCK_OWNER | LOCK | LOCK_WAIT | UNLOCK | TESTLOCK | LOCK_CANCEL | LOCK_RIGHTS
        )
    }

    /// Does this op belong to a directory connection only? (`CLONE`, `ACCOUNT` and `SYNC` are valid on both kinds; every
    /// other op that is not listed here belongs to file connections.)
    pub fn is_directory_op(op: u16) -> bool {
        matches!(
            op,
            OPEN | READDIR
                | MKDIR
                | UNLINK
                | RENAME
                | STAT
                | PUBLISH
                | UNPUBLISH
                | VIEW
                | MAKE_INDEX
                | QUERY
                | SYMLINK
                | READLINK
                | MKSOCK
                | CONNSOCK
                | TAG
        )
    }
}

/// The `c` of an `Account` request (OD197): its payload is empty (0, no file-bytes limit of its own) or eight little-endian bytes; anything
/// else is `None`, and the request is `BAD_REQUEST`.
pub fn account_file_bytes(payload: &[u8]) -> Option<u64> {
    match payload.len() {
        0 => Some(0),
        8 => Some(u64::from_le_bytes(payload.try_into().ok()?)),
        _ => None,
    }
}

/// Protocol statuses beyond the kernel's (SYSCALLS.md): negative `i32`.
pub mod status {
    pub const NOT_FOUND: i32 = -100;
    pub const EXISTS: i32 = -101;
    pub const NOT_EMPTY: i32 = -102;
    pub const IS_DIRECTORY: i32 = -103;
    pub const NOT_DIRECTORY: i32 = -104;
    pub const NAME_TOO_LONG: i32 = -105;
    pub const QUOTA: i32 = -106;
    pub const BAD_ELF: i32 = -107;
    pub const BAD_REQUEST: i32 = -108;
    /// The service behind a published name is gone (its listener closed): try again later. Never says that a
    /// name exists to a connection whose view hides it.
    pub const UNAVAILABLE: i32 = -109;
    /// No attribute of that name (FS-SPEC 9.1).
    pub const NO_ATTR: i32 = -110;
    /// No index of that name.
    pub const NO_INDEX: i32 = -111;
    /// An attribute value or query term that does not fit its type, or is too long.
    pub const BAD_VALUE: i32 = -112;
    /// A symlink target that is malformed, absolute, or could climb above the connection root.
    pub const BAD_TARGET: i32 = -113;
    /// The storage under the server failed or a block did not verify (a damaged volume): never retried by the server.
    pub const IO_ERROR: i32 = -114;
    /// A walk met a symlink: the reply's `a` is how many components of the path were consumed (the link included) and its
    /// payload is the link's target text. The client resolves the target lexically from the link's own directory and tries
    /// again (`pathres`, USER-VIEW-SPEC section 5): a server never follows a link. Given for `OPEN`, `STAT`, `SYMLINK` and
    /// `READLINK` paths; the final component is reported only by `OPEN` and `STAT` without `NOFOLLOW`.
    pub const SYMLINK: i32 = -115;
    /// A name that is not valid UTF-8 or has a control character (FS-SPEC F6): the library says `EILSEQ`.
    pub const BAD_NAME: i32 = -116;
    /// The volume or store under the server has no room left (a full disk): the library says `ENOSPC`. `QUOTA` stays for an
    /// account's or a job's limit (`EDQUOT`).
    pub const NO_SPACE: i32 = -117;
    /// The program to start was built for another ABI than the running kernel's, or carries no ABI note (AC1b, P10; the launcher): the library says `ENOEXEC`.
    pub const ABI_MISMATCH: i32 = -118;
    /// The arguments of a program to start are over Linux's `ARG_MAX` (2 MiB, counted as `execve` counts: `proto::startup::arg_size`) or a string is
    /// 131,072 bytes (`MAX_ARG_STRLEN`, with its NUL) or more (LLIM3, OD408; the shell): the library says `E2BIG`.
    pub const ARG_TOO_BIG: i32 = -119;
    /// A lock request that would wait would close a circle of processes waiting for each other (STR13): the library says `EDEADLK`.
    pub const DEADLOCK: i32 = -120;
    /// A lock request that does not wait meets a conflicting lock of another owner (STR13): the library says `EAGAIN`.
    pub const LOCK_BUSY: i32 = -121;
    /// An owner holds, or waits for, as many locks as a server keeps for one (STR13): the library says `ENOLCK`.
    pub const LOCK_LIMIT: i32 = -122;
    /// `OPEN` (or `CLONE`) of a socket node (SKT6, OD442 (8)): a socket is reached with `CONNSOCK`, not opened. The library says `ENXIO`, as Linux answers an `open` of a socket.
    pub const IS_SOCKET: i32 = -123;
    /// A running program's file is not written, and a file open for writing is not run (OD426): an open for writing or `SETSIZE` while the file is held with EXECUTE, or the
    /// exec form of `GETVMO` while it is held with WRITE. The library says `ETXTBSY`.
    pub const TEXT_BUSY: i32 = -124;
}

/// The operands of `MKSOCK` and `CONNSOCK` (SKT6).
pub mod sock {
    /// A socket's type: a byte stream, datagrams, or sequenced packets.
    pub const STREAM: u8 = 1;
    pub const DATAGRAM: u8 = 2;
    pub const SEQPACKET: u8 = 3;
    /// A flag of `MKSOCK`: the server binds PEER_CLOSED on the handle and removes the node when the owner closes its end or dies (an abstract name).
    pub const WITH_OWNER: u8 = 1;

    /// The type is a type this protocol defines.
    pub fn valid_type(ty: u8) -> bool {
        (STREAM..=SEQPACKET).contains(&ty)
    }

    /// `MKSOCK`'s `b`: the type in the low byte and the flags in the next.
    pub fn operand(ty: u8, flags: u8) -> u64 {
        u64::from(ty) | u64::from(flags) << 8
    }

    /// The type and the flags of `MKSOCK`'s `b`; `None` for a type that is not one, a flag that is not defined, or bits above the two bytes.
    pub fn decode_operand(b: u64) -> Option<(u8, u8)> {
        let (ty, flags) = ((b & 0xff) as u8, ((b >> 8) & 0xff) as u8);
        if b >> 16 != 0 || !valid_type(ty) || flags & !WITH_OWNER != 0 {
            return None;
        }
        Some((ty, flags))
    }
}

/// The operands of `MAKE_ROOM` (STR10, OD451).
pub mod room {
    use super::{rd_u64, FrameError};

    /// `why` (the request's `flags`): the server's own budget of unwritten data refused the write. The server writes back, a run at a time, what was waiting when the request arrived, until it can
    /// allow bytes of the range from its start or nothing of that is left, and allows them before it answers.
    pub const BUDGET: u16 = 1;
    /// `why`: the writer's job is at its limit. The server writes back everything that was waiting when the request arrived.
    pub const QUOTA: u16 = 2;
    /// The request's offset for an append: the file's end as the server finds it.
    pub const AT_END: u64 = u64::MAX;

    /// What a `MAKE_ROOM` reply says.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Answer {
        /// Bytes from the start of the range that the server allows now (it has granted them).
        pub allowed: u64,
        /// Bytes written back while the request waited.
        pub written: u64,
    }

    impl Answer {
        /// The reply's `a` and payload.
        pub fn encode(self) -> (u64, [u8; 8]) {
            (self.allowed, self.written.to_le_bytes())
        }

        pub fn decode(a: u64, payload: &[u8]) -> Result<Answer, FrameError> {
            Ok(Answer {
                allowed: a,
                written: rd_u64(payload, 0).ok_or(FrameError::TooShort)?,
            })
        }
    }
}

/// The operands of the lock operations (STR13).
pub mod lock {
    use super::{rd_u64, FrameError};

    /// The kind byte of a lock request: read (shared) and write (exclusive).
    pub const SHARED: u8 = 1;
    pub const EXCLUSIVE: u8 = 2;
    /// The end of a range that runs to the end of the file, whatever its length.
    pub const END: u64 = u64::MAX;
    /// The most locks (and queued requests, three each) an owner may have.
    pub const OWNER_LIMIT: usize = 256;

    /// What `TESTLOCK` reports of the lock in the way: the reply's `a` is its start, and the payload its `end:u64, kind:u8, pid:u64`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Conflict {
        pub start: u64,
        pub end: u64,
        pub kind: u8,
        pub pid: u64,
    }

    pub const CONFLICT_PAYLOAD: usize = 17;

    impl Conflict {
        pub fn to_bytes(&self) -> [u8; CONFLICT_PAYLOAD] {
            let mut p = [0u8; CONFLICT_PAYLOAD];
            p[0..8].copy_from_slice(&self.end.to_le_bytes());
            p[8] = self.kind;
            p[9..17].copy_from_slice(&self.pid.to_le_bytes());
            p
        }

        /// From the reply's `a` and payload (empty: no conflict).
        pub fn decode(a: u64, payload: &[u8]) -> Result<Option<Conflict>, FrameError> {
            if payload.is_empty() {
                return Ok(None);
            }
            if payload.len() != CONFLICT_PAYLOAD || !(1..=2).contains(&payload[8]) {
                return Err(FrameError::BadLength);
            }
            Ok(Some(Conflict {
                start: a,
                end: rd_u64(payload, 0).ok_or(FrameError::TooShort)?,
                kind: payload[8],
                pid: rd_u64(payload, 9).ok_or(FrameError::TooShort)?,
            }))
        }
    }
}

/// A request, borrowing its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request<'a> {
    pub txid: u32,
    pub op: u16,
    pub flags: u16,
    pub rights: u32,
    pub a: u64,
    pub b: u64,
    pub payload: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    TooShort,
    TooBig,
    /// The message could not be built: the heap refused its room (nothing was written).
    NoMemory,
    /// A flag or right bit that no operation defines.
    BadBits,
    /// The length field disagrees with the bytes that follow.
    BadLength,
}

impl From<NoMemory> for FrameError {
    fn from(_: NoMemory) -> FrameError {
        FrameError::NoMemory
    }
}

impl Request<'_> {
    pub fn encode(&self) -> Result<FVec<u8>, FrameError> {
        let mut out = FVec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// [`Request::encode`] into a buffer the caller keeps (cleared first; it grows only if it is too small). A refusal leaves it cleared.
    pub fn encode_into(&self, out: &mut FVec<u8>) -> Result<(), FrameError> {
        if self.payload.len() > MAX_IO {
            return Err(FrameError::TooBig);
        }
        out.clear();
        let mut e = Enc::new(out, REQUEST_HEADER + self.payload.len())?;
        e.u32(self.txid);
        if changed(self.op) {
            e.u16(self.op | RENUMBERED)
                .u16(self.flags)
                .u64(self.a)
                .u32(self.rights);
        } else {
            e.u16(self.op).u16(self.flags).u32(self.rights).u64(self.a);
        }
        e.u64(self.b)
            .u32(self.payload.len() as u32)
            .bytes(self.payload);
        Ok(e.done()?)
    }
}

/// Decode a request. The `txid` is returned separately by [`peek_txid`] when this fails, so
/// a server can still send `BAD_REQUEST`.
pub fn decode_request(b: &[u8]) -> Result<Request<'_>, FrameError> {
    if b.len() > MAX_MESSAGE {
        return Err(FrameError::TooBig);
    }
    if b.len() < REQUEST_HEADER {
        return Err(FrameError::TooShort);
    }
    let len = rd_u32(b, 28).ok_or(FrameError::TooShort)? as usize;
    if b.len() - REQUEST_HEADER != len {
        return Err(FrameError::BadLength);
    }
    if len > MAX_IO {
        return Err(FrameError::TooBig);
    }
    let wire = rd_u16(b, 4).ok_or(FrameError::TooShort)?;
    // (`variant`: the old numbers of the two changed operations name no operation, so that an old client is refused at once)
    let (op, rights_at, a_at) = if changed(wire & !RENUMBERED) && wire & RENUMBERED != 0 {
        (wire & !RENUMBERED, 16, 8)
    } else if changed(wire) {
        (0, 8, 12)
    } else {
        (wire, 8, 12)
    };
    let flags = rd_u16(b, 6).ok_or(FrameError::TooShort)?;
    let rights = rd_u32(b, rights_at).ok_or(FrameError::TooShort)?;
    if flags & !flags::ALL != 0 || rights & !rights::ALL != 0 {
        return Err(FrameError::BadBits);
    }
    Ok(Request {
        txid: rd_u32(b, 0).ok_or(FrameError::TooShort)?,
        op,
        flags,
        rights,
        a: rd_u64(b, a_at).ok_or(FrameError::TooShort)?,
        b: rd_u64(b, 20).ok_or(FrameError::TooShort)?,
        payload: &b[REQUEST_HEADER..],
    })
}

/// The transaction id of a request, if the message is long enough to have one.
pub fn peek_txid(b: &[u8]) -> Option<u32> {
    rd_u32(b, 0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply<'a> {
    pub txid: u32,
    pub status: i32,
    pub a: u64,
    pub payload: &'a [u8],
}

/// A reply with no payload, on the stack: a server answers with it when it has no memory for an owned one.
pub fn reply_header(txid: u32, status: i32, a: u64) -> [u8; REPLY_HEADER] {
    let mut out = [0u8; REPLY_HEADER];
    out[0..4].copy_from_slice(&txid.to_le_bytes());
    out[4..8].copy_from_slice(&status.to_le_bytes());
    out[8..16].copy_from_slice(&a.to_le_bytes());
    out
}

impl Reply<'_> {
    /// The reply's bytes, or `NoMemory` (QDEF2, D20: a server builds a reply that may be large where it is built, and a refusal is an answer, not an abort).
    pub fn encode(&self) -> Result<FVec<u8>, FrameError> {
        let mut out = FVec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// [`Reply::encode`] into a buffer the caller keeps (appended to; a refusal leaves it as it was).
    pub fn encode_into(&self, out: &mut FVec<u8>) -> Result<(), FrameError> {
        if self.payload.len() > MAX_IO {
            return Err(FrameError::TooBig);
        }
        let mut e = Enc::new(out, REPLY_HEADER + self.payload.len())?;
        e.u32(self.txid)
            .i32(self.status)
            .u64(self.a)
            .u32(self.payload.len() as u32)
            .bytes(self.payload);
        Ok(e.done()?)
    }
}

pub fn decode_reply(b: &[u8]) -> Result<Reply<'_>, FrameError> {
    if b.len() > MAX_MESSAGE {
        return Err(FrameError::TooBig);
    }
    if b.len() < REPLY_HEADER {
        return Err(FrameError::TooShort);
    }
    let len = rd_u32(b, 16).ok_or(FrameError::TooShort)? as usize;
    if b.len() - REPLY_HEADER != len {
        return Err(FrameError::BadLength);
    }
    if len > MAX_IO {
        return Err(FrameError::TooBig);
    }
    Ok(Reply {
        txid: rd_u32(b, 0).ok_or(FrameError::TooShort)?,
        status: rd_u32(b, 4).ok_or(FrameError::TooShort)? as i32,
        a: rd_u64(b, 8).ok_or(FrameError::TooShort)?,
        payload: &b[REPLY_HEADER..],
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    /// Empty path, a leading `/`, an empty component (`//`, trailing `/`), NUL.
    Malformed,
    /// `.` or `..`.
    Dots,
    TooLong,
    /// A name that is not valid UTF-8 or contains a control character (FS-SPEC F6, `names`): `EILSEQ` in the C library.
    BadEncoding,
}

/// Validate one name (a directory entry, or a path component) by the one rule in the `names` crate (FS-SPEC F6).
pub fn valid_name(n: &[u8]) -> Result<(), PathError> {
    names::validate(n).map_err(|e| match e {
        names::NameError::Empty | names::NameError::Nul | names::NameError::Slash => {
            PathError::Malformed
        }
        names::NameError::Dots => PathError::Dots,
        names::NameError::TooLong => PathError::TooLong,
        names::NameError::NotUtf8 | names::NameError::Control => PathError::BadEncoding,
    })
}

/// The text rule alone (valid UTF-8, no control characters) for names that may contain dots and are not path components: attribute
/// names (FS-SPEC F6).
pub fn valid_text(n: &[u8]) -> Result<(), PathError> {
    names::validate_text(n).map_err(|_| PathError::BadEncoding)
}

/// The reply status for a path or name the rule refuses: `NAME_TOO_LONG` for a component over [`MAX_COMPONENT`], `BAD_NAME` for a
/// bad encoding, `BAD_REQUEST` for the rest.
pub fn path_status(e: PathError) -> i32 {
    match e {
        PathError::TooLong => status::NAME_TOO_LONG,
        PathError::BadEncoding => status::BAD_NAME,
        _ => status::BAD_REQUEST,
    }
}

/// Longest symlink target: Linux's `symlink(2)` limit, [`PATH_MAX`] less the NUL.
pub const MAX_LINK_TARGET: usize = PATH_MAX - 1;

/// Check a symlink target (FS-SPEC 9.1): 1 to 4095 bytes, no NUL, not absolute, components separated by single `/` with none
/// empty, each a valid name, `.` or `..`; and, counting a name as one level down and `..` as one up from the link's directory
/// (`depth` levels below the connection root it is created through), never above the root. The same rule is the client's
/// guard when it resolves a link it finds: a target that fails it is not followed.
pub fn check_link_target(target: &[u8], depth: usize) -> Result<(), PathError> {
    if target.is_empty() || target.len() > MAX_LINK_TARGET || target.contains(&0) {
        return Err(PathError::Malformed);
    }
    if target[0] == b'/' {
        return Err(PathError::Malformed);
    }
    let mut level = depth as i64;
    for c in target.split(|&b| b == b'/') {
        match c {
            b"." => {}
            b".." => {
                level -= 1;
                if level < 0 {
                    return Err(PathError::Dots);
                }
            }
            _ => {
                valid_name(c)?;
                level += 1;
            }
        }
    }
    Ok(())
}

/// A path's components, validated: an iterator over the path's own bytes (nothing is copied or allocated). It runs from the front and the back.
#[derive(Clone, Debug)]
pub struct Path<'a> {
    parts: core::slice::Split<'a, u8, fn(&u8) -> bool>,
    count: usize,
}

fn is_slash(b: &u8) -> bool {
    *b == b'/'
}

impl<'a> Path<'a> {
    /// How many components are left.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

impl<'a> Iterator for Path<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let c = self.parts.next()?;
        self.count -= 1;
        Some(c)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.count, Some(self.count))
    }
}

impl<'a> DoubleEndedIterator for Path<'a> {
    fn next_back(&mut self) -> Option<&'a [u8]> {
        let c = self.parts.next_back()?;
        self.count -= 1;
        Some(c)
    }
}

impl ExactSizeIterator for Path<'_> {}

/// Split a relative path into validated components. `..` can never appear, so a directory
/// connection is a sandbox boundary. There is no count of components and no length of the whole: the request's payload is bounded by
/// [`MAX_IO`], which is the only bound on a path on the wire (IOL1). An *empty* path is `Malformed` here: the server treats an
/// empty `Open` path as `Clone` (S4-SPEC section 7) before calling this. Every component is checked before the first is given.
pub fn split_path(p: &[u8]) -> Result<Path<'_>, PathError> {
    if p.is_empty() {
        return Err(PathError::Malformed);
    }
    let mut count = 0;
    for c in p.split(is_slash as fn(&u8) -> bool) {
        valid_name(c)?;
        count += 1;
    }
    Ok(Path {
        parts: p.split(is_slash as fn(&u8) -> bool),
        count,
    })
}

/// One directory entry as `ReadDir` returns it: the name is borrowed (from the server's own table, or from the reply it was read from).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntry<'a> {
    /// The server's node id of the entry (what `STAT` of it says as `ino`): 0 from a server that has none.
    pub id: u64,
    pub is_dir: bool,
    /// A symbolic link (kind byte 3). Never also `is_dir`.
    pub is_link: bool,
    /// A socket node (kind byte 4, SKT6). Never also `is_dir` or `is_link`.
    pub is_socket: bool,
    pub name: &'a [u8],
}

/// The kind byte of an entry: 1 file, 2 directory, 3 symlink, 4 socket.
pub const KIND_SOCKET: u8 = 4;

fn kind_byte(is_dir: bool, is_link: bool, is_socket: bool) -> u8 {
    if is_dir {
        2
    } else if is_link {
        3
    } else if is_socket {
        KIND_SOCKET
    } else {
        1
    }
}

/// The bytes of an entry before its name: `kind:u8, id:u64, name_len:u16`.
pub const ENTRY_HEADER: usize = 11;

/// Pack entries as `kind:u8 (1 file, 2 directory, 3 symlink, 4 socket), id:u64, name_len:u16, name`, stopping before `max`
/// bytes, into `out` (appended to; one reservation of exactly the bytes that fit, and a refusal leaves `out` as it was). Returns how many entries fit.
/// The entries are walked twice (once to count, once to write), so the iterator must be cloneable.
pub fn encode_entries_into<'a, 'n: 'a, I>(
    out: &mut FVec<u8>,
    entries: I,
    max: usize,
) -> Result<usize, NoMemory>
where
    I: IntoIterator<Item = &'a DirEntry<'n>>,
    I::IntoIter: Clone,
{
    let entries = entries.into_iter();
    let (mut size, mut n) = (0, 0);
    for e in entries.clone() {
        if size + ENTRY_HEADER + e.name.len() > max {
            break;
        }
        size += ENTRY_HEADER + e.name.len();
        n += 1;
    }
    let mut w = Enc::new(out, size)?;
    for e in entries.take(n) {
        w.u8(kind_byte(e.is_dir, e.is_link, e.is_socket))
            .u64(e.id)
            .u16(e.name.len() as u16)
            .bytes(e.name);
    }
    w.done()?;
    Ok(n)
}

/// [`encode_entries_into`] into a new buffer: the bytes and how many entries fit.
pub fn encode_entries<'a, 'n: 'a, I>(entries: I, max: usize) -> Result<(FVec<u8>, usize), NoMemory>
where
    I: IntoIterator<Item = &'a DirEntry<'n>>,
    I::IntoIter: Clone,
{
    let mut out = FVec::new();
    let n = encode_entries_into(&mut out, entries, max)?;
    Ok((out, n))
}

/// Append one directory entry to `out` (the framing of [`encode_entries`]) unless it would take `out` past `max` bytes, reserving what it
/// needs and never aborting: `Err` if the reservation is refused (`out` is as it was), `Ok(false)` if the entry does not fit under `max`
/// (nothing is appended), `Ok(true)` if it was appended. A server builds a page of a listing this way, one entry at a time, with no
/// vector of entries.
pub fn push_entry(
    out: &mut FVec<u8>,
    max: usize,
    is_dir: bool,
    is_link: bool,
    id: u64,
    name: &[u8],
) -> Result<bool, NoMemory> {
    push_entry_kind(out, max, kind_byte(is_dir, is_link, false), id, name)
}

/// [`push_entry`] for an entry of any kind byte (1 file, 2 directory, 3 symlink, 4 socket).
pub fn push_entry_kind(
    out: &mut FVec<u8>,
    max: usize,
    kind: u8,
    id: u64,
    name: &[u8],
) -> Result<bool, NoMemory> {
    let need = ENTRY_HEADER + name.len();
    if out.len() + need > max {
        return Ok(false);
    }
    if out.capacity() - out.len() < need {
        // (grown by what is there, so a page of many entries is a few reservations)
        let more = need.max(out.len()).max(256);
        if out.try_reserve_exact(more).is_err() {
            out.try_reserve_exact(need)?;
        }
    }
    out.try_push(kind)?;
    out.try_extend_from_slice(&id.to_le_bytes())?;
    out.try_extend_from_slice(&(name.len() as u16).to_le_bytes())?;
    out.try_extend_from_slice(name)?;
    Ok(true)
}

/// Append one hit of a `QUERY` reply to `out`, which may grow to `max` bytes in all: `Ok(false)` if it would not fit ([`encode_hits_into`], one hit at a
/// time, for a server that builds its reply as it finds them). One reservation: a refusal leaves `out` as it was.
pub fn push_hit(
    out: &mut FVec<u8>,
    max: usize,
    key: &[u8],
    id: u64,
    path: &[u8],
) -> Result<bool, NoMemory> {
    let need = 12 + key.len() + path.len();
    if out.len() + need > max {
        return Ok(false);
    }
    let mut e = Enc::new(out, need)?;
    put16(&mut e, key);
    e.u64(id);
    put16(&mut e, path);
    e.done()?;
    Ok(true)
}

/// Append a `QUERY` reply's resume record to `out`, under the same terms as [`push_hit`].
pub fn push_resume(
    out: &mut FVec<u8>,
    max: usize,
    (key, id): Resume<'_>,
) -> Result<bool, NoMemory> {
    let need = 10 + key.len();
    if out.len() + need > max {
        return Ok(false);
    }
    let mut e = Enc::new(out, need)?;
    put16(&mut e, key);
    e.u64(id);
    e.done()?;
    Ok(true)
}

/// The entries of a `ReadDir` reply, checked whole (every kind, length and name) and then read one at a time: the names borrow the reply.
#[derive(Clone, Debug)]
pub struct Entries<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Entries<'a> {
    type Item = DirEntry<'a>;

    fn next(&mut self) -> Option<DirEntry<'a>> {
        let b = self.rest;
        let kind = *b.first()?;
        let id = rd_u64(b, 1)?;
        let n = rd_u16(b, 9)? as usize;
        let name = b.get(ENTRY_HEADER..ENTRY_HEADER + n)?;
        self.rest = &b[ENTRY_HEADER + n..];
        Some(DirEntry {
            id,
            is_dir: kind == 2,
            is_link: kind == 3,
            is_socket: kind == KIND_SOCKET,
            name,
        })
    }
}

pub fn decode_entries(b: &[u8]) -> Result<Entries<'_>, FrameError> {
    let mut at = 0;
    while at < b.len() {
        let kind = *b.get(at).ok_or(FrameError::TooShort)?;
        let n = rd_u16(b, at + 9).ok_or(FrameError::TooShort)? as usize;
        let name = b
            .get(at + ENTRY_HEADER..at + ENTRY_HEADER + n)
            .ok_or(FrameError::BadLength)?;
        if !(1..=KIND_SOCKET).contains(&kind) || valid_name(name).is_err() {
            return Err(FrameError::BadLength);
        }
        at += ENTRY_HEADER + n;
    }
    Ok(Entries { rest: b })
}

// -------------------------------------------------------------------------------- stat (USER-VIEW-SPEC section 6)

/// The advisory POSIX attributes (USER-VIEW-SPEC section 6, Q8 resolved 2026-11-17): `U64` attributes holding the mode (the
/// permission and set-id bits, `0o7777`), the owner and the group. A server reports them in `STAT` when present; the libc
/// supplies defaults when absent. Nothing enforces them: rights on handles do.
pub const ATTR_POSIX_MODE: &[u8] = b"posix.mode";
pub const ATTR_POSIX_UID: &[u8] = b"posix.uid";
pub const ATTR_POSIX_GID: &[u8] = b"posix.gid";

/// What `STAT` and `FSTAT` return: the reply's `a` is `size` and the payload is
/// `kind:u8 (1 file, 2 directory, 3 symlink, 4 socket), mtime:u64 (ns), mode:u32, uid:u32, gid:u32, ino:u64, dev:u64`; a mode, uid or gid the node has no
/// attribute for is [`ABSENT`]. A directory's size is its entry count, a symlink's its target's length. `ino` is the server's **node id**, which no other live node of
/// the server has and which `STAT`, `FSTAT` and `READDIR` all give (STR13); `dev` is an id of the server's volume, the same in every reply of the server and unlike
/// any other server's. A server that keeps no stored files has neither: both are 0, and the C library makes its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatInfo {
    pub kind: u8,
    pub size: u64,
    pub mtime: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub ino: u64,
    pub dev: u64,
}

/// The value of a `StatInfo` field the node has no attribute for.
pub const ABSENT: u32 = u32::MAX;
pub const STAT_PAYLOAD: usize = 37;

impl StatInfo {
    pub fn encode_payload(&self) -> Result<FVec<u8>, NoMemory> {
        FVec::try_from_slice(&self.to_bytes())
    }

    /// The same bytes as [`StatInfo::encode_payload`], with no allocation (a server builds its reply from them without an abort).
    pub fn to_bytes(&self) -> [u8; STAT_PAYLOAD] {
        let mut p = [0u8; STAT_PAYLOAD];
        p[0] = self.kind;
        p[1..9].copy_from_slice(&self.mtime.to_le_bytes());
        p[9..13].copy_from_slice(&self.mode.to_le_bytes());
        p[13..17].copy_from_slice(&self.uid.to_le_bytes());
        p[17..21].copy_from_slice(&self.gid.to_le_bytes());
        p[21..29].copy_from_slice(&self.ino.to_le_bytes());
        p[29..37].copy_from_slice(&self.dev.to_le_bytes());
        p
    }

    /// `a` is the reply's `a`.
    pub fn decode(a: u64, payload: &[u8]) -> Result<StatInfo, FrameError> {
        if payload.len() != STAT_PAYLOAD || !(1..=KIND_SOCKET).contains(&payload[0]) {
            return Err(FrameError::BadLength);
        }
        Ok(StatInfo {
            kind: payload[0],
            size: a,
            mtime: rd_u64(payload, 1).ok_or(FrameError::TooShort)?,
            mode: rd_u32(payload, 9).ok_or(FrameError::TooShort)?,
            uid: rd_u32(payload, 13).ok_or(FrameError::TooShort)?,
            gid: rd_u32(payload, 17).ok_or(FrameError::TooShort)?,
            ino: rd_u64(payload, 21).ok_or(FrameError::TooShort)?,
            dev: rd_u64(payload, 29).ok_or(FrameError::TooShort)?,
        })
    }
}

/// The value of an advisory attribute (8 bytes, little endian) as a `StatInfo` field: [`ABSENT`] if it is missing, malformed or
/// does not fit 32 bits.
pub fn attr_u32(value: Option<&[u8]>) -> u32 {
    match value.and_then(|v| <[u8; 8]>::try_from(v).ok()) {
        // (a value too big for 32 bits, or equal to the sentinel itself, reads as absent)
        Some(b) => match u32::try_from(u64::from_le_bytes(b)) {
            Ok(v) if v != ABSENT => v,
            _ => ABSENT,
        },
        None => ABSENT,
    }
}

// -------------------------------------------------------------------------------- attributes, queries (FS-SPEC 9.1)

fn put16(e: &mut Enc<'_>, b: &[u8]) {
    e.u16(b.len() as u16).bytes(b);
}

fn get16<'a>(b: &'a [u8], at: &mut usize) -> Result<&'a [u8], FrameError> {
    let n = rd_u16(b, *at).ok_or(FrameError::TooShort)? as usize;
    let v = b.get(*at + 2..*at + 2 + n).ok_or(FrameError::BadLength)?;
    *at += 2 + n;
    Ok(v)
}

/// `ATTR_SET`'s payload: `ty:u8, name_len:u16, name, value`.
pub fn encode_attr_set(ty: u8, name: &[u8], value: &[u8]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = Enc::new(out, 3 + name.len() + value.len())?;
        e.u8(ty);
        put16(&mut e, name);
        e.bytes(value);
        e.done()
    })
}

pub fn decode_attr_set(b: &[u8]) -> Result<(u8, &[u8], &[u8]), FrameError> {
    let ty = *b.first().ok_or(FrameError::TooShort)?;
    let mut at = 1;
    let name = get16(b, &mut at)?;
    Ok((ty, name, &b[at..]))
}

/// `MAKE_INDEX`'s payload: `ty:u8, name`.
pub fn encode_make_index(ty: u8, name: &[u8]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = Enc::new(out, 1 + name.len())?;
        e.u8(ty).bytes(name);
        e.done()
    })
}

pub fn decode_make_index(b: &[u8]) -> Result<(u8, &[u8]), FrameError> {
    let ty = *b.first().ok_or(FrameError::TooShort)?;
    Ok((ty, &b[1..]))
}

/// Pack names as `len:u16, name`, stopping before `max` bytes, into `out` (appended to; one reservation, and a refusal leaves `out` as it was);
/// returns how many fit (`ATTR_LIST`'s reply). The iterator is walked twice, so it must be cloneable.
pub fn encode_names_into<'a, I>(out: &mut FVec<u8>, names: I, max: usize) -> Result<usize, NoMemory>
where
    I: IntoIterator<Item = &'a [u8]>,
    I::IntoIter: Clone,
{
    let names = names.into_iter();
    let (mut size, mut n) = (0, 0);
    for name in names.clone() {
        if size + 2 + name.len() > max {
            break;
        }
        size += 2 + name.len();
        n += 1;
    }
    let mut e = Enc::new(out, size)?;
    for name in names.take(n) {
        put16(&mut e, name);
    }
    e.done()?;
    Ok(n)
}

/// [`encode_names_into`] into a new buffer.
pub fn encode_names<'a, I>(names: I, max: usize) -> Result<(FVec<u8>, usize), NoMemory>
where
    I: IntoIterator<Item = &'a [u8]>,
    I::IntoIter: Clone,
{
    let mut out = FVec::new();
    let n = encode_names_into(&mut out, names, max)?;
    Ok((out, n))
}

/// The names of an `ATTR_LIST` reply, checked whole and then read one at a time (they borrow the reply).
#[derive(Clone, Debug)]
pub struct Names<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Names<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let mut at = 0;
        let v = get16(self.rest, &mut at).ok()?;
        self.rest = &self.rest[at..];
        Some(v)
    }
}

pub fn decode_names(b: &[u8]) -> Result<Names<'_>, FrameError> {
    let mut at = 0;
    while at < b.len() {
        get16(b, &mut at)?;
    }
    Ok(Names { rest: b })
}

/// A query's term on an index key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryTerm<'a> {
    Eq(&'a [u8]),
    /// Lower bound inclusive, upper bound exclusive, either optional.
    Range {
        lo: Option<&'a [u8]>,
        hi: Option<&'a [u8]>,
    },
}

/// `QUERY`: the request's `a` is `max`, its `b` the flags below, its payload the fields in order. Flags: bit 0 `Eq` (else a
/// range), bit 1 has `lo` (or the `Eq` value is always present), bit 2 has `hi`, bit 3 has `after`. Fields: `index` (`len:u16,
/// bytes`), then the `Eq` value, or `lo` if present and `hi` if present (each `len:u16, bytes`), then `after` if present (`key`
/// as `len:u16, bytes`, then the node id as `u64`). The reply's `a` is [`query_reply`]'s bits: `MORE` if there were more matches than
/// were returned (the `max` was reached, the hits did not fit the message, or the server's work budget for one call ran out), `RESUME`
/// if the payload ends with a resume record; its payload is the hits (`key_len:u16, key, id:u64, path_len:u16, path` each), then the
/// resume record when there is one: `key_len:u16, key, id:u64`, the `(key, id)` of the last index entry the server examined. A server
/// that stops for its budget sends the record (`MORE` and `RESUME` together); a client asks again with it as `after`, exactly as it
/// sends the last hit's `(key, id)`, and `after` means "strictly after this pair", so a cursor that is not a hit works unchanged. When
/// not every hit fits the reply no record is sent: the last hit sent is the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query<'a> {
    pub index: &'a [u8],
    pub term: QueryTerm<'a>,
    pub after: Option<(&'a [u8], u64)>,
    pub max: u64,
}

pub mod query_flags {
    pub const EQ: u64 = 1;
    pub const LO: u64 = 2;
    pub const HI: u64 = 4;
    pub const AFTER: u64 = 8;
    pub const ALL: u64 = 15;
}

impl Query<'_> {
    /// `(b, payload)` of the request (`a` is `max`).
    pub fn encode(&self) -> Result<(u64, FVec<u8>), NoMemory> {
        let mut out = FVec::new();
        let flags = self.encode_into(&mut out)?;
        Ok((flags, out))
    }

    /// [`Query::encode`] into a buffer the caller keeps (appended to; a refusal leaves it as it was): the request's `b`.
    pub fn encode_into(&self, out: &mut FVec<u8>) -> Result<u64, NoMemory> {
        let field = |b: &[u8]| 2 + b.len();
        let mut size = field(self.index);
        match &self.term {
            QueryTerm::Eq(v) => size += field(v),
            QueryTerm::Range { lo, hi } => {
                size += lo.map_or(0, field) + hi.map_or(0, field);
            }
        }
        if let Some((k, _)) = self.after {
            size += field(k) + 8;
        }
        let mut flags = 0;
        let mut enc = Enc::new(out, size)?;
        let out = &mut enc;
        put16(out, self.index);
        match &self.term {
            QueryTerm::Eq(v) => {
                flags |= query_flags::EQ;
                put16(out, v);
            }
            QueryTerm::Range { lo, hi } => {
                if let Some(l) = lo {
                    flags |= query_flags::LO;
                    put16(out, l);
                }
                if let Some(h) = hi {
                    flags |= query_flags::HI;
                    put16(out, h);
                }
            }
        }
        if let Some((k, id)) = self.after {
            flags |= query_flags::AFTER;
            put16(out, k);
            out.u64(id);
        }
        enc.done()?;
        Ok(flags)
    }
}

pub fn decode_query(max: u64, flags: u64, b: &[u8]) -> Result<Query<'_>, FrameError> {
    if flags & !query_flags::ALL != 0
        || (flags & query_flags::EQ != 0 && flags & (query_flags::LO | query_flags::HI) != 0)
    {
        return Err(FrameError::BadBits);
    }
    let mut at = 0;
    let index = get16(b, &mut at)?;
    let term = if flags & query_flags::EQ != 0 {
        QueryTerm::Eq(get16(b, &mut at)?)
    } else {
        let lo = if flags & query_flags::LO != 0 {
            Some(get16(b, &mut at)?)
        } else {
            None
        };
        let hi = if flags & query_flags::HI != 0 {
            Some(get16(b, &mut at)?)
        } else {
            None
        };
        QueryTerm::Range { lo, hi }
    };
    let after = if flags & query_flags::AFTER != 0 {
        let k = get16(b, &mut at)?;
        let id = rd_u64(b, at).ok_or(FrameError::TooShort)?;
        at += 8;
        Some((k, id))
    } else {
        None
    };
    if at != b.len() {
        return Err(FrameError::BadLength);
    }
    Ok(Query {
        index,
        term,
        after,
        max,
    })
}

/// The bits of a `QUERY` reply's `a`.
pub mod query_reply {
    /// There are more matches than were returned.
    pub const MORE: u64 = 1;
    /// The payload ends with a resume record (always with `MORE`).
    pub const RESUME: u64 = 2;
}

/// One `QUERY` result: `key_len:u16, key, id:u64, path_len:u16, path` (borrowed: from the server's index, or from the reply).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryHit<'a> {
    pub key: &'a [u8],
    pub id: u64,
    pub path: &'a [u8],
}

/// Pack hits, stopping before `max` bytes, and the resume record after them when there is one and every hit fit (room is kept for it), into
/// `out` (appended to; one reservation, and a refusal leaves `out` as it was). Returns how many hits fit, and whether the record was written (the
/// reply's `a` is then `MORE | RESUME`). The hits are walked twice, so the iterator must be cloneable.
pub fn encode_hits_into<'a, 'h: 'a, I>(
    out: &mut FVec<u8>,
    hits: I,
    resume: Option<(&[u8], u64)>,
    max: usize,
) -> Result<(usize, bool), NoMemory>
where
    I: IntoIterator<Item = &'a QueryHit<'h>>,
    I::IntoIter: Clone,
{
    let hits = hits.into_iter();
    let total = hits.clone().count();
    let keep = resume.map_or(0, |(k, _)| 10 + k.len());
    let (mut size, mut n) = (0, 0);
    for h in hits.clone() {
        if size + 12 + h.key.len() + h.path.len() + keep > max {
            break;
        }
        size += 12 + h.key.len() + h.path.len();
        n += 1;
    }
    let record = resume.filter(|_| n == total);
    if let Some((k, _)) = record {
        size += 10 + k.len();
    }
    let mut e = Enc::new(out, size)?;
    for h in hits.take(n) {
        put16(&mut e, h.key);
        e.u64(h.id);
        put16(&mut e, h.path);
    }
    if let Some((k, id)) = record {
        put16(&mut e, k);
        e.u64(id);
    }
    e.done()?;
    Ok((n, record.is_some()))
}

/// [`encode_hits_into`] into a new buffer: the bytes, how many hits fit, and whether the record was written.
pub fn encode_hits<'a, 'h: 'a, I>(
    hits: I,
    resume: Option<(&[u8], u64)>,
    max: usize,
) -> Result<(FVec<u8>, usize, bool), NoMemory>
where
    I: IntoIterator<Item = &'a QueryHit<'h>>,
    I::IntoIter: Clone,
{
    let mut out = FVec::new();
    let (n, wrote) = encode_hits_into(&mut out, hits, resume, max)?;
    Ok((out, n, wrote))
}

/// A resume record: the `(key, id)` to ask again `after`.
pub type Resume<'a> = (&'a [u8], u64);

/// The hits of a reply, checked whole and then read one at a time (they borrow the reply). The resume record is not among them.
#[derive(Clone, Debug)]
pub struct Hits<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Hits<'a> {
    type Item = QueryHit<'a>;

    fn next(&mut self) -> Option<QueryHit<'a>> {
        if self.rest.is_empty() {
            return None;
        }
        let mut at = 0;
        let key = get16(self.rest, &mut at).ok()?;
        let id = rd_u64(self.rest, at)?;
        at += 8;
        let path = get16(self.rest, &mut at).ok()?;
        self.rest = &self.rest[at..];
        Some(QueryHit { key, id, path })
    }
}

/// The hits of a reply whose `a` is `a`, and its resume record when `a` has `RESUME` (the record is the last, and has no path: the
/// bytes after its id end the payload). With `RESUME` and no record, or a record cut short, the frame is refused.
pub fn decode_hits(a: u64, b: &[u8]) -> Result<(Hits<'_>, Option<Resume<'_>>), FrameError> {
    let mut at = 0;
    let mut resume = None;
    let mut end = b.len();
    while at < b.len() {
        let start = at;
        let key = get16(b, &mut at)?;
        let id = rd_u64(b, at).ok_or(FrameError::TooShort)?;
        at += 8;
        if a & query_reply::RESUME != 0 && at == b.len() {
            resume = Some((key, id));
            end = start;
            break;
        }
        get16(b, &mut at)?;
    }
    if a & query_reply::RESUME != 0 && resume.is_none() {
        return Err(FrameError::BadLength);
    }
    Ok((Hits { rest: &b[..end] }, resume))
}

/// `SYMLINK`'s payload: the path then the target (the request's `a` is the path's length).
pub fn encode_symlink(path: &[u8], target: &[u8]) -> Result<(u64, FVec<u8>), NoMemory> {
    let mut out = FVec::try_with_capacity(path.len() + target.len())?;
    out.try_extend_from_slice(path)?;
    out.try_extend_from_slice(target)?;
    Ok((path.len() as u64, out))
}

pub fn decode_symlink(a: u64, b: &[u8]) -> Result<(&[u8], &[u8]), FrameError> {
    let n = usize::try_from(a).map_err(|_| FrameError::BadLength)?;
    if n > b.len() {
        return Err(FrameError::BadLength);
    }
    Ok((&b[..n], &b[n..]))
}
