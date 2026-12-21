//! The service runtime (slice R, R-SPEC.md, OD84): what every server used to hand-roll. A **port**, a table
//! of **connections** (each a channel end bound to the port), **accounts** (who may use how much of the
//! server), the **one backpressure policy** (a message the client has no room for, a notice or the reply to a client that writes and reads, is held until the
//! client's queue has room (its WRITABLE), charged to the connection's account and ended after a timeout; **a reply the kernel refuses for quota or memory is
//! not held** (no event says that room is back, and no timer stands in for one: OD420, NET-DESIGN's amendment of 2026-12-17): it is dropped and the request is
//! answered at once with a header-only reply that carries the refusal's status ([`Frame`]), the connection stays usable, and if that small write is refused too
//! the connection ends) and the **one violation policy** (a
//! malformed frame closes that connection and counts against its account; it never ends the service).
//!
//! **Replies to calls (CALL4, OD421).** A client that sends its request with `channel_call` has it read with a reply id (`channel_read`'s `a3`, CALL2), which
//! the runtime hands the server in the request's [`Req`] token. The reply goes to that call with `channel_reply` ([`Core::reply`]): to the call's record, never
//! through the client's queue, so it needs no room and is never held; a call that has ended answers CALLER_GONE, which is counted ([`Core::callers_gone`]) and is
//! no error. A server that answers later keeps the token. A message that was written (reply id 0) is answered by a plain write, held when its client has no room.
//! Everything else the server writes (notices, requests of its own) goes by [`Core::send`]. Nothing here sends a request again, and no server keeps a table of
//! request ids: a timeout means the outcome is unknown.
//!
//! The pure parts (accounts, the connection table, held messages) are the `svc` crate, tested on the host;
//! this module wraps them around the syscalls. A server owns a [`Core`] next to its own state and implements
//! [`Service`]; [`run`] is the loop.

use crate::abi::signals;
use crate::abi::status::Status;
use crate::sys;
use crate::PortPacket;
extern crate alloc;

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use falloc::{FVec, OrAbort};
// (`HeapRoom` is rt's own probe of the heap, for the vectors rt keeps itself: FA5 replaces them with `falloc` types and deletes it)
#[allow(deprecated)]
use svc::Room;
use svc::{AccountId, Accounts, ConnTable, CookieBegin, Limits};

/// The frame of a header-only reply: what a client of this server decodes as "the request failed with this status". The runtime cannot know a protocol's reply
/// layout or its status codes (a reply's bytes are the server's), so a server names them once, in [`Core::new`]. Every layout starts with the request's
/// `txid:u32` and the `status:i32`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    /// `proto::file`: `txid, status, a:u64 = 0, len:u32 = 0` (20 bytes); the protocol's `QUOTA` (-106) and the kernel's NO_MEMORY.
    File,
    /// `txid, status` and nothing else (8 bytes), kernel status codes (a test's server).
    Short,
    /// `proto::blk`: `txid, status` (8 bytes); the protocol's `NoMemory` (7) for either refusal.
    Blk,
    /// `proto::devmgr`: `txid, status` (8 bytes); the protocol's `Quota` (5) and `NoMemory` (7).
    Devmgr,
    /// `proto::net`: `txid, status` (8 bytes), the protocol's own codes (`QUOTA` 6, `NO_MEMORY` 17).
    Net,
    /// `proto::random`: `txid, status` (8 bytes); the protocol's `NO_MEMORY` (3) for either refusal.
    Random,
    /// `proto::memd`: `txid, status, len:u32 = 0` (12 bytes); `NO_ROOM` (3) for either refusal.
    Memd,
    /// `proto::launch`: `txid, status, version:u32` (12 bytes), kernel status codes.
    Launch,
    /// `proto::clock`: `txid, status`, and the time and its quality zero (24 bytes), kernel status codes (the client reads a negative status as the kernel's).
    Clock,
}

/// The longest header-only reply of any [`Frame`].
const FRAME_MAX: usize = 24;
const _: () = assert!(
    proto::file::REPLY_HEADER <= FRAME_MAX
        && proto::launch::REPLY_LEN <= FRAME_MAX
        && proto::clock::REPLY_LEN <= FRAME_MAX
        && proto::net::REPLY_HEADER <= FRAME_MAX
);

impl Frame {
    /// The bytes of the header-only reply of `txid` for the refusal `why` ([`Status::Quota`] or [`Status::NoMemory`]), as the runtime writes them.
    pub fn refusal(self, txid: u32, why: Status) -> Vec<u8> {
        let mut out = [0u8; FRAME_MAX];
        let n = self.encode(txid, why, &mut out);
        out[..n].to_vec()
    }

    /// The header-only reply of `txid` for the refusal `why` (QUOTA or NO_MEMORY), built in `out` (no allocation: a refusal is answered when memory is short):
    /// its length.
    fn encode(self, txid: u32, why: Status, out: &mut [u8; FRAME_MAX]) -> usize {
        let quota = why == Status::Quota;
        let status = match self {
            Frame::File if quota => proto::file::status::QUOTA,
            Frame::Blk => proto::blk::Status::NoMemory as i32,
            Frame::Devmgr => {
                if quota {
                    proto::devmgr::Status::Quota as i32
                } else {
                    proto::devmgr::Status::NoMemory as i32
                }
            }
            Frame::Net => {
                if quota {
                    proto::net::status::QUOTA
                } else {
                    proto::net::status::NO_MEMORY
                }
            }
            Frame::Random => proto::random::status::NO_MEMORY,
            Frame::Memd => proto::memd::status::NO_ROOM,
            _ => why.code(),
        };
        *out = [0; FRAME_MAX];
        out[0..4].copy_from_slice(&txid.to_le_bytes());
        out[4..8].copy_from_slice(&status.to_le_bytes());
        match self {
            Frame::File => proto::file::REPLY_HEADER,
            Frame::Short | Frame::Blk | Frame::Devmgr | Frame::Net | Frame::Random => 8,
            Frame::Memd => 12,
            Frame::Launch => {
                out[8..12].copy_from_slice(&proto::launch::reply_bytes(txid, status)[8..12]);
                proto::launch::REPLY_LEN
            }
            Frame::Clock => proto::clock::REPLY_LEN,
        }
    }
}

/// Fallible admission against the real heap (QDEF2, D20, INVARIANTS SV1): can the heap grow by `bytes`? The caller asks for what its
/// admission allocates (a record and the nodes a tree insert may split, `svc::split_bytes`), and a reply that may be large is built
/// where it is, with `try_reserve` and a `NO_MEMORY` reply, so no slack is asked beyond it. The probe allocates `bytes` as blocks of
/// at most a page and holds them all at once, then frees them: what the admission allocates is small blocks, cut from spans of single
/// pages, and the heap shows that it can serve that many of them without a run of pages in one piece (D20: a contiguous probe was
/// refused after a burst, with most of the heap's pages free in fragments). A null result is no.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeapRoom;

/// The size of the blocks the probe holds at once.
const PROBE_PIECE: usize = PAGE_BYTES;
const PAGE_BYTES: usize = 4096;
/// The most blocks held at once (the rest of a larger ask is one block).
const PROBE_PIECES: usize = 32;

