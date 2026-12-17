//! A client of the file protocol (S4-SPEC section 7): one `Fs` is one connection to one node
//! (a directory or a file). Calls are synchronous: one request, wait for its reply.

extern crate alloc;

use crate::sys;
use abi::signals;
use alloc::vec::Vec;
use proto::file::{self, DirEntry, Reply, Request};

/// How long to wait for a reply (ticks).
const REPLY_TIMEOUT: u64 = 30_000;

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
            },
        }
    }
}

/// A reply with its payload and (for `GetVmo`) a handle.
#[derive(Debug)]
pub struct Answer {
    pub status: i32,
    pub a: u64,
    pub payload: Vec<u8>,
    pub handle: Option<u64>,
}

/// A reply with the transaction id it answers.
struct Tagged {
    txid: u32,
    answer: Answer,
}

/// Whether `op`'s payload is a path or a pair of paths (not data), so one that does not fit a request is a name too long.
fn carries_path(op: u16) -> bool {
    use file::op;
    matches!(
        op,
        op::OPEN | op::STAT | op::READLINK | op::SYMLINK | op::RENAME | op::MKDIR | op::UNLINK
    )
}

/// Why a path operation did not complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stopped {
    /// The walk met a symlink after consuming `consumed` components of the path (the link included); `target` is its text.
    Link {
        consumed: usize,
        target: Vec<u8>,
    },
    Status(i32),
}

impl Stopped {
    fn of(a: Answer) -> Stopped {
        if a.status == file::status::SYMLINK {
            Stopped::Link {
                consumed: a.a as usize,
                target: a.payload,
            }
        } else {
            Stopped::Status(a.status)
        }
    }
}

/// The top 16 bits of every transaction id this process uses, once it has taken part in a `fork` (0 before): a process that shares a connection with
/// another numbers its requests in a range of its own, so the two never wait for the same id. Views of a connection then take 256 ids each (`view_step`).
pub static TXID_PREFIX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// How far apart the first ids of two views of one connection are.
pub fn view_step() -> u32 {
    if TXID_PREFIX.load(core::sync::atomic::Ordering::Relaxed) != 0 {
        1 << 8
    } else {
        1 << 12
    }
}

/// The message buffers of one call. They are the calling thread's own and are kept from call to call (`heap::take_buffers`), so that a
/// file read or write allocates nothing and so takes no lock the process shares in the allocator (LSC2): both are of a size the
/// allocator serves under its central lock.
#[derive(Default)]
pub(crate) struct Buffers {
    /// The encoded request (grown to the largest one this thread has sent).
    req: Vec<u8>,
    /// Where the reply lands: [`file::MAX_MESSAGE`] bytes once used.
    rep: Vec<u8>,
}

/// Where a thread keeps its [`Buffers`] between calls.
pub(crate) type BufferSlot = Option<alloc::boxed::Box<Buffers>>;

/// Run `f` with the calling thread's buffers (fresh ones for a thread that has none to keep, or for a call inside `f`).
fn with_buffers<R>(f: impl FnOnce(&mut Buffers) -> R) -> R {
    let mut b = crate::heap::take_buffers().unwrap_or_default();
    let r = f(&mut b);
    crate::heap::put_buffers(b);
    r
}

pub struct Fs {
    pub ch: u64,
    txid: u32,
    /// The last request left (a `channel_call` refused before that moved nothing).
    sent: bool,
}

impl Fs {
    /// Wrap a connection (the channel end the server bound to a node).
    pub fn new(ch: u64) -> Fs {
        Fs {
            ch,
            txid: 0,
            sent: false,
        }
    }

    /// Wrap a connection, numbering requests from `txid`: several short-lived views of one shared
    /// connection must not reuse numbers, or a late reply to one would pass for the answer to the next.
    pub fn new_at(ch: u64, txid: u32) -> Fs {
        Fs {
            ch,
            txid,
            sent: false,
        }
    }

