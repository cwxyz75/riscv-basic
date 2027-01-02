//! A client of the file protocol (S4-SPEC section 7): one `Fs` is one connection to one node
//! (a directory or a file). Calls are synchronous: one request, wait for its reply (a `channel_call`, made once: nothing here sends a request again, OD421).
//! A call interrupted after its server began to read the request fails with [`FsError::Interrupted`], which names the kept call: [`Fs::resume`] waits for its
//! reply again (CALL3). One interrupted before that answers NOT_DELIVERED (-18): nothing was sent, and the request may be made again.

use crate::rpc;
use crate::sys;
#[cfg(not(feature = "system"))]
use falloc::FBox;
use falloc::{FVec, NoMemory};
use proto::file::{self, lock, Reply, Request};

/// The deadline of a call to a file server: none (OD420). A server on this machine answers, or its end of the channel closes (PEER_CLOSED); no backstop
/// of ours stands in for either, and a program that wants a deadline gives one to the service it calls, not to this client.
const NO_DEADLINE: u64 = u64::MAX;

/// What `stat` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub is_dir: bool,
    pub size: u64,
    /// Everything `STAT` said: the kind (including a symlink), time and the advisory POSIX attributes.
    pub info: file::StatInfo,
}

impl Stat {
    /// A `Stat` with no times or attributes (for a caller that has only a kind and a size).
    pub fn basic(is_dir: bool, size: u64) -> Stat {
        Stat {
            is_dir,
            size,
            info: file::StatInfo {
                kind: if is_dir { 2 } else { 1 },
                size,
                mtime: 0,
                mode: file::ABSENT,
                uid: file::ABSENT,
                gid: file::ABSENT,
                ino: 0,
                dev: 0,
            },
        }
    }
}

/// A reply with its payload and (for `GetVmo`) a handle.
#[derive(Debug)]
pub struct Answer {
    pub status: i32,
    pub a: u64,
    pub payload: FVec<u8>,
    pub handle: Option<u64>,
}

/// Whether `op`'s payload is a path or a pair of paths (not data), so one that does not fit a request is a name too long.
fn carries_path(op: u16) -> bool {
    use file::op;
    matches!(
        op,
        op::OPEN
            | op::STAT
            | op::READLINK
            | op::SYMLINK
            | op::RENAME
            | op::MKDIR
            | op::UNLINK
            | op::MKSOCK
            | op::CONNSOCK
    )
}

/// Why a path operation did not complete.
#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    /// The walk met a symlink after consuming `consumed` components of the path (the link included); `target` is its text.
    Link {
        consumed: usize,
        target: FVec<u8>,
    },
    Status(FsError),
}

impl Stopped {
    fn of(a: Answer) -> Stopped {
        if a.status == file::status::SYMLINK {
            Stopped::Link {
                consumed: a.a as usize,
                target: a.payload,
            }
        } else {
            Stopped::Status(a.status.into())
        }
    }
}

/// One directory entry as the client holds it (the wire's [`file::DirEntry`] borrows the reply it was read from).
#[derive(Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub is_dir: bool,
    /// A symbolic link (never also `is_dir`).
    pub is_link: bool,
    /// A socket node (SKT6; never also `is_dir` or `is_link`).
    pub is_socket: bool,
    /// The entry's node id on its server (what `stat` of it says as `ino`); 0 when the server does not say.
    pub id: u64,
    pub name: FVec<u8>,
}

/// One `QUERY` result as the client holds it (the wire's [`file::QueryHit`] borrows the reply).
#[derive(Debug, PartialEq, Eq)]
pub struct QueryHit {
    pub key: FVec<u8>,
    pub id: u64,
    pub path: FVec<u8>,
}

/// The buffers a call works in: the calling thread's kept ones.
#[cfg(not(feature = "system"))]
type Taken = FBox<Buffers>;

#[cfg(not(feature = "system"))]
fn take_buffers() -> Result<Taken, NoMemory> {
    match crate::heap::take_buffers() {
        Some(b) => Ok(b),
        None => FBox::try_new(Buffers::default()),
    }
}

#[cfg(not(feature = "system"))]
use crate::heap::put_buffers;

// (a dynamic program of the system set has no thread blocks of its own: one set is kept for the life of the process, which a call that comes while it is in
// use, from another thread or from inside a call, does without and makes its own, freed after it)
#[cfg(feature = "system")]
static KEPT: core::sync::atomic::AtomicPtr<Buffers> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
#[cfg(feature = "system")]
static KEPT_MADE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "system")]
enum Taken {
    Kept(&'static mut Buffers),
    /// A vector of the one value, which can be leaked into the slot.
    Own(FVec<Buffers>),
}

#[cfg(feature = "system")]
impl core::ops::Deref for Taken {
    type Target = Buffers;
    fn deref(&self) -> &Buffers {
        match self {
            Taken::Kept(b) => b,
            Taken::Own(v) => &v[0],
        }
    }
}

#[cfg(feature = "system")]
impl core::ops::DerefMut for Taken {
    fn deref_mut(&mut self) -> &mut Buffers {
        match self {
            Taken::Kept(b) => b,
            Taken::Own(v) => &mut v[0],
        }
    }
}

#[cfg(feature = "system")]
fn take_buffers() -> Result<Taken, NoMemory> {
    let p = KEPT.swap(core::ptr::null_mut(), core::sync::atomic::Ordering::Acquire);
    // SAFETY: the pointer is `put_buffers`', of a value leaked for the life of the process, and the swap took it out of the slot for this caller alone.
    match unsafe { p.as_mut() } {
        Some(b) => Ok(Taken::Kept(b)),
        None => {
            let mut v = FVec::try_with_capacity(1)?;
            v.try_push(Buffers::default())?;
            Ok(Taken::Own(v))
        }
    }
}

#[cfg(feature = "system")]
fn put_buffers(buffers: Taken) {
    use core::sync::atomic::Ordering::{Relaxed, Release};
    match buffers {
        // (there is one such value, and its holder puts it back)
        Taken::Kept(b) => KEPT.store(b, Release),
        Taken::Own(v) => {
            if !KEPT_MADE.swap(true, Relaxed) {
                if let Some(b) = v.leak().first_mut() {
                    KEPT.store(b, Release);
                }
            }
        }
    }
}

/// The message buffers of one call. They are the calling thread's own and are kept from call to call (`take_buffers`), so that a
/// file read or write allocates nothing and so takes no lock the process shares in the allocator (LSC2): both are of a size the
/// allocator serves under its central lock.
#[derive(Default)]
pub(crate) struct Buffers {
    /// The encoded request (grown to the largest one this thread has sent).
    req: FVec<u8>,
    /// Where the reply lands: [`file::MAX_MESSAGE`] bytes once used.
    rep: FVec<u8>,
}

/// Where a thread keeps its [`Buffers`] between calls.
#[cfg(not(feature = "system"))]
pub(crate) type BufferSlot = Option<FBox<Buffers>>;

/// Run `f` with the calling thread's buffers (fresh ones for a thread that has none to keep, or for a call inside `f`).
fn with_buffers<R>(f: impl FnOnce(&mut Buffers) -> Result<R, FsError>) -> Result<R, FsError> {
    with_buffers_or(|| {}, f)
}

/// [`with_buffers`], running `refused` first when there is no room for the buffers (a caller that holds a handle closes it there).
fn with_buffers_or<R>(
    refused: impl FnOnce(),
    f: impl FnOnce(&mut Buffers) -> Result<R, FsError>,
) -> Result<R, FsError> {
    let mut b = match take_buffers() {
        Ok(b) => b,
        Err(e) => {
            refused();
            return Err(e.into());
        }
    };
    let r = f(&mut b);
    put_buffers(b);
    r
}

/// Take now the room the calling thread's calls use, for requests with a payload of up to a component's length: after it, such a call whose reply is read
/// in place ([`Fs::read_dir_names`]) or has no payload ([`Fs::open`] of a directory, [`Fs::sync`]) takes no room. For a release path that must not be refused.
pub fn reserve_buffers() -> Result<(), FsError> {
    with_buffers(|b| {
        b.req.clear();
        b.req
            .try_reserve(file::REQUEST_HEADER + file::MAX_COMPONENT)?;
        b.rep.try_resize(file::MAX_MESSAGE, 0)?;
        Ok(())
    })
}

/// An answer's payload, copied out of the thread's reply buffer; the handle that came with it is closed if there is no room for the copy.
fn answer_of(reply: Reply<'_>, handle: Option<u64>) -> Result<Answer, FsError> {
    match FVec::try_from_slice(reply.payload) {
        Ok(payload) => Ok(Answer {
            status: reply.status,
            a: reply.a,
            payload,
            handle,
        }),
        Err(NoMemory) => {
            if let Some(h) = handle {
                sys::handle_close(h);
            }
            Err(NoMemory.into())
        }
    }
}

/// How a call on a connection failed: the typed twin of [`rpc::CallError`] (CALL3, OD421). A status converts to and from it (`From`), so a caller that
/// wants only the status uses `?` into an `i32` error or [`FsError::status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    /// The wait ended with INTERRUPTED after the server had begun to read the request: the call is **kept** under this id and [`Fs::resume`] waits for its reply
    /// again. It sends nothing.
    Interrupted(u64),
    /// The reply came and could not be copied out (`status`: BUFFER_TOO_SMALL, NO_MEMORY): the call is kept under the id, and [`Fs::resume`] takes it.
    Kept(i32, u64),
    /// Any other status: the server's (a protocol status, negative) or the kernel's. NOT_DELIVERED (-18) means the call was withdrawn before the server
    /// read it: nothing was sent, and the request may be made again.
    Status(i32),
}