#[allow(deprecated)]
impl Room for HeapRoom {
    fn room(&mut self, bytes: usize) -> bool {
        // (whole pages: a tail of a few hundred bytes would be a block of a class whose span may be several pages)
        let pieces = bytes.div_ceil(PROBE_PIECE);
        if pieces > PROBE_PIECES {
            // a large ask: the held pieces, and the rest in one block
            let rest = bytes - PROBE_PIECES * PROBE_PIECE;
            return self.room_blocks(PROBE_PIECE, PROBE_PIECES) && self.room_blocks(rest, 1);
        }
        self.room_blocks(PROBE_PIECE, pieces)
    }

    fn room_blocks(&mut self, size: usize, count: usize) -> bool {
        let Ok(layout) = alloc::alloc::Layout::from_size_align(size.max(1), 16) else {
            return false;
        };
        // (more than a batch is probed in batches: each is held at once, and the batches one after another)
        let mut left = count;
        while left > 0 {
            let n = left.min(PROBE_PIECES);
            if !Self::hold_and_free(layout, n) {
                return false;
            }
            left -= n;
        }
        true
    }
}

impl HeapRoom {
    /// `count` (at most [`PROBE_PIECES`]) blocks of `layout` held at once, then freed: did the heap give them all?
    fn hold_and_free(layout: alloc::alloc::Layout, count: usize) -> bool {
        use alloc::alloc::{alloc, dealloc};
        let mut held = [core::ptr::null_mut::<u8>(); PROBE_PIECES];
        let mut got = 0;
        // SAFETY: the layout has a non-zero size; each block is freed with that layout, once, and none is read or written.
        // (`black_box`: the compiler may drop an allocation that is only freed again, and then the probe would ask the heap nothing.)
        unsafe {
            while got < count {
                let p = core::hint::black_box(alloc(layout));
                if p.is_null() {
                    break;
                }
                held[got] = p;
                got += 1;
            }
            for &p in &held[..got] {
                dealloc(p, layout);
            }
        }
        got == count
    }
}

/// One request as the runtime read it: its connection and the **reply id** the kernel gave it (CALL2, `channel_read`'s `a3`), the token a reply is made with
/// ([`Core::reply`]). `rid` is 0 for a message that was written, not called: its client reads the reply from its queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Req {
    pub key: u64,
    pub rid: u64,
}

/// What the loop calls on a server.
pub trait Service {
    /// Per-connection state (what the server needs to know about who it is talking to).
    type Conn;
    /// The runtime the server owns (the server keeps its `Core` next to its own state).
    fn core(&mut self) -> &mut Core<Self::Conn>;
    /// One request arrived on connection `key`, with the handles that came with it (the callee owns them:
    /// it must close or keep each). `req` names the connection and carries the kernel's reply id of the request (`channel_read`'s `a3`: 0 for a
    /// message written plainly). Replies go out through `core().reply(req, ..)`, which a server that answers later keeps `req` for (CALL4); notices and the server's
    /// own requests go through `core().send`.
    fn request(&mut self, req: Req, msg: &[u8], handles: &[u64]);
    /// A connection ended (its state is handed back so the server can release what it held).
    fn closed(&mut self, conn: Self::Conn);
    /// An event on something that is not a connection (a key the server bound itself on the port, for example
    /// a listener it watches). Keys the runtime hands out count up from 1; use keys with the top bit set.
    fn other_event(&mut self, _key: u64, _observed: u32) {}
    /// A back-end channel watched with [`Core::watch_backend`] has something to take: a reply, or its end. The server takes what
    /// its `pipeline::Backend` has until there is nothing, answers the connections that waited (`send`, then [`Core::resume`]),
    /// and unwatches a back end that has died (its channel would be reported for ever).
    fn backend(&mut self, _key: u64) {}

    /// The latest time (`sys::clock_get` ticks) the loop may sleep to even if nothing arrives (a server with timers, like
    /// the network stack's ARP retries and its safety poll). `None`: sleep until an event.
    fn next_deadline(&mut self) -> Option<u64> {
        None
    }

    /// Called once per loop iteration, after the events of that wake-up were dispatched (and after a timeout): the place
    /// for work that is not driven by a connection.
    fn tick(&mut self) {}
}

struct Slot<C> {
    ch: u64,
    /// The kernel object id of `ch`, to spot a client that hands over both ends of one channel.
    koid: u64,
    state: C,
    /// The request waits on a back end (`park`): the connection is not read. A flag in the slot, so that it costs no allocation.
    parked: bool,
    /// The held message answers a request (written by [`Core::reply`] to a client that writes and reads), not a notice: if the kernel refuses it for quota or
    /// memory when it is sent again, the request is answered with a header-only reply; a notice cannot be, and its connection ends.
    held_answers: bool,
}

/// How a read from a connection ended.
pub enum Read {
    /// A message, the handles that came with it and its reply id (0: written, not called).
    Msg(Vec<u8>, Vec<u64>, u64),
    /// Nothing to read now (or a reply is being held, so nothing is read).
    Nothing,
    /// The connection ended (the peer closed, or the message broke the protocol: it has been closed).
    Ended,
}

/// How a send ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Sent {
    Sent,
    /// The client had no room: the reply is held and the connection is not read again until it drains.
    Held,
    /// The kernel refused the reply for quota or memory: it was dropped (its handle closed) and the request was answered with a header-only reply that carries the
    /// status. The connection stays. A server that acted on a reply being delivered (a claim granted) must undo it.
    Refused,
    /// The connection was closed (a hopeless write, no memory, or the account could not hold the reply).
    Closed,
}

/// The runtime around one port.
pub struct Core<C> {
    port: u64,
    accounts: Accounts,
    conns: ConnTable<Slot<C>>,
    /// Kernel object ids of the channel ends we serve.
    own: BTreeSet<u64>,
    rx: Vec<u8>,
    max_handles: usize,
    hold_timeout: u64,
    /// Connections that ended since the server last looked (see `pop_closed`).
    closed: Vec<C>,
    /// Set by `exit_with`: the loop returns this once the current request is done.
    exit: Option<i32>,
    /// The frame of the header-only reply that answers a request whose reply the kernel refused for quota or memory.
    frame: Frame,
    /// Replies answered with a refusal's status instead of the reply (`Core::refusals_answered`).
    refusals: u64,
    /// The reply `run` keeps back to send with its next wait (`channel_reply_wait`, IPF1): the last one a request produced.
    pending: Option<Pending>,
    /// Set by `run` around a request: `send` keeps its reply in `pending`.
    defer: bool,
    /// The port keys of the back-end channels (`watch_backend`).
    backends: BTreeSet<u64>,
    /// Connections whose held reply the server wants to hear of when it is delivered (`notify_unheld`), and those delivered since (`take_unheld`).
    unheld: svc::DeliveryWatch,
    /// Replies to calls that had ended (`Core::callers_gone`).
    caller_gone: u64,
}

/// What `Core::notify_unheld` found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unheld {
    /// No reply is held for the connection: nothing will be said, what the server wanted to wait for is already so.
    NotHeld,
    /// It will be said, by `pop_unheld`, when the held reply is delivered.
    Watching,
    /// The heap has no room to promise it: the server decides (the stack starves the listener at once).
    NoRoom,
}

/// The bytes of a message a server sends: a [`Vec`] (the servers not yet on falloc) or an [`FVec`] (what `proto`'s encoders make).
pub enum ReplyBytes {
    Heap(Vec<u8>),
    Fallible(FVec<u8>),
}

impl core::ops::Deref for ReplyBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            ReplyBytes::Heap(v) => v,
            ReplyBytes::Fallible(v) => v,
        }
    }
}

impl From<Vec<u8>> for ReplyBytes {
    fn from(v: Vec<u8>) -> Self {
        ReplyBytes::Heap(v)
    }
}