    fn next_txid(&mut self) -> u32 {
        let n = self.txid.wrapping_add(1);
        let p = TXID_PREFIX.load(core::sync::atomic::Ordering::Relaxed);
        self.txid = if p != 0 { (p << 16) | (n & 0xffff) } else { n };
        self.txid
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
    ) -> Result<Answer, i32> {
        self.transact(op, flags, rights, a, b, payload, send, |reply, handle| {
            Answer {
                status: reply.status,
                a: reply.a,
                payload: reply.payload.to_vec(),
                handle,
            }
        })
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
    ) -> Result<R, i32> {
        let txid = self.next_txid();
        with_buffers(|buffers| {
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
            .map_err(|_| {
                // nothing was sent: the endpoint we meant to send is still ours (closed here, as for any refusal before the send)
                if let Some(h) = send {
                    sys::handle_close(h);
                }
                if carries_path(op) {
                    // a path (or a pair) that does not fit one request: an over-long expansion reaches the caller as ENAMETOOLONG (IOL1)
                    file::status::NAME_TOO_LONG
                } else {
                    abi::status::Status::TooBig.code()
                }
            })?;
            buffers.rep.resize(file::MAX_MESSAGE, 0);
            let Buffers { req, rep } = buffers;
            // One `channel_call` (the kernel picks the reply with this request's transaction id out of the channel and leaves any other for its
            // reader): a connection may be held by two processes after a `fork` (S11-FORK), and each must get its own reply.
            let hs = [send.unwrap_or(0)];
            let n = usize::from(send.is_some());
            let r = self.exchange(req, &hs[..n], rep, REPLY_TIMEOUT / 2);
            // A failed call before anything was sent moves nothing: the endpoint we meant to send is still ours (and is closed here, as a refused
            // write always did). A request that needs an id (and only one: repeating any other would only make the server do it twice) that gets no
            // reply in half the time is sent again, once, with the same id and the retry mark and without its handle (which went with the first and
            // cannot go twice): the server answers a request it already did with the first outcome and does nothing twice (OD189).
            let r = match r {
                Err(e) if !self.sent => {
                    if let Some(h) = send {
                        sys::handle_close(h);
                    }
                    Err(e)
                }
                Err(e)
                    if e == abi::status::Status::TimedOut.code()
                        && proto::file::request_key(req).is_some_and(|k| k.track) =>
                {
                    let again = proto::retry::marked(req);
                    self.exchange(&again, &[], rep, REPLY_TIMEOUT / 2)
                }
                r => r,
            };
            let (len, handle) = r?;
            let reply = file::decode_reply(&rep[..len]).map_err(|_| -4)?;
            Ok(take(reply, handle))
        })
    }

    /// Send `req` (with `hs` handles) and wait up to `ticks` for the reply with its transaction id, into `buf`: `channel_call`. The
    /// reply's length and handle. `self.sent` says whether the request left (a refusal before that moves nothing).
    fn exchange(
        &mut self,
        req: &[u8],
        hs: &[u64],
        buf: &mut [u8],
        ticks: u64,
    ) -> Result<(usize, Option<u64>), i32> {
        let mut got = [0u64; 1];
        let args = crate::CallArgs {
            req_bytes: req.as_ptr() as u64,
            req_handles: hs.as_ptr() as u64,
            req_nbytes: req.len() as u32,
            req_nhandles: hs.len() as u32,
            rep_bytes: buf.as_mut_ptr() as u64,
            rep_handles: got.as_mut_ptr() as u64,
            rep_max_bytes: buf.len() as u32,
            rep_max_handles: 1,
            deadline: sys::clock_get() + ticks,
        };
        let r = sys::channel_call(self.ch, &args);
        // (TIMED_OUT, PEER_CLOSED and a killed wait come after the request was queued; the others, before)
        self.sent = r.status == 0
            || r.status == abi::status::Status::TimedOut.code()
            || r.status == abi::status::Status::PeerClosed.code();
        if r.status != 0 {
            return Err(r.status);
        }
        Ok((r.a1, (r.a2 == 1).then_some(got[0])))
    }

    /// Read the reply to the last request. A reply to an *earlier* request (one that arrived after
    /// its call had given up) is discarded, with any handle it carried, instead of being taken for
    /// this one's answer.
    pub fn read_reply(&mut self) -> Result<Answer, i32> {
        self.read_reply_within(REPLY_TIMEOUT)
    }

    fn read_reply_within(&mut self, ticks: u64) -> Result<Answer, i32> {
        let deadline = sys::clock_get() + ticks;
        loop {
            let a = self.read_reply_any(deadline)?;
            if a.txid == self.txid {
                return Ok(a.answer);
            }
            if let Some(h) = a.answer.handle {
                sys::handle_close(h);
            }
            if a.txid.wrapping_sub(self.txid) as i32 > 0 {
                return Err(-4); // from the future: the server is broken
            }
        }
    }