impl FsError {
    /// The status as an `i32` (INTERRUPTED for a kept call).
    pub fn status(self) -> i32 {
        match self {
            FsError::Interrupted(_) => abi::status::Status::Interrupted.code(),
            FsError::Kept(s, _) | FsError::Status(s) => s,
        }
    }

    /// The id of the kept call, for [`Fs::resume`].
    pub fn kept(self) -> Option<u64> {
        match self {
            FsError::Interrupted(id) | FsError::Kept(_, id) => Some(id),
            FsError::Status(_) => None,
        }
    }
}

impl core::fmt::Display for FsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            FsError::Interrupted(id) => write!(f, "{} (call {id} kept)", self.status()),
            FsError::Kept(s, id) => write!(f, "{s} (call {id} kept)"),
            FsError::Status(s) => write!(f, "{s}"),
        }
    }
}

impl From<NoMemory> for FsError {
    fn from(_: NoMemory) -> FsError {
        FsError::Status(abi::status::Status::NoMemory.code())
    }
}

impl From<i32> for FsError {
    fn from(s: i32) -> FsError {
        FsError::Status(s)
    }
}

impl From<FsError> for i32 {
    fn from(e: FsError) -> i32 {
        e.status()
    }
}

impl PartialEq<i32> for FsError {
    fn eq(&self, other: &i32) -> bool {
        self.status() == *other
    }
}

/// The next transaction id of this process. The kernel gives a call its reply by an id of its own (CALL2) and reads none of the message, so an id is only
/// the protocol's: it tells a server's records apart, and a process numbers all its requests from one counter, whatever connection they go on.
static NEXT_TXID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// A call's result with its kept id typed.
fn finish(r: Result<(usize, usize), rpc::CallError>) -> Result<(usize, usize), FsError> {
    r.map_err(|e| match e {
        rpc::CallError::Interrupted(id) => FsError::Interrupted(id),
        rpc::CallError::Kept(s, id) => FsError::Kept(s, id),
        rpc::CallError::Status(s) => FsError::Status(s),
        // (the file client makes every call with no deadline; a timeout is a plain status here)
        rpc::CallError::TimedOut { .. } => FsError::Status(abi::status::Status::TimedOut.code()),
    })
}

/// The stream a client makes from the handle an `OPEN` or `CLONE` reply carried (STR17): a File of the file's VMO, a duplicate of the server's lender. The stream is made **in the caller's own job**
/// (job 0), so what an open makes is charged to the opener and the server spends nothing for it beyond the duplicate; `flags` is READ if `rights` has READ, WRITE if it has WRITE, and APPEND if
/// `append` (the open's flag, which the server checked needs WRITE). The handle is closed whatever the answer: the stream keeps the File alive, and `GETVMO` asks again. `Ok(0)` for a connection
/// with neither READ nor WRITE (the server sends none then, and a handle that came is closed). The error is the kernel's status of `stream_create` (`QUOTA`, `NO_MEMORY`).
pub fn stream_from_reply(h: u64, rights: u32, append: bool) -> Result<u64, i32> {
    let mut f = 0;
    if rights & file::rights::READ != 0 {
        f |= abi::stream::READ;
    }
    if rights & file::rights::WRITE != 0 {
        f |= abi::stream::WRITE;
        if append {
            f |= abi::stream::APPEND;
        }
    }
    if f == 0 {
        sys::handle_close(h);
        return Ok(0);
    }
    let r = sys::stream_create(h, f, 0, 0);
    sys::handle_close(h);
    if r.status != 0 {
        return Err(r.status);
    }
    Ok(r.a1 as u64)
}

/// One connection to a node, and, for a regular file whose server stores its data by stream (STR9), the **stream** its client made from what the `OPEN` or `CLONE` reply carried (STR17: a File,
/// from which `open` and `clone_conn` make the stream in the caller's own job). With a stream, `read`,
/// `read_into`, `read_all`, `write`, `write_all` and `size` are system calls on it and send no message; a server that sent none is served by `READ`, `WRITE` and
/// `GETSIZE`. `Fs::new` makes a **view** (no stream, nothing owned): a caller that borrows a connection it does not own uses it for directory work; [`Fs::close`] closes both handles.
pub struct Fs {
    pub ch: u64,
    /// The file's stream, 0 for none.
    pub stream: u64,
}

/// What the file library does when a stream write that moved nothing is refused (STR10, OD451; S4-SPEC section 7, as amended 2026-12-21 (second), item 4): it asks the file's server to
/// make room (`MAKE_ROOM`) when the refusal says that it can help, and writes again. **One `Room` for each write call**; a program never sees the request.
///
/// * the server's own budget refused it (`BUDGET`): `MAKE_ROOM` with why BUDGET, then write again. It goes on while the server answers that bytes are allowed or were written back (each pass of
///   it moved the server's dirty data on), and stops with the status when nothing was written back and nothing is allowed, **or when `ROOM_IDLE_ROUNDS` (16) rounds in a row wrote nothing back and the write was refused again
///   (a server that says "allowed" and grants nothing is not believed for ever)**;
/// * the job's limit refused it (`QUOTA`) with the kernel's `a2` 1 (writing back could help): `MAKE_ROOM` with why QUOTA **once**, then write again. A second QUOTA, or one with `a2` 0, is the program's;
/// * a stream with no connection to ask on (`ch` 0), and every other status, is the program's.
///
/// The request is a `channel_call`, which lends this thread's priority to the server's, and a signal's handler runs during it without ending it (OD454: the
/// call is made whole, `rpc::call_whole`; a program with no C library's hook gets INTERRUPTED, the call's status with nothing moved). The wait is here, never in the write: `stream_writev` itself never waits for room.
pub struct Room {
    quota_asked: bool,
    /// Rounds in a row that the server answered and wrote nothing back (S-5: the write that followed each was refused again, or `after` would not have been asked again).
    idle: u32,
}