impl From<FVec<u8>> for ReplyBytes {
    fn from(v: FVec<u8>) -> Self {
        ReplyBytes::Fallible(v)
    }
}

/// A reply not yet written: the connection, its channel, the bytes and the handle that goes with them.
struct Pending {
    key: u64,
    ch: u64,
    bytes: ReplyBytes,
    handle: Option<u64>,
    /// The reply id of the call this answers (CALL2), 0 for a message written plainly.
    rid: u64,
    /// The message answers a request ([`Core::reply`]), so a refusal for quota or memory is answered with a header-only reply; a [`Core::send`] (a notice, a
    /// request of the server's own) has no request to answer.
    answers: bool,
}

/// What a connection is bound for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Watch {
    /// Requests (READABLE) and the client leaving.
    Requests,
    /// A reply is held for room in the client's queue: WRITABLE (room for a maximum-size message) and the client leaving.
    Room,
}

impl<C> Core<C> {
    /// What one connection of state `C` keeps in the server's heap, as a share (its entries' share of the tables' chunks, [`svc::conn_bytes`]) and the
    /// room for its state when it ends. A server that makes the client pay for what its connections cost (netd charges it to the account, in bytes) adds this to the
    /// state's own cost.
    pub const fn conn_share_bytes() -> usize {
        svc::conn_bytes::<Slot<C>>() + core::mem::size_of::<C>()
    }

    /// A runtime on `port`: `pool` is the server's total (the root account's limits), `max_msg` the largest
    /// request in bytes, `max_handles` the most handles one request may carry (a message with more is a
    /// protocol violation), `hold_timeout` how long (ticks) a reply may be held before its connection ends, `frame` the layout of the header-only reply that
    /// answers a request whose reply the kernel refused for quota or memory.
    pub fn new(
        port: u64,
        pool: Limits,
        max_msg: usize,
        max_handles: usize,
        hold_timeout: u64,
        frame: Frame,
    ) -> Core<C> {
        Core {
            port,
            // (startup: the root account's record, before the server has served anyone)
            accounts: Accounts::new(pool).or_abort("the root account"),
            conns: ConnTable::new(),
            own: BTreeSet::new(),
            rx: alloc::vec![0u8; max_msg],
            max_handles,
            hold_timeout,
            closed: Vec::new(),
            exit: None,
            frame,
            refusals: 0,
            pending: None,
            defer: false,
            backends: BTreeSet::new(),
            unheld: svc::DeliveryWatch::new(),
            caller_gone: 0,
        }
    }

    /// Watch the back-end channel `ch` under `key` (top bit set, as every key that is not a connection's): its events go to
    /// [`Service::backend`]. `false` if the port cannot watch it.
    pub fn watch_backend(&mut self, ch: u64, key: u64) -> bool {
        let mask = signals::READABLE | signals::PEER_CLOSED;
        let ok = sys::port_bind(self.port, ch, mask, key).status() == Some(Status::Ok);
        if ok {
            self.backends.insert(key);
        }
        ok
    }

    /// Bind the read request [`crate::aread::Reader::handle`] names under `key` (top bit set, like every key that is not a connection's): `ONESHOT` for READABLE, so
    /// the completion arrives once, in [`Service::other_event`] (`key`, the signals), and carries no payload. Call it after [`crate::aread::Reader::start`] and again
    /// whenever [`crate::aread::Advance::rebind`] says so (a spent or replaced request's binding is gone: the key is free). `false` if the reader has no request or the
    /// port cannot bind it (`QUOTA`, `NO_MEMORY`: the caller ends the read, dropping the reader, which cancels it).
    pub fn bind_read(&mut self, r: &crate::aread::Reader, key: u64) -> bool {
        r.handle().is_some_and(|h| self.bind_request(h, key))
    }

    /// [`Core::bind_read`] for the request a [`crate::spawn::Load`] waits for.
    pub fn bind_load(&mut self, l: &crate::spawn::Load, key: u64) -> bool {
        l.handle().is_some_and(|h| self.bind_request(h, key))
    }

    /// Arm the `ONESHOT` binding of `key` again: the request it names reported and was not complete when taken ([`crate::aread::Advance`] with `Pending` and no
    /// `rebind`), so its binding, which a report disarms and only the closing of its handle ends, must be armed to report once more.
    pub fn rearm_read(&mut self, key: u64) -> bool {
        crate::aread::rearm(self.port, key)
    }

    fn bind_request(&mut self, handle: u64, key: u64) -> bool {
        sys::port_bind_flags(
            self.port,
            handle,
            signals::READABLE,
            key,
            abi::port_flags::ONESHOT,
        )
        .status
            == 0
    }

    pub fn unwatch_backend(&mut self, key: u64) {
        if self.backends.remove(&key) {
            sys::port_unbind(self.port, key);
        }
    }

    /// The request just read from `key` waits on a back end: the connection is not read until [`Core::resume`], so its replies
    /// keep their order, a client has one request waiting at a time, and every other connection is served meanwhile. A client
    /// that leaves meanwhile is seen at the resume (or by the admission check of a full account).
    pub fn park(&mut self, key: u64) {
        if let Some(slot) = self.conns.get_mut(key) {
            if !slot.parked {
                slot.parked = true;
                sys::port_unbind(self.port, key);
            }
        }
    }

    pub fn is_parked(&self, key: u64) -> bool {
        self.conns.get(key).is_some_and(|s| s.parked)
    }

    /// The parked request of `key` has been answered (call it after the `send`): read the connection again. Nothing if the
    /// connection has ended, or if the reply is held for room (its binding reads the connection again when it has gone).
    pub fn resume(&mut self, key: u64) {
        match self.conns.get_mut(key) {
            Some(slot) if slot.parked => slot.parked = false,
            _ => return,
        }
        if self.conns.is_held(key) {
            return;
        }
        let Some(ch) = self.conns.get(key).map(|s| s.ch) else {
            return;
        };
        if !self.bind(key, ch, Watch::Requests) {
            // (a connection the port cannot watch cannot be served)
            self.close_conn(key);
        }
    }

    /// A `Connect` or `Accept` with `cookie` has arrived on connection `key` (OD207; see `svc::CookieTable`).
    pub fn begin_cookie(&mut self, key: u64, cookie: u32) -> CookieBegin {
        self.conns
            .begin_cookie(&mut self.accounts, key, cookie)
            .unwrap_or(CookieBegin::InFlight)
    }

    /// Remember the notice that answers `cookie` on `key`, and send it there.
    pub fn send_cookie_notice(
        &mut self,
        key: u64,
        cookie: u32,
        notice: impl Into<ReplyBytes>,
    ) -> Sent {
        let notice: ReplyBytes = notice.into();
        self.conns
            .record_cookie(&mut self.accounts, key, cookie, &notice);
        self.send(key, notice, None)
    }

    /// Forget `cookie` of `key` (a request that ended without a notice).
    pub fn forget_cookie(&mut self, key: u64, cookie: u32) {
        self.conns.forget_cookie(&mut self.accounts, key, cookie);
    }

    /// The cookies the connection remembers and what they cost its account.
    pub fn cookies_held(&self, key: u64) -> Option<(usize, u32)> {
        self.conns.cookies_held(key)
    }