    /// Read the next reply on this connection whatever request it answers (for callers that
    /// pipeline several requests).
    pub fn read_next_reply(&mut self) -> Result<Answer, i32> {
        Ok(self
            .read_reply_any(sys::clock_get() + REPLY_TIMEOUT)?
            .answer)
    }

    fn read_reply_any(&mut self, deadline: u64) -> Result<Tagged, i32> {
        let wait = sys::object_wait(self.ch, signals::READABLE | signals::PEER_CLOSED, deadline);
        if wait.status != 0 {
            return Err(wait.status);
        }
        let mut buf = alloc::vec![0u8; file::MAX_MESSAGE];
        let mut h = [0u64; 1];
        let r = sys::channel_read(self.ch, buf.as_mut_ptr(), buf.len(), h.as_mut_ptr(), 1);
        if r.status != 0 {
            return Err(r.status);
        }
        let reply = file::decode_reply(&buf[..r.a1]).map_err(|_| -4)?;
        let Reply {
            txid,
            status,
            a,
            payload,
        } = reply;
        Ok(Tagged {
            txid,
            answer: Answer {
                status,
                a,
                payload: payload.to_vec(),
                handle: (r.a2 == 1).then_some(h[0]),
            },
        })
    }

    fn simple(&mut self, op: u16, a: u64, b: u64, payload: &[u8]) -> Result<Answer, i32> {
        let r = self.call(op, 0, 0, a, b, payload, None)?;
        if r.status != 0 {
            if let Some(h) = r.handle {
                sys::handle_close(h);
            }
            return Err(r.status);
        }
        Ok(r)
    }

    /// `open`, retrying while the service behind a registry name is `UNAVAILABLE` (its server is down and about to be
    /// restarted), with growing naps, until `give_up` (an absolute tick). Any other error is returned at once.
    pub fn open_retry(
        &mut self,
        path: &[u8],
        flags: u16,
        rights: u32,
        give_up: u64,
    ) -> Result<Fs, i32> {
        let mut wait = 50;
        loop {
            match self.open(path, flags, rights) {
                Err(e) if e == file::status::UNAVAILABLE && sys::clock_get() + wait < give_up => {
                    crate::io::nap(wait);
                    wait = (wait * 2).min(500);
                }
                r => return r,
            }
        }
    }

    /// Open `path` (relative to this directory) with `flags` and `rights`: a new connection.
    pub fn open(&mut self, path: &[u8], flags: u16, rights: u32) -> Result<Fs, i32> {
        self.open_stop(path, flags, rights).map_err(|s| match s {
            Stopped::Link { .. } => file::status::SYMLINK,
            Stopped::Status(e) => e,
        })
    }