/// The rounds of `MAKE_ROOM` in a row, for one write, that may write nothing back before the refusal is the answer (a server that allows and writes nothing is not believed for ever).
pub const ROOM_IDLE_ROUNDS: u32 = 16;

/// What this process's [`Room`]s have done (STR10; the tests read it, and so can a program that wants to know): writes refused for the server's budget (`BUDGET`) or the job's limit (`QUOTA`) that
/// moved nothing, `MAKE_ROOM` requests made, and the milliseconds spent waiting in them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoomStats {
    pub budget_refusals: u64,
    pub quota_refusals: u64,
    pub asked: u64,
    pub waited_ms: u64,
}

static BUDGET_REFUSALS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static QUOTA_REFUSALS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static ROOMS_ASKED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static ROOM_WAITED_MS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The counters of this process's [`Room`]s.
pub fn room_stats() -> RoomStats {
    use core::sync::atomic::Ordering::Relaxed;
    RoomStats {
        budget_refusals: BUDGET_REFUSALS.load(Relaxed),
        quota_refusals: QUOTA_REFUSALS.load(Relaxed),
        asked: ROOMS_ASKED.load(Relaxed),
        waited_ms: ROOM_WAITED_MS.load(Relaxed),
    }
}

impl Default for Room {
    fn default() -> Room {
        Room::new()
    }
}

impl Room {
    pub fn new() -> Room {
        Room {
            quota_asked: false,
            idle: 0,
        }
    }

    /// A write on `stream` (made from the file whose connection is `ch`, 0: none) at `offset` (`AT_SEEK`: the stream's own) of `len` bytes was refused with `status` (`a2`: the kernel's second word) and
    /// moved nothing. `Ok(true)`: the server made room, write again. `Ok(false)`: nothing to ask, or it can do no more: the refusal's own status is the answer. `Err(e)`: the request failed (a dead disk, a full volume, an interrupt, which names its kept call): that is the answer.
    pub fn after(
        &mut self,
        ch: u64,
        stream: u64,
        status: i32,
        a2: usize,
        offset: u64,
        len: usize,
    ) -> Result<bool, FsError> {
        use abi::status::Status;
        {
            use core::sync::atomic::Ordering::Relaxed;
            if status == Status::Budget.code() {
                BUDGET_REFUSALS.fetch_add(1, Relaxed);
            } else if status == Status::Quota.code() {
                QUOTA_REFUSALS.fetch_add(1, Relaxed);
            }
        }
        let why = if status == Status::Budget.code() {
            file::room::BUDGET
        } else if status == Status::Quota.code() && a2 == 1 && !self.quota_asked {
            self.quota_asked = true;
            file::room::QUOTA
        } else {
            return Ok(false);
        };
        if ch == 0 {
            return Ok(false);
        }
        // (an append asks for "the end"; a write at the stream's own offset asks for where that is)
        let mut at = offset;
        let mut info = [0u8; abi::info::StreamInfo::BYTES];
        if sys::object_get_info(stream, abi::info::STREAM, &mut info).status == 0 {
            let i = abi::info::StreamInfo::from_bytes(&info);
            if i.flags & abi::stream::APPEND != 0 {
                at = file::room::AT_END;
            } else if offset == abi::stream::AT_SEEK {
                at = i.seek;
            }
        } else if offset == abi::stream::AT_SEEK {
            at = file::room::AT_END;
        }
        let t0 = sys::clock_get();
        ROOMS_ASKED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let a = Fs::new(ch).make_room(at, len as u64, why);
        ROOM_WAITED_MS.fetch_add(
            sys::clock_get().saturating_sub(t0),
            core::sync::atomic::Ordering::Relaxed,
        );
        // (an interrupted request is INTERRUPTED with its kept call's id, as for every call of this library: `Fs::resume` takes it. The C library's `block_on` never returns that for `MAKE_ROOM`, OD454)
        let a = a?;
        // (BUDGET goes on only while the server moved something: bytes allowed, or bytes written back; a QUOTA that was asked gets its one write again whatever the answer)
        // (a server that says "allowed" and writes nothing, round after round, while the write is refused again, is not to be believed for ever: `ROOM_IDLE_ROUNDS` rounds in a row that moved nothing end it, and the
        // write's own status is the answer, S-5; **not two**: with another writer at the same server, a round's grant may be taken back as a spare by that writer's request before this one writes, and written 0 is then no sign of a liar: two writers of 200 pages through a limit of 128 got BUDGET back under that bound)
        self.idle = if a.written == 0 { self.idle + 1 } else { 0 };
        Ok(why == file::room::QUOTA
            || ((a.allowed > 0 || a.written > 0) && self.idle < ROOM_IDLE_ROUNDS))
    }
}

/// The status of a stream call that moved nothing, as an error; a `Ret` that is a count otherwise.
fn counted(r: crate::Ret) -> Result<usize, FsError> {
    if r.status != 0 {
        return Err(FsError::Status(r.status));
    }
    Ok(r.a1)
}

impl Fs {
    /// Wrap a connection (the channel end the server bound to a node).
    pub fn new(ch: u64) -> Fs {
        Fs { ch, stream: 0 }
    }

    /// A connection with its file's stream (`stream` 0: none).
    pub fn with_stream(ch: u64, stream: u64) -> Fs {
        Fs { ch, stream }
    }

    /// The stream of the handle a reply carried (`None`: the server sent none, and the client reads and writes by message): see [`stream_from_reply`].
    fn stream_of(handle: Option<u64>, rights: u32, append: bool) -> Result<u64, i32> {
        match handle {
            Some(h) => stream_from_reply(h, rights, append),
            None => Ok(0),
        }
    }