    /// The wait of `run`: with a reply kept back, `channel_reply_wait` writes it and waits; else `port_wait_many`. The wait's status and how many
    /// packets it wrote (`Ok` with none: the reply could not be written and nothing was waited for, which `written` has dealt with). `None`: the
    /// port fails.
    fn wait(
        &mut self,
        port: u64,
        packets: &mut [PortPacket],
        deadline: u64,
    ) -> Option<(Option<Status>, usize)> {
        let Some(p) = self.pending.take() else {
            let r = sys::port_wait_many(port, packets, deadline);
            return Some((r.status(), r.a1));
        };
        let hs = [p.handle.unwrap_or(0)];
        let n = usize::from(p.handle.is_some());
        let r =
            sys::channel_reply_wait_id(p.ch, p.rid, &p.bytes, &hs[..n], port, packets, deadline);
        if r.a2 != 0 {
            return Some((r.status(), r.a1));
        }
        // (not sent: the write's error, and nothing was waited for)
        let status = r.status();
        self.written(p, status);
        Some((Some(Status::Ok), 0))
    }

    /// End the service after the current request (a server whose device stopped answering, say): `run`
    /// returns `code`.
    pub fn exit_with(&mut self, code: i32) {
        self.exit = Some(code);
    }

    pub fn accounts(&mut self) -> &mut Accounts {
        &mut self.accounts
    }

    /// Give back held bytes charged to `account` that no connection holds (a server's own record for the client: a queued read), and end
    /// the account if nothing else keeps it (the client has gone while the record stood).
    pub fn release_held(&mut self, account: AccountId, bytes: u32) {
        self.accounts.release_held(account, bytes);
        self.reap_account(account);
    }

    /// A child account of `parent` (see `Accounts::open`), admitted only if the heap can grow by it: `NoMemory` otherwise, and the
    /// server lives on.
    pub fn open_account(
        &mut self,
        parent: AccountId,
        limits: Limits,
    ) -> Result<AccountId, svc::Refuse> {
        self.accounts.open(parent, limits)
    }

    /// Would a new connection be admitted to `account` now? (A server that must not create or change
    /// anything for an open that will be refused asks first.) Before the answer is no, the connections whose
    /// clients have closed them are ended: a client that closes one and then opens another has room for it,
    /// whichever of the two the port reports first (its requests may be on a connection already waiting
    /// there). On a refusal only, and only the connections that count against the full account are asked.
    pub fn would_admit(&mut self, account: AccountId) -> bool {
        self.admit(account).is_ok()
    }

    /// `would_admit`, with the reason for a refusal: `Quota` (an account on the chain is at its connection limit) or `NoMemory` (the
    /// server's heap cannot grow by a connection, `HeapRoom`).
    pub fn admit(&mut self, account: AccountId) -> Result<(), svc::Refuse> {
        if let Some(full) = self.accounts.full_for_conn(account) {
            self.reap_closed(full);
        }
        if !self.accounts.would_admit_conn(account) {
            return Err(svc::Refuse::Quota);
        }
        // (the room for the connection's entries, made now: the insert that follows finds it made)
        self.conns.reserve_one()?;
        Ok(())
    }

    /// End the connections of `top` and the accounts below it whose peer is closed and that have nothing left to read. Only that
    /// subtree is walked (`ConnTable::keys_within`): the cost is the full account's own state, never every connection of the server.
    fn reap_closed(&mut self, top: AccountId) {
        // (the keys are listed first: ending a connection changes the index being walked)
        let keys: Vec<u64> = self.conns.keys_within(&self.accounts, top).collect();
        for key in keys {
            let Some(slot) = self.conns.get(key) else {
                continue;
            };
            let r = sys::object_signals(slot.ch);
            let pending = r.a1 as u32 & (signals::PEER_CLOSED | signals::READABLE);
            if r.status == 0 && pending == signals::PEER_CLOSED {
                self.close_conn(key);
            }
        }
    }

    /// The port (a server may bind its own objects on it, with keys that have the top bit set).
    pub fn port(&self) -> u64 {
        self.port
    }

    /// The channel end connection `key` is served on (a server that parks a request and must see its client leave binds it for PEER_CLOSED itself).
    pub fn channel_of(&self, key: u64) -> Option<u64> {
        self.conns.get(key).map(|s| s.ch)
    }

    pub fn has_conn(&self, key: u64) -> bool {
        self.conns.get(key).is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.conns.is_empty()
    }

    pub fn len(&self) -> usize {
        self.conns.len()
    }

    pub fn conn(&self, key: u64) -> Option<&C> {
        self.conns.get(key).map(|s| &s.state)
    }

    pub fn conn_mut(&mut self, key: u64) -> Option<&mut C> {
        self.conns.get_mut(key).map(|s| &mut s.state)
    }

    /// The account a connection belongs to.
    pub fn account_of(&self, key: u64) -> Option<AccountId> {
        self.conns.account(key)
    }

    /// Connections that ended since the last call, to release what they held (`Service::closed`).
    /// One at a time and in place, so that the vector keeps the capacity `try_add_conn` reserved: a close allocates nothing, ever.
    pub fn pop_closed(&mut self) -> Option<C> {
        let c = self.closed.pop();
        if c.is_none() {
            self.trim_closed();
        }
        c
    }

    /// Nothing outlives the clients (SV1): when the vector of ended states is empty and holds more than twice what the live connections can
    /// need, it is replaced by one that holds what they need. The new one is asked for first and fallibly (a heap at its edge keeps the
    /// old); the old one is freed, which allocates nothing, so a close still allocates nothing.
    fn trim_closed(&mut self) {
        let need = self.conns.len() + 1;
        if !self.closed.is_empty() || self.closed.capacity() <= 2 * need + 8 {
            return;
        }
        let mut fresh: Vec<C> = Vec::new();
        if fresh.try_reserve_exact(need).is_ok() {
            self.closed = fresh;
        }
    }

    /// Bind a connection for what it is waiting for (see `Watch`). A reply held for room waits on the client's WRITABLE, which means room for a message of
    /// the maximum size (OF3): when it is up the reply (at most that size) goes, so the binding never reports without the write succeeding, except when
    /// another writer to the same end took the room first (the signal is then down again, and the binding quiet).
    fn bind(&self, key: u64, ch: u64, watch: Watch) -> bool {
        sys::port_unbind(self.port, key);
        let mask = match watch {
            Watch::Requests => signals::READABLE | signals::PEER_CLOSED,
            Watch::Room => signals::WRITABLE | signals::PEER_CLOSED,
        };
        sys::port_bind(self.port, ch, mask, key).status() == Some(Status::Ok)
    }

    /// Start serving `ch` as a connection of `account`. `None` if it cannot be served (not a channel end we
    /// may read and write, both ends of one channel, the port cannot watch it, or the account is at its
    /// limit): nothing changes then, and the handle is still the caller's to close.
    pub fn add_conn(&mut self, ch: u64, account: AccountId, state: C) -> Option<u64> {
        self.try_add_conn(ch, account, state).ok()
    }