    /// `open`, but a symlink in the way is reported with what the server said about it (how many components it consumed, and the
    /// target text) instead of as a bare status: the caller follows it (`pathres`).
    pub fn open_stop(&mut self, path: &[u8], flags: u16, rights: u32) -> Result<Fs, Stopped> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(Stopped::Status(c.status));
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        // the endpoint travels with the request; the server closes it if it refuses
        let r = self.call(file::op::OPEN, flags, rights, 0, 0, path, Some(theirs));
        match r {
            Ok(a) if a.status == 0 => Ok(Fs::new(mine)),
            Ok(a) => {
                sys::handle_close(mine);
                Err(Stopped::of(a))
            }
            Err(e) => {
                sys::handle_close(mine);
                Err(Stopped::Status(e))
            }
        }
    }

    /// A new connection to the same node with equal or fewer `rights`.
    pub fn clone_conn(&mut self, rights: u32) -> Result<Fs, i32> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(c.status);
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        match self.call(file::op::CLONE, 0, rights, 0, 0, &[], Some(theirs)) {
            Ok(a) if a.status == 0 => Ok(Fs::new(mine)),
            Ok(a) => {
                sys::handle_close(mine);
                Err(a.status)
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
    ) -> Result<Fs, i32> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(c.status);
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        let a = u64::from(conns) | (u64::from(inflight) << 32);
        let c = file_bytes.to_le_bytes();
        match self.call(
            file::op::ACCOUNT,
            0,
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
                    Err(r.status)
                }
            }
            Err(e) => {
                sys::handle_close(mine);
                Err(e)
            }
        }
    }

    /// Like [`Fs::account`], with this connection's own rights, which the caller does not know (the launcher gets directory
    /// connections it did not make): everything first, and if that is denied, each right alone (refused with `AccessDenied` before
    /// anything changes; a probe that succeeds is closed again and the server gives its account back), then all that were allowed.
    /// A server that does not serve accounts refuses every probe (`AccessDenied` or `BAD_REQUEST`), and so does a connection with no
    /// rights: both are `Err` and the caller keeps what it has (the shell, which knows its servers serve accounts, takes a `BAD_REQUEST` as a refusal of the limits instead).
    pub fn account_same_rights(&mut self, limits: &svc::Limits) -> Result<Fs, i32> {
        let denied = abi::status::Status::AccessDenied.code();
        let (conns, inflight, held) = (limits.conns, limits.inflight, limits.held_bytes);
        let file = limits.file_bytes_wire();
        match self.account(conns, inflight, held, file, file::rights::ALL) {
            Err(e) if e == denied => {}
            other => return other,
        }
        let mut mask = 0;
        for bit in [
            file::rights::READ,
            file::rights::WRITE,
            file::rights::ENUMERATE,
            file::rights::CREATE,
            file::rights::PUBLISH,
        ] {
            match self.account(conns, inflight, held, file, bit) {
                Ok(probe) => {
                    probe.close();
                    mask |= bit;
                }
                Err(e) if e == denied => {}
                Err(e) => return Err(e),
            }
        }
        if mask == 0 {
            return Err(denied);
        }
        self.account(conns, inflight, held, file, mask)
    }

    /// Registry: publish `name`, handing the registry `listener` (the end of a channel the service listens
    /// on). The registry owns it once the call succeeds; on failure it is still the caller's.
    pub fn publish(&mut self, name: &[u8], listener: u64) -> Result<(), i32> {
        match self.call(file::op::PUBLISH, 0, 0, 0, 0, name, Some(listener)) {
            Ok(r) if r.status == 0 => Ok(()),
            Ok(r) => Err(r.status),
            Err(e) => Err(e),
        }
    }

    /// Registry: remove a published name.
    pub fn unpublish(&mut self, name: &[u8]) -> Result<(), i32> {
        self.simple(file::op::UNPUBLISH, 0, 0, name).map(|_| ())
    }

    /// Registry: a new connection whose view allows only `names` (each already allowed here).
    pub fn view(&mut self, names: &[&[u8]], rights: u32) -> Result<Fs, i32> {
        let c = sys::channel_create();
        if c.status != 0 {
            return Err(c.status);
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        let mut payload = Vec::new();
        for (i, n) in names.iter().enumerate() {
            if i > 0 {
                payload.push(0);
            }
            payload.extend_from_slice(n);
        }
        match self.call(file::op::VIEW, 0, rights, 0, 0, &payload, Some(theirs)) {
            Ok(r) if r.status == 0 => Ok(Fs::new(mine)),
            Ok(r) => {
                sys::handle_close(mine);
                Err(r.status)
            }
            Err(e) => {
                sys::handle_close(mine);
                Err(e)
            }
        }
    }

    pub fn read(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, i32> {
        Ok(self
            .simple(file::op::READ, offset, len as u64, &[])?
            .payload)
    }

    /// Read up to `out.len()` bytes at `offset` into `out`, with no allocation: how many (never more than asked: a server's
    /// reply is not trusted to fit).
    pub fn read_into(&mut self, offset: u64, out: &mut [u8]) -> Result<usize, i32> {
        let len = out.len() as u64;
        self.transact(file::op::READ, 0, 0, offset, len, &[], None, |r, handle| {
            // (a reply to a read carries no handle; one that does is a misbehaving server's, and ours to close)
            if let Some(h) = handle {
                sys::handle_close(h);
            }
            if r.status != 0 {
                return Err(r.status);
            }
            let n = r.payload.len().min(out.len());
            out[..n].copy_from_slice(&r.payload[..n]);
            Ok(n)
        })?
    }

    /// The whole file.
    pub fn read_all(&mut self) -> Result<Vec<u8>, i32> {
        let mut out = Vec::new();
        loop {
            let chunk = self.read(out.len() as u64, file::MAX_IO)?;
            if chunk.is_empty() {
                return Ok(out);
            }
            out.extend_from_slice(&chunk);
        }
    }

    pub fn write(&mut self, offset: u64, data: &[u8]) -> Result<usize, i32> {
        Ok(self.simple(file::op::WRITE, offset, 0, data)?.a as usize)
    }

    /// Write all of `data` from `offset`, in protocol-sized pieces.
    pub fn write_all(&mut self, mut offset: u64, mut data: &[u8]) -> Result<(), i32> {
        while !data.is_empty() {
            let n = data.len().min(file::MAX_IO);
            let w = self.write(offset, &data[..n])?;
            offset += w as u64;
            data = &data[w..];
        }
        Ok(())
    }

    pub fn size(&mut self) -> Result<u64, i32> {
        Ok(self.simple(file::op::GETSIZE, 0, 0, &[])?.a)
    }

    pub fn set_size(&mut self, size: u64) -> Result<(), i32> {
        self.simple(file::op::SETSIZE, size, 0, &[]).map(|_| ())
    }

    fn parse_stat(a: &Answer) -> Result<Stat, i32> {
        let info = file::StatInfo::decode(a.a, &a.payload).map_err(|_| -4)?;
        Ok(Stat {
            is_dir: info.kind == 2,
            size: info.size,
            info,
        })
    }

    /// Stat `path` relative to this directory (empty: the directory itself).
    pub fn stat(&mut self, path: &[u8]) -> Result<Stat, i32> {
        self.stat_stop(path, 0).map_err(|s| match s {
            Stopped::Link { .. } => file::status::SYMLINK,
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

    pub fn fstat(&mut self) -> Result<Stat, i32> {
        let a = self.simple(file::op::FSTAT, 0, 0, &[])?;
        Self::parse_stat(&a)
    }

    /// The target text of the symlink `path` (relative to this directory; the link itself is the last component).
    pub fn readlink(&mut self, path: &[u8]) -> Result<Vec<u8>, i32> {
        self.simple(file::op::READLINK, 0, 0, path)
            .map(|a| a.payload)
    }

    /// Make a symlink `path` (relative to this directory) pointing at `target` (needs `CREATE`; the server refuses an absolute
    /// target or one that climbs above this connection's root).
    pub fn symlink(&mut self, path: &[u8], target: &[u8]) -> Result<(), i32> {
        let (a, payload) = file::encode_symlink(path, target);
        let r = self.call(file::op::SYMLINK, 0, 0, a, 0, &payload, None)?;
        if r.status == 0 {
            Ok(())
        } else {
            Err(r.status)
        }
    }

    /// Make everything written so far durable (`fsync`): the reply comes when the server has committed.
    pub fn sync(&mut self) -> Result<(), i32> {
        self.simple(file::op::SYNC, 0, 0, &[]).map(|_| ())
    }

    /// Set attribute `name` of this connection's node (`ty`: 0 bytes, 1 text, 2 u64, 3 i64; the value as on the wire).
    pub fn attr_set(&mut self, ty: u8, name: &[u8], value: &[u8]) -> Result<(), i32> {
        self.simple(
            file::op::ATTR_SET,
            0,
            0,
            &file::encode_attr_set(ty, name, value),
        )
        .map(|_| ())
    }

    /// The type and value of an attribute.
    pub fn attr_get(&mut self, name: &[u8]) -> Result<(u8, Vec<u8>), i32> {
        let a = self.simple(file::op::ATTR_GET, 0, 0, name)?;
        Ok((a.a as u8, a.payload))
    }

    pub fn attr_remove(&mut self, name: &[u8]) -> Result<(), i32> {
        self.simple(file::op::ATTR_REMOVE, 0, 0, name).map(|_| ())
    }

    /// The names of all attributes (follows the paging cookie).
    pub fn attr_list(&mut self) -> Result<Vec<Vec<u8>>, i32> {
        let mut all: Vec<Vec<u8>> = Vec::new();
        loop {
            let cookie = all.last().cloned().unwrap_or_default();
            let a = self.simple(file::op::ATTR_LIST, 0, 0, &cookie)?;
            let names = file::decode_names(&a.payload)
                .map_err(|_| abi::status::Status::InvalidArgs.code())?;
            let empty = names.is_empty();
            all.extend(names);
            if a.a == 0 || empty {
                return Ok(all);
            }
        }
    }

    /// Create an index on a user attribute (this connection is a directory).
    pub fn make_index(&mut self, ty: u8, name: &[u8]) -> Result<(), i32> {
        self.simple(
            file::op::MAKE_INDEX,
            0,
            0,
            &file::encode_make_index(ty, name),
        )
        .map(|_| ())
    }

    /// One page of a query below this directory: the hits, whether there are more, and where to ask again: the `(key, id)` to send as
    /// `after` (the server's resume record when its work budget stopped the call, else the last hit; `None` when there are no hits
    /// and no record). A page may hold fewer hits than `max`, or none, and still have more: page until `more` is false.
    #[allow(clippy::type_complexity)]
    pub fn query(
        &mut self,
        q: &file::Query<'_>,
    ) -> Result<(Vec<file::QueryHit>, bool, Option<(Vec<u8>, u64)>), i32> {
        let (flags, payload) = q.encode();
        let a = self.call(file::op::QUERY, 0, 0, q.max, flags, &payload, None)?;
        if a.status != 0 {
            return Err(a.status);
        }
        let (hits, resume) = file::decode_hits(a.a, &a.payload)
            .map_err(|_| abi::status::Status::InvalidArgs.code())?;
        let after = resume.or_else(|| hits.last().map(|h| (h.key.clone(), h.id)));
        Ok((hits, a.a & file::query_reply::MORE != 0, after))
    }

    pub fn mkdir(&mut self, name: &[u8]) -> Result<(), i32> {
        self.simple(file::op::MKDIR, 0, 0, name).map(|_| ())
    }

    /// Move `old` to `new` (paths relative to this directory); an existing file or empty directory
    /// at `new` is replaced.
    pub fn rename(&mut self, old: &[u8], new: &[u8]) -> Result<(), i32> {
        let mut both = old.to_vec();
        both.extend_from_slice(new);
        self.simple(file::op::RENAME, old.len() as u64, 0, &both)
            .map(|_| ())
    }

    pub fn unlink(&mut self, name: &[u8]) -> Result<(), i32> {
        self.simple(file::op::UNLINK, 0, 0, name).map(|_| ())
    }

    /// All entries of this directory, in name order (follows the paging cookie).
    pub fn read_dir(&mut self) -> Result<Vec<DirEntry>, i32> {
        let mut all: Vec<DirEntry> = Vec::new();
        loop {
            let cookie: Vec<u8> = all.last().map(|e| e.name.clone()).unwrap_or_default();
            let page = self.read_dir_page(&cookie, 0)?;
            if page.is_empty() {
                return Ok(all);
            }
            all.extend(page);
        }
    }

    /// The entries after `cookie` (the last name seen; empty for the start) that fit `max` bytes of reply (0: the most a reply
    /// holds); none at the end.
    pub fn read_dir_page(&mut self, cookie: &[u8], max: usize) -> Result<Vec<DirEntry>, i32> {
        let a = self.simple(file::op::READDIR, 0, max as u64, cookie)?;
        file::decode_entries(&a.payload).map_err(|_| -4)
    }

    /// The file's VMO (read-only; a boot-image file's own pages, T307) and the `(offset, length)` of the file in it (the offset is 0 from memfsd).
    pub fn get_vmo(&mut self) -> Result<(u64, u64, u64), i32> {
        let a = self.call(file::op::GETVMO, 0, 0, 0, 0, &[], None)?;
        if a.status != 0 {
            if let Some(h) = a.handle {
                sys::handle_close(h);
            }
            return Err(a.status);
        }
        let h = a.handle.ok_or(-4)?;
        if a.payload.len() != 8 {
            sys::handle_close(h);
            return Err(-4);
        }
        let mut len = [0u8; 8];
        len.copy_from_slice(&a.payload);
        Ok((h, a.a, u64::from_le_bytes(len)))
    }

    /// A handle to the file's data (`which` 0) or to its state page (1): [`crate::direct::Direct`] is what uses them.
    pub fn data_vmo(&mut self, which: u64) -> Result<u64, i32> {
        let r = self.simple(file::op::DATA_VMO, which, 0, &[])?;
        r.handle.ok_or(-4)
    }

    /// Write at most [`file::MAX_IO`] bytes at the file's end as the server finds it: (how many, the offset they went to).
    pub fn append(&mut self, data: &[u8]) -> Result<(usize, u64), i32> {
        let r = self.simple(file::op::APPEND, 0, 0, data)?;
        let at: [u8; 8] = r.payload.as_slice().try_into().map_err(|_| -4)?;
        Ok((r.a as usize, u64::from_le_bytes(at)))
    }

    pub fn close(self) {
        sys::handle_close(self.ch);
    }
}