    fn next_txid(&mut self) -> u32 {
        NEXT_TXID
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1)
    }

    /// Wait again for the reply of the call `id` that a failed [`Fs::call`] kept ([`FsError::kept`]), and give it as `call` does. It sends nothing; an
    /// interrupt or a failed copy keeps the call again under the id the error names.
    pub fn resume(&mut self, id: u64) -> Result<Answer, FsError> {
        with_buffers(|buffers| {
            buffers.rep.try_resize(file::MAX_MESSAGE, 0)?;
            let mut got = [0u64; 1];
            let r = rpc::resume(self.ch, id, &mut buffers.rep, &mut got, NO_DEADLINE);
            let (len, nh) = finish(r)?;
            let handle = (nh == 1).then_some(got[0]);
            match file::decode_reply(&buffers.rep[..len]) {
                Ok(reply) => answer_of(reply, handle),
                Err(_) => {
                    if let Some(h) = handle {
                        sys::handle_close(h);
                    }
                    Err(FsError::Status(-4))
                }
            }
        })
    }

    /// Send one raw request (with an optional handle) and read its reply.
    #[allow(clippy::too_many_arguments)] // the wire format's fields, spelled out
    pub fn call(
        &mut self,
        op: u16,
        flags: u16,
        rights: u32,
        a: u64,
        b: u64,
        payload: &[u8],
        send: Option<u64>,
    ) -> Result<Answer, FsError> {
        self.transact(op, flags, rights, a, b, payload, send, answer_of)?
    }

    /// Send one request and give the reply, in this thread's buffer, to `take` (which owns the handle that came with it).
    #[allow(clippy::too_many_arguments)] // the wire format's fields, spelled out
    fn transact<R>(
        &mut self,
        op: u16,
        flags: u16,
        rights: u32,
        a: u64,
        b: u64,
        payload: &[u8],
        send: Option<u64>,
        take: impl FnOnce(Reply<'_>, Option<u64>) -> R,
    ) -> Result<R, FsError> {
        let txid = self.next_txid();
        let close_send = || {
            if let Some(h) = send {
                sys::handle_close(h);
            }
        };
        with_buffers_or(close_send, |buffers| {
            Request {
                txid,
                op,
                flags,
                rights,
                a,
                b,
                payload,
            }
            .encode_into(&mut buffers.req)
            .map_err(|e| {
                // nothing was sent: the endpoint we meant to send is still ours (closed here, as for any refusal before the send)
                if let Some(h) = send {
                    sys::handle_close(h);
                }
                if e == file::FrameError::NoMemory {
                    abi::status::Status::NoMemory.code()
                } else if carries_path(op) {
                    // a path (or a pair) that does not fit one request: an over-long expansion reaches the caller as ENAMETOOLONG (IOL1)
                    file::status::NAME_TOO_LONG
                } else {
                    abi::status::Status::TooBig.code()
                }
            })?;
            if buffers.rep.try_resize(file::MAX_MESSAGE, 0).is_err() {
                // (nothing was sent: the endpoint is still ours, closed here as for any refusal before the send)
                if let Some(h) = send {
                    sys::handle_close(h);
                }
                return Err(NoMemory.into());
            }
            let Buffers { req, rep } = buffers;
            let mut got = [0u64; 1];
            // One `channel_call`, once: the kernel gives the reply to this call by the reply id it issued, so a connection that two processes hold after
            // a `fork` (S11-FORK) needs no scheme of ids, and nothing is sent again (OD421): a timeout means the outcome is unknown, and a program that needs
            // to know asks the server about the state.
            let hs = [send.unwrap_or(0)];
            let n = usize::from(send.is_some());
            // (a signal never ends these: `MakeRoom` (OD454), and the release of a lock or of a wait for one)
            let call = if matches!(
                op,
                file::op::MAKE_ROOM | file::op::UNLOCK | file::op::LOCK_CANCEL
            ) {
                rpc::call_whole
            } else {
                rpc::call
            };
            let r = call(self.ch, req, &hs[..n], rep, &mut got, NO_DEADLINE);
            // A call that did not send its request (refused, or withdrawn: NOT_DELIVERED) moves nothing: the endpoint we meant to send is still ours (and
            // is closed here, as a refused write always did).
            if let Err(e) = &r {
                if e.not_sent() {
                    if let Some(h) = send {
                        sys::handle_close(h);
                    }
                }
            }
            let (len, nh) = finish(r)?;
            let handle = (nh == 1).then_some(got[0]);
            let reply = match file::decode_reply(&rep[..len]) {
                Ok(reply) => reply,
                Err(_) => {
                    if let Some(h) = handle {
                        sys::handle_close(h);
                    }
                    return Err(FsError::Status(-4));
                }
            };
            Ok(take(reply, handle))
        })
    }

    fn simple(&mut self, op: u16, a: u64, b: u64, payload: &[u8]) -> Result<Answer, FsError> {
        let r = self.call(op, 0, 0, a, b, payload, None)?;
        if r.status != 0 {
            if let Some(h) = r.handle {
                sys::handle_close(h);
            }
            return Err(r.status.into());
        }
        Ok(r)
    }

    /// Open `path` (relative to this directory) with `flags` and `rights`: a new connection. In the service registry (`/svc`), the name of a system
    /// service (`rt::svc::SYSTEM`) is opened **waiting**: when the service has not published it yet, or is restarting, the registry answers at
    /// once and the connection's first call is answered when the service is there (OD420). Any other name fails at once if it is not there.
    pub fn open(&mut self, path: &[u8], flags: u16, rights: u32) -> Result<Fs, FsError> {
        self.open_with(path, flags, rights, crate::svc::is_system(path))
    }

    /// [`Fs::open`] that never asks the registry to wait, even for a system service: for a caller that has its own answer for a service that is not
    /// there (the volume manager's `memd`, which a session may not have at all).
    pub fn open_plain(&mut self, path: &[u8], flags: u16, rights: u32) -> Result<Fs, FsError> {
        self.open_with(path, flags, rights, false)
    }

    /// [`Fs::open`] asking the registry to wait for `name` whether or not it is a system service: for a name the caller knows is configured, a
    /// volume it read from `/etc/mounts` (the shell and the session service). Only the registry reads the option.
    pub fn open_waiting(&mut self, path: &[u8], flags: u16, rights: u32) -> Result<Fs, FsError> {
        self.open_with(path, flags, rights, true)
    }

    fn open_with(
        &mut self,
        path: &[u8],
        flags: u16,
        rights: u32,
        wait: bool,
    ) -> Result<Fs, FsError> {
        self.open_stop_with(path, flags, rights, wait)
            .map_err(|s| match s {
                Stopped::Link { .. } => file::status::SYMLINK.into(),
                Stopped::Status(e) => e,
            })
    }

    /// `open`, but a symlink in the way is reported with what the server said about it (how many components it consumed, and the
    /// target text) instead of as a bare status: the caller follows it (`pathres`).
    pub fn open_stop(&mut self, path: &[u8], flags: u16, rights: u32) -> Result<Fs, Stopped> {
        self.open_stop_with(path, flags, rights, crate::svc::is_system(path))
    }

    fn open_stop_with(
        &mut self,
        path: &[u8],
        flags: u16,
        rights: u32,
        wait: bool,
    ) -> Result<Fs, Stopped> {
        self.open_stop_b(path, flags, rights, wait, 0)
    }

    /// [`Fs::open_stop`] for the node itself (`file::OPEN_NODE`, SKT6): a socket node opens, to a connection that answers the attribute and stat operations only (`chmod`, `chown`).
    pub fn open_node_stop(&mut self, path: &[u8], flags: u16, rights: u32) -> Result<Fs, Stopped> {
        self.open_stop_b(path, flags, rights, false, file::OPEN_NODE)
    }

    fn open_stop_b(
        &mut self,
        path: &[u8],
        flags: u16,
        rights: u32,
        wait: bool,
        b: u64,
    ) -> Result<Fs, Stopped> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(Stopped::Status(c.status.into()));
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        // the endpoint travels with the request; the server closes it if it refuses
        let a = if wait { file::registry::OPEN_WAIT } else { 0 };
        let r = self.call(file::op::OPEN, flags, rights, a, b, path, Some(theirs));
        match r {
            Ok(a) if a.status == 0 => {
                match Self::stream_of(a.handle, rights, flags & file::flags::APPEND != 0) {
                    Ok(stream) => Ok(Fs::with_stream(mine, stream)),
                    Err(e) => {
                        // (the connection goes: the server counts it at its lender until it hears of the close, and the open fails with the stream's status)
                        sys::handle_close(mine);
                        Err(Stopped::Status(FsError::Status(e)))
                    }
                }
            }
            Ok(a) => {
                sys::handle_close(mine);
                if let Some(h) = a.handle {
                    sys::handle_close(h);
                }
                Err(Stopped::of(a))
            }
            Err(e) => {
                sys::handle_close(mine);
                Err(Stopped::Status(e))
            }
        }
    }

    /// A new connection to the same node with equal or fewer `rights`.
    pub fn clone_conn(&mut self, rights: u32) -> Result<Fs, FsError> {
        self.clone_conn_with(rights, true)
    }

    /// Like `clone_conn`, for a caller that wants the connection only (its `stream` is 0): the handle the reply carries is closed, no stream is made, so a process at its object
    /// limit is not newly refused for a stream it would close at once.
    pub fn clone_conn_bare(&mut self, rights: u32) -> Result<Fs, FsError> {
        self.clone_conn_with(rights, false)
    }

    fn clone_conn_with(&mut self, rights: u32, streamed: bool) -> Result<Fs, FsError> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(c.status.into());
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        match self.call(file::op::CLONE, 0, rights, 0, 0, &[], Some(theirs)) {
            Ok(a) if a.status == 0 && !streamed => {
                if let Some(h) = a.handle {
                    sys::handle_close(h);
                }
                Ok(Fs::with_stream(mine, 0))
            }
            Ok(a) if a.status == 0 => match Self::stream_of(a.handle, rights, false) {
                Ok(stream) => Ok(Fs::with_stream(mine, stream)),
                Err(e) => {
                    sys::handle_close(mine);
                    Err(FsError::Status(e))
                }
            },
            Ok(a) => {
                sys::handle_close(mine);
                if let Some(h) = a.handle {
                    sys::handle_close(h);
                }
                Err(a.status.into())
            }
            Err(e) => {
                sys::handle_close(mine);
                Err(e)
            }
        }
    }

    /// A new connection to the same node that is the root of a **new account** with these limits (slice R):
    /// everything opened or cloned from it is charged to it, and to this connection's own account above it.
    /// The limits may not exceed this connection's account's (BAD_REQUEST), and the rights may not exceed this connection's
    /// (refused as `clone_conn` is). `file_bytes` is the most file data it and everything below it may hold at a server that keeps
    /// files (OD197): 0 for no limit of its own, more than the connection's account's is BAD_REQUEST, and a write past it is QUOTA.
    pub fn account(
        &mut self,
        conns: u32,
        inflight: u32,
        held_bytes: u32,
        file_bytes: u64,
        rights: u32,
    ) -> Result<Fs, FsError> {
        self.account_with(0, (conns, inflight, held_bytes), file_bytes, rights)
    }

    fn account_with(
        &mut self,
        flags: u16,
        (conns, inflight, held_bytes): (u32, u32, u32),
        file_bytes: u64,
        rights: u32,
    ) -> Result<Fs, FsError> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(c.status.into());
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        let a = u64::from(conns) | (u64::from(inflight) << 32);
        let c = file_bytes.to_le_bytes();
        match self.call(
            file::op::ACCOUNT,
            flags,
            rights,
            a,
            u64::from(held_bytes),
            if file_bytes == 0 { &[] } else { &c },
            Some(theirs),
        ) {
            Ok(r) => {
                // (a reply carries no handle; one that does is a misbehaving server's, and ours to close)
                if let Some(h) = r.handle {
                    sys::handle_close(h);
                }
                if r.status == 0 {
                    Ok(Fs::new(mine))
                } else {
                    sys::handle_close(mine);
                    Err(r.status.into())
                }
            }
            Err(e) => {
                sys::handle_close(mine);
                Err(e)
            }
        }
    }

    /// Like [`Fs::account`], with this connection's own rights, which the caller does not know (the launcher gets directory
    /// connections it did not make): one request, which the server answers with the rights it holds for this connection
    /// (`file::account::SAME_RIGHTS`). A server that does not serve accounts refuses (`AccessDenied` or `BAD_REQUEST`), and so does a connection with no
    /// rights: both are `Err` and the caller keeps what it has (the shell, which knows its servers serve accounts, takes a `BAD_REQUEST` as a refusal of the limits instead).
    pub fn account_same_rights(&mut self, limits: &svc::Limits) -> Result<Fs, FsError> {
        self.account_with(
            file::account::SAME_RIGHTS,
            (limits.conns, limits.inflight, limits.held_bytes),
            limits.file_bytes_wire(),
            0,
        )
    }

    /// Registry: publish `name`, handing the registry `listener` (the end of a channel the service listens
    /// on). The registry owns it once the call succeeds; on failure it is still the caller's.
    pub fn publish(&mut self, name: &[u8], listener: u64) -> Result<(), FsError> {
        match self.call(file::op::PUBLISH, 0, 0, 0, 0, name, Some(listener)) {
            Ok(r) if r.status == 0 => Ok(()),
            Ok(r) => Err(r.status.into()),
            Err(e) => Err(e),
        }
    }

    /// Registry: remove a published name.
    pub fn unpublish(&mut self, name: &[u8]) -> Result<(), FsError> {
        self.simple(file::op::UNPUBLISH, 0, 0, name).map(|_| ())
    }

    /// Registry: a new connection whose view allows only `names` (each already allowed here).
    pub fn view(&mut self, names: &[&[u8]], rights: u32) -> Result<Fs, FsError> {
        // (built before the channel: a refusal then has nothing to close)
        let mut payload: FVec<u8> = FVec::new();
        for (i, n) in names.iter().enumerate() {
            if i > 0 {
                payload.try_push(0)?;
            }
            payload.try_extend_from_slice(n)?;
        }
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(c.status.into());
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        match self.call(file::op::VIEW, 0, rights, 0, 0, &payload, Some(theirs)) {
            Ok(r) => {
                // (a registry's reply carries no handle; one that does is a misbehaving server's, and ours to close)
                if let Some(h) = r.handle {
                    sys::handle_close(h);
                }
                if r.status == 0 {
                    Ok(Fs::new(mine))
                } else {
                    sys::handle_close(mine);
                    Err(r.status.into())
                }
            }
            Err(e) => {
                sys::handle_close(mine);
                Err(e)
            }
        }
    }

    pub fn read(&mut self, offset: u64, len: usize) -> Result<FVec<u8>, FsError> {
        if self.stream != 0 {
            let mut out = FVec::new();
            out.try_resize(len.min(file::MAX_IO), 0)?;
            let n = self.read_into(offset, &mut out)?;
            out.truncate(n);
            return Ok(out);
        }
        Ok(self
            .simple(file::op::READ, offset, len as u64, &[])?
            .payload)
    }

    /// Read up to `out.len()` bytes at `offset` into `out`, with no allocation: how many (never more than asked: a server's
    /// reply is not trusted to fit).
    pub fn read_into(&mut self, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        if self.stream != 0 {
            if out.is_empty() {
                return Ok(0);
            }
            // (the offset word that means "the stream's own offset" is a position past every file here: nothing is there)
            if offset == abi::stream::AT_SEEK {
                return Ok(0);
            }
            // (one call: a short count is the file's end or a source page that was not there; 0 is the end)
            let n = counted(rpc::stream_xfer(
                self.stream,
                false,
                out.as_mut_ptr(),
                out.len(),
                offset,
            ))?;
            return Ok(n.min(out.len()));
        }
        let len = out.len() as u64;
        self.transact(file::op::READ, 0, 0, offset, len, &[], None, |r, handle| {
            // (a reply to a read carries no handle; one that does is a misbehaving server's, and ours to close)
            if let Some(h) = handle {
                sys::handle_close(h);
            }
            if r.status != 0 {
                return Err(r.status.into());
            }
            let n = r.payload.len().min(out.len());
            out[..n].copy_from_slice(&r.payload[..n]);
            Ok(n)
        })?
    }

    /// The whole file.
    pub fn read_all(&mut self) -> Result<FVec<u8>, FsError> {
        let mut out = FVec::new();
        loop {
            let chunk = self.read(out.len() as u64, file::MAX_IO)?;
            if chunk.is_empty() {
                return Ok(out);
            }
            out.try_extend_from_slice(&chunk)?;
        }
    }

    /// Read at the stream's own offset, which every holder of the stream shares, and move it: how much (0: the end). Only for a file with a stream.
    pub fn read_next(&mut self, out: &mut [u8]) -> Result<usize, FsError> {
        let n = counted(rpc::stream_xfer(
            self.stream,
            false,
            out.as_mut_ptr(),
            out.len(),
            abi::stream::AT_SEEK,
        ))?;
        Ok(n.min(out.len()))
    }

    /// Write all of `data` at the stream's own offset (at the end, if the stream has APPEND) and move it. Only for a file with a stream.
    pub fn write_next(&mut self, mut data: &[u8]) -> Result<(), FsError> {
        let mut room = Room::new();
        while !data.is_empty() {
            let r = rpc::stream_xfer(
                self.stream,
                true,
                data.as_ptr() as *mut u8,
                data.len(),
                abi::stream::AT_SEEK,
            );
            if r.status == 0 {
                if r.a1 == 0 || r.a1 > data.len() {
                    return Err(FsError::Status(file::status::IO_ERROR));
                }
                data = &data[r.a1..];
                room = Room::new();
                continue;
            }
            let at = abi::stream::AT_SEEK;
            if !room.after(self.ch, self.stream, r.status, r.a2, at, data.len())? {
                return Err(FsError::Status(r.status));
            }
        }
        Ok(())
    }

    pub fn write(&mut self, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        if self.stream != 0 {
            if data.is_empty() {
                return Ok(0);
            }
            if offset == abi::stream::AT_SEEK {
                return Err(FsError::Status(file::status::BAD_REQUEST));
            }
            // (a partial success: the count of what went, however short; `offset` is ignored by a stream that has APPEND)
            let mut room = Room::new();
            loop {
                let r = rpc::stream_xfer(
                    self.stream,
                    true,
                    data.as_ptr() as *mut u8,
                    data.len(),
                    offset,
                );
                if r.status == 0 {
                    return Ok(r.a1.min(data.len()));
                }
                // (a write that moved nothing and was refused for the server's budget, or at the job's limit with the server able to help: the server is asked to make room, and the write is made again)
                match room.after(self.ch, self.stream, r.status, r.a2, offset, data.len()) {
                    Ok(true) => {}
                    Ok(false) => return Err(FsError::Status(r.status)),
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(self.simple(file::op::WRITE, offset, 0, data)?.a as usize)
    }

    /// Write all of `data` from `offset`, in protocol-sized pieces. A piece the server accepts with OK and 0 bytes is a protocol violation: `IO_ERROR`, and
    /// nothing asks again.
    pub fn write_all(&mut self, mut offset: u64, mut data: &[u8]) -> Result<(), FsError> {
        while !data.is_empty() {
            // (a stream takes the whole of it: no message limit, and an append lands in one piece)
            let n = if self.stream != 0 {
                data.len()
            } else {
                data.len().min(file::MAX_IO)
            };
            let w = self.write(offset, &data[..n])?;
            if w == 0 || w > n {
                // (a write that moves no byte, or more than it was given, and says OK breaks the protocol: it is not asked again)
                return Err(FsError::Status(file::status::IO_ERROR));
            }
            offset += w as u64;
            data = &data[w..];
        }
        Ok(())
    }

    /// The content size of the file's stream now (the offset is not moved).
    fn stream_size(&self) -> Result<u64, FsError> {
        let mut buf = [0u8; abi::info::StreamInfo::BYTES];
        let r = sys::object_get_info(self.stream, abi::info::STREAM, &mut buf);
        if r.status != 0 {
            return Err(FsError::Status(r.status));
        }
        Ok(abi::info::StreamInfo::from_bytes(&buf).content_size)
    }

    /// `MAKE_ROOM` (STR10): ask the server to make a write of `length` bytes from `offset` ([`file::room::AT_END`]: the end) possible, for `why` ([`file::room::BUDGET`] or [`file::room::QUOTA`]). The reply
    /// comes when the server has written back what it needed to: how many bytes from the start of the range are allowed, and how many were written back. A `channel_call`: it lends this thread's priority.
    pub fn make_room(
        &mut self,
        offset: u64,
        length: u64,
        why: u16,
    ) -> Result<file::room::Answer, FsError> {
        let a = self.call(file::op::MAKE_ROOM, why, 0, offset, length, &[], None)?;
        if a.status != 0 {
            return Err(a.status.into());
        }
        file::room::Answer::decode(a.a, &a.payload)
            .map_err(|_| FsError::Status(file::status::IO_ERROR))
    }

    pub fn size(&mut self) -> Result<u64, FsError> {
        if self.stream != 0 {
            return self.stream_size();
        }
        Ok(self.simple(file::op::GETSIZE, 0, 0, &[])?.a)
    }

    pub fn set_size(&mut self, size: u64) -> Result<(), FsError> {
        self.simple(file::op::SETSIZE, size, 0, &[]).map(|_| ())
    }

    fn parse_stat(a: &Answer) -> Result<Stat, FsError> {
        let info = file::StatInfo::decode(a.a, &a.payload).map_err(|_| FsError::Status(-4))?;
        Ok(Stat {
            is_dir: info.kind == 2,
            size: info.size,
            info,
        })
    }

    /// Stat `path` relative to this directory (empty: the directory itself).
    pub fn stat(&mut self, path: &[u8]) -> Result<Stat, FsError> {
        self.stat_stop(path, 0).map_err(|s| match s {
            Stopped::Link { .. } => file::status::SYMLINK.into(),
            Stopped::Status(e) => e,
        })
    }

    /// `stat` with `flags` (`NOFOLLOW` to describe a link itself), reporting a symlink in the way as [`Stopped::Link`].
    pub fn stat_stop(&mut self, path: &[u8], flags: u16) -> Result<Stat, Stopped> {
        let r = self
            .call(file::op::STAT, flags, 0, 0, 0, path, None)
            .map_err(Stopped::Status)?;
        if r.status != 0 {
            if let Some(h) = r.handle {
                sys::handle_close(h);
            }
            return Err(Stopped::of(r));
        }
        Self::parse_stat(&r).map_err(Stopped::Status)
    }

    /// A **lock owner** on this file connection (STR13): a connection of its own that holds `fcntl`'s record locks for the process whose deadlock token is `token`
    /// and whose pid is `pid` (what `F_GETLK` says). The server releases everything the owner holds when this end closes, by `close` or by the process dying. Needs
    /// READ or WRITE on the file. Returns the channel end (the owner is not an `Fs` to anything but the lock calls).
    pub fn lock_owner(&mut self, token: u64, pid: u64) -> Result<Fs, FsError> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(c.status.into());
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        match self.call(file::op::LOCK_OWNER, 0, 0, token, pid, &[], Some(theirs)) {
            Ok(a) if a.status == 0 => Ok(Fs::new(mine)),
            Ok(a) => {
                sys::handle_close(mine);
                Err(a.status.into())
            }
            Err(e) => {
                sys::handle_close(mine);
                Err(e)
            }
        }
    }

    /// Add this file connection's read and write rights to the lock owner whose channel the end `proof` is the peer of (`proof` is a duplicate of the owner's
    /// client end; the call takes it). `BAD_REQUEST` if it is not an owner of this file.
    pub fn lock_rights(&mut self, proof: u64) -> Result<(), FsError> {
        match self.call(file::op::LOCK_RIGHTS, 0, 0, 0, 0, &[], Some(proof)) {
            Ok(a) if a.status == 0 => Ok(()),
            Ok(a) => Err(a.status.into()),
            Err(e) => Err(e),
        }
    }

    /// Take a lock on `start..end` (`lock::END`: to the end of the file) now or fail: `LOCK_BUSY` if another owner holds a conflicting one. `shared`: a read lock.
    pub fn lock(&mut self, shared: bool, start: u64, end: u64) -> Result<(), FsError> {
        let kind = [if shared {
            lock::SHARED
        } else {
            lock::EXCLUSIVE
        }];
        self.simple(file::op::LOCK, start, end, &kind).map(|_| ())
    }

    /// [`Fs::lock`] that may wait: when it must, the answer is the request's ticket and the server writes one message to `waiter` (and closes it) when the lock is
    /// granted, or closes it if the request ends some other way. The handle is the server's in every case. `0`: granted at once (`waiter` is closed).
    pub fn lock_wait(
        &mut self,
        shared: bool,
        start: u64,
        end: u64,
        waiter: u64,
    ) -> Result<u64, FsError> {
        let kind = [if shared {
            lock::SHARED
        } else {
            lock::EXCLUSIVE
        }];
        let r = self.call(file::op::LOCK_WAIT, 0, 0, start, end, &kind, Some(waiter))?;
        if r.status != 0 {
            return Err(r.status.into());
        }
        Ok(r.a)
    }

    /// Release this owner's (or this file connection's) locks within `start..end`.
    pub fn unlock(&mut self, start: u64, end: u64) -> Result<(), FsError> {
        self.simple(file::op::UNLOCK, start, end, &[]).map(|_| ())
    }

    /// The first lock of another owner that would stop this owner from taking `start..end`, if any.
    pub fn test_lock(
        &mut self,
        shared: bool,
        start: u64,
        end: u64,
    ) -> Result<Option<lock::Conflict>, FsError> {
        let kind = [if shared {
            lock::SHARED
        } else {
            lock::EXCLUSIVE
        }];
        let r = self.simple(file::op::TESTLOCK, start, end, &kind)?;
        lock::Conflict::decode(r.a, &r.payload).map_err(|_| FsError::Status(-4))
    }

    /// End the wait `ticket`: `true` if it was still waiting (its endpoint is closed with no message), `false` if it is over (granted, or never waited).
    pub fn lock_cancel(&mut self, ticket: u64) -> Result<bool, FsError> {
        Ok(self.simple(file::op::LOCK_CANCEL, ticket, 0, &[])?.a == 1)
    }

    pub fn fstat(&mut self) -> Result<Stat, FsError> {
        let a = self.simple(file::op::FSTAT, 0, 0, &[])?;
        Self::parse_stat(&a)
    }

    /// The target text of the symlink `path` (relative to this directory; the link itself is the last component).
    pub fn readlink(&mut self, path: &[u8]) -> Result<FVec<u8>, FsError> {
        self.simple(file::op::READLINK, 0, 0, path)
            .map(|a| a.payload)
    }

    /// Make a symlink `path` (relative to this directory) pointing at `target` (needs `CREATE`; the server refuses an absolute
    /// target or one that climbs above this connection's root).
    pub fn symlink(&mut self, path: &[u8], target: &[u8]) -> Result<(), FsError> {
        let (a, payload) =
            file::encode_symlink(path, target).map_err(|_| abi::status::Status::NoMemory.code())?;
        let r = self.call(file::op::SYMLINK, 0, 0, a, 0, &payload, None)?;
        if r.status == 0 {
            Ok(())
        } else {
            Err(r.status.into())
        }
    }

    /// Make everything written so far durable (`fsync`): the reply comes when the server has committed.
    pub fn sync(&mut self) -> Result<(), FsError> {
        self.simple(file::op::SYNC, 0, 0, &[]).map(|_| ())
    }

    /// Set attribute `name` of this connection's node (`ty`: 0 bytes, 1 text, 2 u64, 3 i64; the value as on the wire).
    pub fn attr_set(&mut self, ty: u8, name: &[u8], value: &[u8]) -> Result<(), FsError> {
        let payload = file::encode_attr_set(ty, name, value)
            .map_err(|_| abi::status::Status::NoMemory.code())?;
        self.simple(file::op::ATTR_SET, 0, 0, &payload).map(|_| ())
    }

    /// The type and value of an attribute.
    pub fn attr_get(&mut self, name: &[u8]) -> Result<(u8, FVec<u8>), FsError> {
        let a = self.simple(file::op::ATTR_GET, 0, 0, name)?;
        Ok((a.a as u8, a.payload))
    }

    pub fn attr_remove(&mut self, name: &[u8]) -> Result<(), FsError> {
        self.simple(file::op::ATTR_REMOVE, 0, 0, name).map(|_| ())
    }

    /// The names of all attributes (follows the paging cookie).
    pub fn attr_list(&mut self) -> Result<FVec<FVec<u8>>, FsError> {
        let mut all: FVec<FVec<u8>> = FVec::new();
        loop {
            let cookie = all.last().map_or(&[][..], |c| c.as_slice());
            let a = self.simple(file::op::ATTR_LIST, 0, 0, cookie)?;
            let names = file::decode_names(&a.payload)
                .map_err(|_| abi::status::Status::InvalidArgs.code())?;
            let before = all.len();
            for n in names {
                all.try_push(FVec::try_from_slice(n)?)?;
            }
            let empty = all.len() == before;
            if a.a == 0 || empty {
                return Ok(all);
            }
        }
    }

    /// Create an index on a user attribute (this connection is a directory).
    pub fn make_index(&mut self, ty: u8, name: &[u8]) -> Result<(), FsError> {
        let payload =
            file::encode_make_index(ty, name).map_err(|_| abi::status::Status::NoMemory.code())?;
        self.simple(file::op::MAKE_INDEX, 0, 0, &payload)
            .map(|_| ())
    }

    /// One page of a query below this directory: the hits, whether there are more, and where to ask again: the `(key, id)` to send as
    /// `after` (the server's resume record when its work budget stopped the call, else the last hit; `None` when there are no hits
    /// and no record). A page may hold fewer hits than `max`, or none, and still have more: page until `more` is false.
    #[allow(clippy::type_complexity)]
    pub fn query(
        &mut self,
        q: &file::Query<'_>,
    ) -> Result<(FVec<QueryHit>, bool, Option<(FVec<u8>, u64)>), FsError> {
        let (flags, payload) = q
            .encode()
            .map_err(|_| abi::status::Status::NoMemory.code())?;
        let a = self.call(file::op::QUERY, 0, 0, q.max, flags, &payload, None)?;
        if a.status != 0 {
            return Err(a.status.into());
        }
        let (hits, resume) = file::decode_hits(a.a, &a.payload)
            .map_err(|_| abi::status::Status::InvalidArgs.code())?;
        let mut found: FVec<QueryHit> = FVec::new();
        for h in hits {
            found.try_push(QueryHit {
                key: FVec::try_from_slice(h.key)?,
                id: h.id,
                path: FVec::try_from_slice(h.path)?,
            })?;
        }
        let after = match resume {
            Some((k, i)) => Some((FVec::try_from_slice(k)?, i)),
            None => match found.last() {
                Some(h) => Some((h.key.try_clone()?, h.id)),
                None => None,
            },
        };
        Ok((found, a.a & file::query_reply::MORE != 0, after))
    }

    pub fn mkdir(&mut self, name: &[u8]) -> Result<(), FsError> {
        self.simple(file::op::MKDIR, 0, 0, name).map(|_| ())
    }

    /// Bind a local socket: make the socket node `name` (one component of this directory; needs `CREATE`) with the permission bits `mode`, of type `ty`
    /// (`file::sock::STREAM` and the others), holding `handle`, the write end of the socket's channel (SKT6, OD434). `flags` is `file::sock::WITH_OWNER` or 0: with it the
    /// server removes the node when the owner's end of the channel closes. **The call takes the handle, success or not**: the server keeps it, or closes it when it refuses. `EXISTS`
    /// if the name is taken; `NOT_SUPPORTED` from a server that cannot hold a channel (a disk).
    pub fn mksock(
        &mut self,
        name: &[u8],
        mode: u32,
        ty: u8,
        flags: u8,
        handle: u64,
    ) -> Result<(), FsError> {
        let r = self.call(
            file::op::MKSOCK,
            0,
            0,
            u64::from(mode),
            file::sock::operand(ty, flags),
            name,
            Some(handle),
        )?;
        if r.status != 0 {
            if let Some(h) = r.handle {
                sys::handle_close(h);
            }
            return Err(r.status.into());
        }
        Ok(())
    }

    /// Connect to the socket node at `path` (relative to this directory; needs `WRITE`): its type and a duplicate of its handle, the write end of the socket's channel, with WRITE, WAIT,
    /// INSPECT, SIGNAL_PEER, TRANSFER and DUPLICATE. A link in the way is reported as [`Stopped::Link`] for the caller to follow, as for `stat`. It never waits for the owner: one that is
    /// gone shows as the channel's peer closed.
    pub fn connsock_stop(&mut self, path: &[u8]) -> Result<(u8, u64), Stopped> {
        let r = self
            .call(file::op::CONNSOCK, 0, 0, 0, 0, path, None)
            .map_err(Stopped::Status)?;
        if r.status != 0 {
            if let Some(h) = r.handle {
                sys::handle_close(h);
            }
            return Err(Stopped::of(r));
        }
        match (u8::try_from(r.a), r.handle) {
            (Ok(ty), Some(h)) if file::sock::valid_type(ty) => Ok((ty, h)),
            (_, h) => {
                if let Some(h) = h {
                    sys::handle_close(h);
                }
                Err(Stopped::Status(FsError::Status(-4)))
            }
        }
    }

    /// [`Fs::connsock_stop`] with a link in the way reported as the bare `SYMLINK` status.
    pub fn connsock(&mut self, path: &[u8]) -> Result<(u8, u64), FsError> {
        self.connsock_stop(path).map_err(|s| match s {
            Stopped::Link { .. } => file::status::SYMLINK.into(),
            Stopped::Status(e) => e,
        })
    }

    /// Move `old` to `new` (paths relative to this directory); an existing file or empty directory
    /// at `new` is replaced.
    pub fn rename(&mut self, old: &[u8], new: &[u8]) -> Result<(), FsError> {
        let mut both = FVec::try_from_slice(old)?;
        both.try_extend_from_slice(new)?;
        self.simple(file::op::RENAME, old.len() as u64, 0, &both)
            .map(|_| ())
    }

    /// `rename` that does not replace (`flags::EXCLUSIVE` on `RENAME`): `EXISTS` when `new` is taken, and nothing is moved.
    pub fn rename_noreplace(&mut self, old: &[u8], new: &[u8]) -> Result<(), FsError> {
        let mut both = FVec::try_from_slice(old)?;
        both.try_extend_from_slice(new)?;
        let r = self.call(
            file::op::RENAME,
            file::flags::EXCLUSIVE,
            0,
            old.len() as u64,
            0,
            &both,
            None,
        )?;
        if r.status != 0 {
            if let Some(h) = r.handle {
                sys::handle_close(h);
            }
            return Err(r.status.into());
        }
        Ok(())
    }

    pub fn unlink(&mut self, name: &[u8]) -> Result<(), FsError> {
        self.simple(file::op::UNLINK, 0, 0, name).map(|_| ())
    }

    /// All entries of this directory, in name order (follows the paging cookie).
    pub fn read_dir(&mut self) -> Result<FVec<DirEntry>, FsError> {
        let mut all: FVec<DirEntry> = FVec::new();
        loop {
            let cookie = all.last().map_or(&[][..], |e| e.name.as_slice());
            let page = self.read_dir_page(cookie, 0)?;
            if page.is_empty() {
                return Ok(all);
            }
            all.try_extend(page)?;
        }
    }

    /// The names of [`Fs::read_dir_page`]'s page after `cookie`, read where the reply landed: nothing is copied out, so it takes no room of its own
    /// ([`reserve_buffers`]). `name` must make no call.
    pub fn read_dir_names(
        &mut self,
        cookie: &[u8],
        name: &mut dyn FnMut(&[u8]),
    ) -> Result<(), FsError> {
        self.transact(
            file::op::READDIR,
            0,
            0,
            0,
            0,
            cookie,
            None,
            |reply, handle| {
                if let Some(h) = handle {
                    sys::handle_close(h);
                }
                if reply.status != 0 {
                    return Err(FsError::Status(reply.status));
                }
                let entries =
                    file::decode_entries(reply.payload).map_err(|_| FsError::Status(-4))?;
                for e in entries {
                    name(e.name);
                }
                Ok(())
            },
        )?
    }

    /// The entries after `cookie` (the last name seen; empty for the start) that fit `max` bytes of reply (0: the most a reply
    /// holds); none at the end.
    pub fn read_dir_page(&mut self, cookie: &[u8], max: usize) -> Result<FVec<DirEntry>, FsError> {
        let a = self.simple(file::op::READDIR, 0, max as u64, cookie)?;
        let entries = file::decode_entries(&a.payload).map_err(|_| FsError::Status(-4))?;
        let mut out = FVec::new();
        for e in entries {
            out.try_push(DirEntry {
                is_dir: e.is_dir,
                is_link: e.is_link,
                is_socket: e.is_socket,
                id: e.id,
                name: FVec::try_from_slice(e.name)?,
            })?;
        }
        Ok(out)
    }

    /// A File of the file's VMO (read-only unless the connection may write; a boot-image file's own bytes, T307): a duplicate of the server's lender (STR17), and the `(offset, length)` of the file in it (the offset is 0 from memfsd).
    pub fn get_vmo(&mut self) -> Result<(u64, u64, u64), FsError> {
        self.get_vmo_flags(0)
    }

    /// The exec form (OD423): [`Fs::get_vmo`] with EXECUTE on the File and never WRITE, on a connection that has EXECUTE; on one that has not, the plain File.
    pub fn get_vmo_exec(&mut self) -> Result<(u64, u64, u64), FsError> {
        self.get_vmo_flags(file::getvmo::EXEC)
    }

    fn get_vmo_flags(&mut self, flags: u16) -> Result<(u64, u64, u64), FsError> {
        let a = self.call(file::op::GETVMO, flags, 0, 0, 0, &[], None)?;
        if a.status != 0 {
            if let Some(h) = a.handle {
                sys::handle_close(h);
            }
            return Err(a.status.into());
        }
        let h = a.handle.ok_or(FsError::Status(-4))?;
        // (STR11: what a file server may give is a File; a plain VMO of its own is refused, so no client holds a server's VMO)
        let is_file = sys::handle_basic(h).is_ok_and(|b| b.kind == abi::info::kind::FILE);
        if !is_file || a.payload.len() != 8 {
            sys::handle_close(h);
            return Err(FsError::Status(-4));
        }
        let mut len = [0u8; 8];
        len.copy_from_slice(&a.payload);
        Ok((h, a.a, u64::from_le_bytes(len)))
    }

    pub fn close(self) {
        if self.stream != 0 {
            sys::handle_close(self.stream);
        }
        sys::handle_close(self.ch);
    }
}