    /// [`Core::add_conn`] saying why it refused: `Invalid` for a handle that cannot be served, `Quota` for an account at its limit
    /// and `NoMemory` for a heap that cannot grow by what the connection costs (the reply for the last is `NO_MEMORY`).
    pub fn try_add_conn(
        &mut self,
        ch: u64,
        account: AccountId,
        state: C,
    ) -> Result<u64, svc::Refuse> {
        // Only a channel end we may read and write can be served: probe with a zero-sized read (an event
        // or a VMO answers WRONG_TYPE; a channel says SHOULD_WAIT, PEER_CLOSED or BUFFER_TOO_SMALL and
        // loses nothing).
        let probe = sys::channel_read(ch, core::ptr::null_mut(), 0, core::ptr::null_mut(), 0);
        if matches!(
            probe.status(),
            Some(Status::WrongType) | Some(Status::AccessDenied) | Some(Status::BadHandle)
        ) {
            return Err(svc::Refuse::Invalid);
        }
        // Both ends of one channel must never be served at once: neither would ever see PEER_CLOSED, the
        // connections could not be reclaimed, and a reply sent on one end would be read back as a request
        // on the other (an endless exchange).
        let info = sys::koids(ch);
        if info.status != 0 || (info.a2 != 0 && self.own.contains(&(info.a2 as u64))) {
            return Err(svc::Refuse::Invalid);
        }
        let koid = info.a1 as u64;
        // (ends the closed ones first if the account is full)
        self.admit(account)?;
        // (the room for the state of the connection when it ends, taken now: a close allocates nothing)
        if !self.room_for_closed_state() {
            return Err(svc::Refuse::NoMemory);
        }
        if self.closed.capacity() < self.closed.len() + self.conns.len() + 1 {
            let target = (self.closed.len() + self.conns.len() + 1).max(2 * self.closed.capacity());
            if self
                .closed
                .try_reserve_exact(target - self.closed.len())
                .is_err()
            {
                return Err(svc::Refuse::NoMemory);
            }
        }
        let key = self.conns.insert(
            &mut self.accounts,
            account,
            Slot {
                ch,
                koid,
                state,
                parked: false,
                held_answers: false,
            },
        )?;
        if sys::port_bind(self.port, ch, signals::READABLE | signals::PEER_CLOSED, key).status != 0
        {
            // (the state is dropped with the slot; the caller never got a key)
            self.conns.remove(&mut self.accounts, key);
            return Err(svc::Refuse::Invalid);
        }
        self.own.insert(koid);
        Ok(key)
    }

    /// End a connection: unwatch and close its channel, drop a held reply (and the handle it carried), and
    /// queue its state for `pop_closed`.
    pub fn close_conn(&mut self, key: u64) {
        if self.conns.take_watch(key) {
            self.unheld.cancel();
        }
        // (a reply sent before the close reaches the client before the end of the channel does)
        if self.keeps_reply_for(key) {
            self.flush();
        }
        if let Some(h) = self.conns.take_held(&mut self.accounts, key) {
            if let Some(handle) = h.handle {
                sys::handle_close(handle);
            }
        }
        let account = self.conns.account(key);
        if let Some(slot) = self.conns.remove(&mut self.accounts, key) {
            sys::port_unbind(self.port, key);
            sys::handle_close(slot.ch);
            self.own.remove(&slot.koid);
            // (room for it was reserved when the connection was admitted: a close allocates nothing)
            debug_assert!(self.closed.len() < self.closed.capacity());
            self.closed.push(slot.state);
            if let Some(a) = account {
                self.reap_account(a);
            }
        }
    }

    /// Close an account that has no connections and no sub-accounts left, and its parents that become
    /// idle too (an account is only "the connections descended from one root"; with none left it is gone).
    pub fn reap_account(&mut self, a: AccountId) {
        self.accounts.reap(a);
    }

    /// A protocol violation: counted against the connection's account, the connection ends, the service
    /// does not.
    pub fn violation(&mut self, key: u64) {
        if let Some(a) = self.conns.account(key) {
            self.accounts.note_violation(a);
        }
        self.close_conn(key);
    }

    /// Send a message that answers no request, `bytes` (and `handle`, which the runtime now owns), on a connection: a notice, or a request of the server's
    /// own (fsd's to memd). If the client has no room the message is held and the connection is not read again until it drains; if the account cannot hold it,
    /// the connection ends. A reply to a request, a call or a plain write, goes through [`Core::reply`].
    ///
    /// A message the kernel refuses for **quota or memory** is not held (no event says that room is back): its handle is closed, and the connection ends
    /// (there is no request to answer with the status).
    pub fn send(&mut self, key: u64, bytes: impl Into<ReplyBytes>, handle: Option<u64>) -> Sent {
        self.send_vec(key, bytes, handle, 0, false)
    }

    /// The reply to the request `req` (CALL4): `channel_reply` with the reply id the kernel gave it, which gives the reply straight to the call's record, never
    /// through the client's queue, so it never waits for room and is never held. A request with reply id 0 was written, not called (its client reads its
    /// reply from its queue): the reply is then written plainly and may be held.
    ///
    /// Inside a request `run` handles, the reply is kept back and written with `run`'s next wait (one call, `channel_reply_wait`), or before anything
    /// else the runtime writes, whichever comes first; the answer here is then `Sent`.
    /// - **CALLER_GONE** (the call ended: its client timed out, was interrupted, or went): the reply is dropped, its handles were closed by the kernel (a
    ///   grant comes back as PEER_CLOSED), it is counted ([`Core::callers_gone`]) and the answer is `Sent`: not an error.
    /// - **QUOTA or NO_MEMORY** (the kernel refused the reply: the call's job is at its queued-data limit, or the system's budget is spent): the reply is
    ///   dropped and its handle closed (a grant is undone), and the request is answered at once with a **header-only reply** that carries the refusal's
    ///   status, under the request's `txid` (the first four bytes of `bytes`), in the server's [`Frame`]. The connection stays usable, and the result is `Refused`
    ///   ([`Core::refusals_answered`] counts these), so that a server that did something on the strength of the reply being
    ///   delivered (devmgr's claim) can undo it. If that small write is refused too, the connection ends (`Closed`).
    /// - Any other refusal: the handle is closed and the connection ends, which the client sees as PEER_CLOSED.
    pub fn reply(&mut self, req: Req, bytes: impl Into<ReplyBytes>, handle: Option<u64>) -> Sent {
        self.send_vec(req.key, bytes, handle, req.rid, true)
    }

    /// How many requests were answered with a refusal's status because the kernel refused their reply for quota or memory ([`Core::reply`]).
    pub fn refusals_answered(&self) -> u64 {
        self.refusals
    }

    /// [`Core::reply`] of a copy of `bytes` made without an abort (a fixed-size reply a server builds on its stack): if the heap cannot hold the copy
    /// the connection ends (a reply of this size cannot be made smaller), the handle is closed, and the server lives.
    pub fn reply_copy(&mut self, req: Req, bytes: &[u8], handle: Option<u64>) -> Sent {
        match try_copy(bytes) {
            Some(v) => self.reply(req, v, handle),
            None => {
                if let Some(h) = handle {
                    sys::handle_close(h);
                }
                // (the call stays unanswered: its client sees the connection end)
                self.close_conn(req.key);
                Sent::Closed
            }
        }
    }

    /// How many replies this server made to calls that had ended (`CALLER_GONE`): a statistic, not an error.
    pub fn callers_gone(&self) -> u64 {
        self.caller_gone
    }

    fn send_vec(
        &mut self,
        key: u64,
        bytes: impl Into<ReplyBytes>,
        handle: Option<u64>,
        rid: u64,
        answers: bool,
    ) -> Sent {
        let bytes: ReplyBytes = bytes.into();
        let close_handle = |h: Option<u64>| {
            if let Some(h) = h {
                sys::handle_close(h);
            }
        };
        // (in the order sent)
        self.flush();
        let Some(slot) = self.conns.get(key) else {
            close_handle(handle);
            return Sent::Closed;
        };
        let p = Pending {
            key,
            ch: slot.ch,
            bytes,
            handle,
            rid,
            answers,
        };
        // (a held message keeps the order of a plain exchange; a call's reply is in no queue and has no order to keep)
        if self.defer && (rid != 0 || !self.conns.is_held(key)) {
            self.pending = Some(p);
            return Sent::Sent;
        }
        self.write(p)
    }

    /// Write the reply kept back, if there is one. A `tick` or a handler about to wait for something else calls it first: the client of that reply
    /// is not to wait for it too.
    pub fn flush(&mut self) {
        if let Some(p) = self.pending.take() {
            self.write(p);
        }
    }

    /// The channel write of a reply, and what its result means.
    fn write(&mut self, p: Pending) -> Sent {
        let hs = [p.handle.unwrap_or(0)];
        let n = usize::from(p.handle.is_some());
        let r = if p.rid != 0 {
            sys::channel_reply(p.ch, p.rid, p.bytes.as_ptr(), p.bytes.len(), hs.as_ptr(), n)
        } else {
            sys::channel_write(p.ch, p.bytes.as_ptr(), p.bytes.len(), hs.as_ptr(), n)
        };
        self.written(p, r.status())
    }

    /// The write of `p` answered `status`: sent, held for the client's room, answered with a refusal, or the connection ended.
    fn written(&mut self, p: Pending, status: Option<Status>) -> Sent {
        let close_handle = |h: Option<u64>| {
            if let Some(h) = h {
                sys::handle_close(h);
            }
        };
        if p.rid != 0 {
            return self.replied(p, status);
        }
        let Pending {
            key,
            ch,
            bytes,
            handle,
            rid: _,
            answers,
        } = p;
        match status {
            Some(Status::Ok) => Sent::Sent,
            // (no room in the client's queue: hold the message until its WRITABLE)
            Some(Status::ShouldWait) => {
                // (the held bytes are a copy the table owns: a heap that cannot make it holds nothing, and the connection ends as for a refused hold)
                let held = FVec::try_from_slice(&bytes)
                    .map_err(svc::Refuse::from)
                    .and_then(|b| {
                        self.conns
                            .hold(&mut self.accounts, key, b, handle, sys::clock_get())
                    });
                match held {
                    Ok(()) => {
                        if let Some(slot) = self.conns.get_mut(key) {
                            slot.held_answers = answers;
                        }
                        self.watch_held(key, ch)
                    }
                    Err(_) => {
                        // too much is already waiting on clients that do not read: this one goes
                        close_handle(handle);
                        self.close_conn(key);
                        Sent::Closed
                    }
                }
            }
            // (not held: no event says that quota or memory is back)
            Some(s @ (Status::NoMemory | Status::Quota)) => {
                close_handle(handle);
                self.refused(key, ch, 0, &bytes, s, answers)
            }
            _ => {
                // the client is gone or the write is hopeless
                close_handle(handle);
                self.close_conn(key);
                Sent::Closed
            }
        }
    }

    /// The kernel refused a reply for quota or memory (`why`): answer the request, if the message answered one, with a header-only reply that carries the status
    /// under its `txid`, and keep the connection; if there is no request (a notice), or the small answer is refused too, the connection ends. The reply's
    /// handle is closed by the caller.
    fn refused(
        &mut self,
        key: u64,
        ch: u64,
        rid: u64,
        bytes: &[u8],
        why: Status,
        answers: bool,
    ) -> Sent {
        if !answers {
            self.close_conn(key);
            return Sent::Closed;
        }
        // (every protocol's reply begins with the request's txid)
        let txid = bytes
            .get(..4)
            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let mut frame = [0u8; FRAME_MAX];
        let n = self.frame.encode(txid, why, &mut frame);
        let r = if rid != 0 {
            sys::channel_reply(ch, rid, frame.as_ptr(), n, core::ptr::null(), 0)
        } else {
            sys::channel_write(ch, frame.as_ptr(), n, core::ptr::null(), 0)
        };
        match r.status() {
            Some(Status::Ok) => {
                self.refusals += 1;
                Sent::Refused
            }
            Some(Status::CallerGone) if rid != 0 => {
                self.caller_gone += 1;
                Sent::Sent
            }
            _ => {
                self.close_conn(key);
                Sent::Closed
            }
        }
    }

    /// The `channel_reply` of `p` answered `status`: made, or its call had ended (counted; the kernel closed its handles), or refused for quota or memory
    /// (answered with a header-only reply), or refused otherwise (the connection ends).
    fn replied(&mut self, p: Pending, status: Option<Status>) -> Sent {
        match status {
            Some(Status::Ok) => Sent::Sent,
            Some(Status::CallerGone) => {
                self.caller_gone += 1;
                Sent::Sent
            }
            Some(s @ (Status::NoMemory | Status::Quota)) => {
                if let Some(h) = p.handle {
                    sys::handle_close(h);
                }
                self.refused(p.key, p.ch, p.rid, &p.bytes, s, p.answers)
            }
            _ => {
                if let Some(h) = p.handle {
                    sys::handle_close(h);
                }
                self.close_conn(p.key);
                Sent::Closed
            }
        }
    }

    /// Ask to hear when the reply held for `key` has been delivered (`pop_unheld`). The ask is a flag in the connection and the room for its
    /// answer is reserved here, so that the delivery, which may come when the heap is refusing, allocates nothing.
    pub fn notify_unheld(&mut self, key: u64) -> Unheld {
        if !self.conns.is_held(key) {
            return Unheld::NotHeld;
        }
        if self.conns.watching(key) {
            // (already asked: the earlier ask answers both)
            return Unheld::Watching;
        }
        // (a listener kept the room for its answer when it was made, `reserve_delivery_slot`: a connection that did not has none)
        if !self.unheld.ask() {
            return Unheld::NoRoom;
        }
        if !self.conns.watch_unheld(key) {
            self.unheld.cancel();
        }
        Unheld::Watching
    }

    /// Keep the room, before a listener is made, for the answers of its asks to hear a held refusal delivered (`notify_unheld`). `false`: the
    /// heap has none, and the listener is refused NO_MEMORY. With it an ask never lacks room for its answer.
    pub fn reserve_delivery_slot(&mut self) -> bool {
        self.unheld.reserve_slot()
    }

    /// A listener that reserved is gone.
    pub fn release_delivery_slot(&mut self) {
        self.unheld.release_slot();
    }

    /// Is a reply held for `key` (for a client with no room)?
    pub fn is_held(&self, key: u64) -> bool {
        self.conns.is_held(key)
    }

    /// Has a held reply that was asked about been delivered, and not yet taken (`take_unheld`)? Work for the next pass.
    pub fn has_unheld(&self) -> bool {
        self.unheld.has_done()
    }

    /// Is there room in the heap for what admitting one more connection allocates (what `try_add_conn` asks)?
    pub fn room_for_conn(&mut self) -> bool {
        self.room_for_closed_state() && self.conns.reserve_one().is_ok()
    }

    /// Is there room for the vector of ended connections' states to hold one more (it grows by doubling, and the room is asked before it does)?
    /// What `try_add_conn` asks first, so that the probe of `room_for_conn` and the admission cannot differ.
    #[allow(deprecated)] // (rt's own vector: FA5)
    fn room_for_closed_state(&self) -> bool {
        let want = self.closed.len() + self.conns.len() + 1;
        if self.closed.capacity() >= want {
            return true;
        }
        let target = want.max(2 * self.closed.capacity());
        target
            .checked_mul(core::mem::size_of::<C>())
            .is_some_and(|bytes| HeapRoom.room(bytes))
    }

    /// A connection whose held reply was delivered and that asked (`notify_unheld`), one at a time; one that ended is not among them. When
    /// none is left and none is watched, the room reserved for them goes back.
    pub fn pop_unheld(&mut self) -> Option<u64> {
        self.unheld.pop()
    }

    /// A reply to `key` is kept back.
    fn keeps_reply_for(&self, key: u64) -> bool {
        self.pending.as_ref().is_some_and(|p| p.key == key)
    }

    /// Has the client of `key` sent more, or left? (A read into no room: it takes nothing but an empty message, which is no request and ends the
    /// connection as a violation.)
    fn more_queued(&mut self, key: u64) -> bool {
        let Some(slot) = self.conns.get(key) else {
            return false;
        };
        let r = sys::channel_read(slot.ch, core::ptr::null_mut(), 0, core::ptr::null_mut(), 0);
        match r.status() {
            Some(Status::ShouldWait) => false,
            Some(Status::Ok) => {
                self.violation(key);
                false
            }
            _ => true,
        }
    }

    /// Send a datagram without holding it: if the client has no room (or no memory) the message is **dropped** and
    /// `Sent::Held` says so (nothing is kept). A server that must not wait for a slow client (the network stack's
    /// endpoints, NET-SPEC 7.3) uses this instead of `send`. A client that is gone ends the connection.
    pub fn send_datagram(&mut self, key: u64, bytes: &[u8]) -> Sent {
        self.flush();
        let Some(slot) = self.conns.get(key) else {
            return Sent::Closed;
        };
        let r = sys::channel_write(slot.ch, bytes.as_ptr(), bytes.len(), core::ptr::null(), 0);
        match r.status() {
            Some(Status::Ok) => Sent::Sent,
            Some(Status::ShouldWait) | Some(Status::NoMemory) | Some(Status::Quota) => Sent::Held,
            _ => {
                self.close_conn(key);
                Sent::Closed
            }
        }
    }

    /// Send one reply that carries several handles (a device claim), as [`Core::reply`] (the client's call is answered by its reply id, a client that writes and
    /// reads gets a plain write). It is written at once and is never held: if the call has ended its handles went with the kernel's close, and if the
    /// client has no room or is gone, the handles are closed and the connection ends (a claim reply is only ever the answer to a request just read). A reply the kernel
    /// refuses for quota or memory is answered as [`Core::reply`] answers it.
    pub fn reply_handles(
        &mut self,
        req: Req,
        bytes: impl Into<ReplyBytes>,
        handles: Vec<u64>,
    ) -> Sent {
        let bytes: ReplyBytes = bytes.into();
        self.flush();
        let Req { key, rid } = req;
        let Some(slot) = self.conns.get(key) else {
            for h in handles {
                sys::handle_close(h);
            }
            return Sent::Closed;
        };
        let (ch, b, hs) = (slot.ch, bytes.as_ptr(), handles.as_ptr());
        let r = if rid != 0 {
            sys::channel_reply(ch, rid, b, bytes.len(), hs, handles.len())
        } else {
            sys::channel_write(ch, b, bytes.len(), hs, handles.len())
        };
        match r.status() {
            Some(Status::Ok) => return Sent::Sent,
            // (the kernel closed the handles with the reply it did not make)
            Some(Status::CallerGone) if rid != 0 => {
                self.caller_gone += 1;
                return Sent::Sent;
            }
            // (refused for quota or memory: the grant is undone and the request is answered with the status, as [`Core::reply`] does)
            Some(s @ (Status::NoMemory | Status::Quota)) => {
                for h in handles {
                    sys::handle_close(h);
                }
                return self.refused(key, ch, rid, &bytes, s, true);
            }
            _ => {}
        }
        for h in handles {
            sys::handle_close(h);
        }
        self.close_conn(key);
        Sent::Closed
    }

    /// Wait for the room a held message needs: the connection is bound for the client's WRITABLE (and for the client leaving). A port that cannot take the
    /// binding leaves no way to hear of the room, so the message is not held: a reply is answered with NO_MEMORY (the heap or the port's budget has no room
    /// for the binding) and a notice ends the connection.
    fn watch_held(&mut self, key: u64, ch: u64) -> Sent {
        if self.bind(key, ch, Watch::Room) {
            return Sent::Held;
        }
        let answers = self.conns.get(key).is_some_and(|s| s.held_answers);
        match self.conns.take_held(&mut self.accounts, key) {
            Some(h) => {
                if let Some(handle) = h.handle {
                    sys::handle_close(handle);
                }
                let r = self.refused(key, ch, 0, &h.bytes, Status::NoMemory, answers);
                if r == Sent::Refused {
                    // (the request is answered and the binding the failed bind removed is made again: the connection is read)
                    return self.served_again(key, ch, r);
                }
                r
            }
            None => {
                self.close_conn(key);
                Sent::Closed
            }
        }
    }

    /// A held message was answered with a refusal instead of being delivered: whoever asked to hear of its delivery hears it now, and the connection is bound for
    /// requests again (`r` is what the answer was; a connection the port cannot watch ends).
    fn served_again(&mut self, key: u64, ch: u64, r: Sent) -> Sent {
        if self.conns.take_watch(key) {
            // (room was reserved when the ask was made: this allocates nothing)
            self.unheld.delivered(key);
        }
        if self.bind(key, ch, Watch::Requests) {
            r
        } else {
            self.close_conn(key);
            Sent::Closed
        }
    }

    /// The client's queue has room (its WRITABLE): send the held message again. One held longer than the timeout, or whose client is gone, ends the
    /// connection; one the kernel now refuses for quota or memory is not held again but answered (see [`Core::refused`]).
    fn retry_held(&mut self, key: u64) {
        let Some(slot) = self.conns.get(key) else {
            return;
        };
        let (ch, answers) = (slot.ch, slot.held_answers);
        let Some(h) = self.conns.take_held(&mut self.accounts, key) else {
            return;
        };
        let hs = [h.handle.unwrap_or(0)];
        let n = usize::from(h.handle.is_some());
        let r = sys::channel_write(ch, h.bytes.as_ptr(), h.bytes.len(), hs.as_ptr(), n);
        match r.status() {
            Some(Status::Ok) => {
                if self.conns.take_watch(key) {
                    // (room was reserved when the ask was made: this allocates nothing)
                    self.unheld.delivered(key);
                }
                if !self.bind(key, ch, Watch::Requests) {
                    // (a connection the port cannot watch cannot be served)
                    self.close_conn(key);
                }
            }
            Some(Status::ShouldWait)
                if sys::clock_get().saturating_sub(h.since) < self.hold_timeout =>
            {
                // still no room: keep it, with its first `since`
                if self.conns.rehold(&mut self.accounts, key, h).is_err() {
                    self.close_conn(key);
                } else {
                    self.watch_held(key, ch);
                }
            }
            Some(s @ (Status::NoMemory | Status::Quota)) => {
                if let Some(handle) = h.handle {
                    sys::handle_close(handle);
                }
                let r = self.refused(key, ch, 0, &h.bytes, s, answers);
                if r == Sent::Refused {
                    // (the request is answered: the connection is read again)
                    self.served_again(key, ch, r);
                }
            }
            _ => {
                // too late, or the client is gone
                if let Some(handle) = h.handle {
                    sys::handle_close(handle);
                }
                self.close_conn(key);
            }
        }
    }

    /// A reply was held for room: its client's WRITABLE came up.
    pub fn room_for(&mut self, key: u64) {
        if self.conns.is_held(key) {
            self.retry_held(key);
        }
    }

    /// End the connections whose reply has been held longer than the timeout (the client never reads).
    pub fn expire_held(&mut self) {
        let now = sys::clock_get();
        // (the oldest first, one at a time: no list of them is made, so ending them allocates nothing)
        while let Some(k) = self.conns.first_expired(now, self.hold_timeout) {
            if let Some(h) = self.conns.take_held(&mut self.accounts, k) {
                if let Some(handle) = h.handle {
                    sys::handle_close(handle);
                }
            }
            self.close_conn(k);
        }
    }

    /// When the loop must wake for held replies: the soonest timeout of a hold. (A reply held for room has no timer but its timeout: it waits on WRITABLE.)
    pub fn next_hold_deadline(&self) -> Option<u64> {
        self.conns.next_expiry(self.hold_timeout)
    }

    /// Read one message from a connection. A message that breaks the protocol ends the connection (a
    /// violation); a held connection is not read.
    pub fn read(&mut self, key: u64) -> Read {
        let Some(slot) = self.conns.get(key) else {
            return Read::Ended;
        };
        if self.conns.is_held(key) {
            return Read::Nothing;
        }
        let ch = slot.ch;
        let mut hs = [0u64; svc_max_handles()];
        let r = sys::channel_read(
            ch,
            self.rx.as_mut_ptr(),
            self.rx.len(),
            hs.as_mut_ptr(),
            self.max_handles.min(hs.len()),
        );
        match r.status() {
            Some(Status::Ok) => {}
            Some(Status::ShouldWait) => return Read::Nothing,
            // PEER_CLOSED ends the connection quietly; BUFFER_TOO_SMALL (a message with more handles than
            // any request may carry, or too many bytes) is a protocol violation, as is any other error
            Some(Status::PeerClosed) => {
                self.close_conn(key);
                return Read::Ended;
            }
            _ => {
                self.violation(key);
                return Read::Ended;
            }
        }
        let (nb, nh) = (r.a1, r.a2);
        // (built without an abort: a heap that cannot hold the message or its handles ends this connection, and the server lives)
        let mut handles: Vec<u64> = Vec::new();
        let mut msg = Vec::new();
        if handles.try_reserve_exact(nh).is_err() {
            for &h in &hs[..nh] {
                sys::handle_close(h);
            }
            self.close_conn(key);
            return Read::Ended;
        }
        handles.extend_from_slice(&hs[..nh]);
        if msg.try_reserve_exact(nb).is_err() {
            for &h in &handles {
                sys::handle_close(h);
            }
            self.close_conn(key);
            return Read::Ended;
        }
        msg.extend_from_slice(&self.rx[..nb]);
        // (a request of a `channel_call` came with the kernel's reply id, `a3`: the token its reply is made with)
        Read::Msg(msg, handles, r.a3 as u64)
    }
}

/// The most handles one request may carry through the runtime (a message channel's own maximum).
const fn svc_max_handles() -> usize {
    crate::abi::limits::MAX_MSG_HANDLES
}

/// The reply of a server that reads and writes its channels itself (no [`Core`]): `channel_reply` to the call `rid` (`a3` of the `channel_read` that took the
/// request) when the request came in a `channel_call`, and a plain `channel_write` when it did not (`rid` 0: its client writes and reads). CALLER_GONE (the
/// call ended) is the caller's business, not an error: the handles went with the kernel's close.
pub fn answer(ch: u64, rid: u64, bytes: &[u8], handles: &[u64]) -> crate::Ret {
    if rid != 0 {
        sys::channel_reply(
            ch,
            rid,
            bytes.as_ptr(),
            bytes.len(),
            handles.as_ptr(),
            handles.len(),
        )
    } else {
        sys::channel_write(
            ch,
            bytes.as_ptr(),
            bytes.len(),
            handles.as_ptr(),
            handles.len(),
        )
    }
}

/// A copy that reports running out of memory instead of aborting the server.
pub fn try_copy(src: &[u8]) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(src.len()).ok()?;
    v.extend_from_slice(src);
    Some(v)
}

/// Hand one request to the server (the loop's, or a server outside it that keeps its own `Core`).
pub fn dispatch<S: Service>(service: &mut S, req: Req, msg: Vec<u8>, handles: &[u64]) {
    service.request(req, &msg, handles);
}

/// Requests handled per wake-up of one connection (the port rotates, so none starves).
pub const BATCH: usize = 4;

/// The most packets one wait takes.
const PACKETS: usize = 16;

/// The loop: wait on the port, read and dispatch requests, send held replies when their client has room (WRITABLE), hand back ended connections.
/// The reply to a batch's last packet goes with the next wait, in one call (`channel_reply_wait`). Returns 0 when every connection is gone (the root
/// one included), 8 if the port itself fails.
pub fn run<S: Service>(service: &mut S) -> i32 {
    let mut packets = [PortPacket::default(); PACKETS];
    loop {
        let held = service.core().next_hold_deadline().unwrap_or(u64::MAX);
        let deadline = held.min(service.next_deadline().unwrap_or(u64::MAX));
        let port = service.core().port;
        let Some((status, n)) = service.core().wait(port, &mut packets, deadline) else {
            return 8;
        };
        match status {
            Some(Status::Ok) => {
                for (i, p) in packets.iter().take(n).enumerate() {
                    // (only the last packet's last reply goes with the wait: no client waits through another's request)
                    if i > 0 {
                        service.core().flush();
                    }
                    event(service, p.key, p.observed);
                    if service.core().exit.is_some() {
                        break;
                    }
                }
            }
            Some(Status::TimedOut) => {}
            _ => return 8,
        }
        service.tick();
        service.core().expire_held();
        while let Some(c) = service.core().pop_closed() {
            // (`closed` may wait: for a driver's process to end, say)
            service.core().flush();
            service.closed(c);
        }
        if let Some(code) = service.core().exit {
            service.core().flush();
            return code;
        }
        if service.core().is_empty() {
            return 0;
        }
    }
}

/// One packet of the port.
fn event<S: Service>(service: &mut S, key: u64, observed: u32) {
    if service.core().backends.contains(&key) {
        service.backend(key);
    } else if service.core().is_parked(key) {
        // (a packet taken in the same wait as the one whose handling parked the connection)
    } else if !service.core().has_conn(key) {
        service.other_event(key, observed);
    } else if service.core().conns.is_held(key) {
        // a reply is held: the connection waits for the client's room (WRITABLE) or for the client to leave
        if observed & signals::PEER_CLOSED != 0 {
            service.core().close_conn(key);
        } else if observed & signals::WRITABLE != 0 {
            service.core().room_for(key);
        }
    } else if observed & signals::READABLE != 0 {
        for _ in 0..BATCH {
            // (the reply kept back stays so unless its client has sent more; if it has, the reply is written first, and if it could only be
            // held, the read below says there is nothing)
            if service.core().keeps_reply_for(key) {
                if !service.core().more_queued(key) {
                    break;
                }
                service.core().flush();
            }
            match service.core().read(key) {
                Read::Msg(msg, handles, rid) => {
                    service.core().defer = true;
                    dispatch(service, Req { key, rid }, msg, &handles);
                    service.core().defer = false;
                }
                Read::Nothing | Read::Ended => break,
            }
            if service.core().exit.is_some() || service.core().is_parked(key) {
                break;
            }
        }
    } else if observed & signals::PEER_CLOSED != 0 {
        service.core().close_conn(key);
    }
}
