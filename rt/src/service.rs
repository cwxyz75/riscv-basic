//! The service runtime (slice R, R-SPEC.md, OD84): what every server used to hand-roll. A **port**, a table
//! of **connections** (each a channel end bound to the port), **accounts** (who may use how much of the
//! server), the **one backpressure policy** (a reply the client has no room for is held, polled on a timer,
//! charged to the connection's account and ended after a timeout) and the **one violation policy** (a
//! malformed frame closes that connection and counts against its account; it never ends the service).
//!
//! The pure parts (accounts, the connection table, held replies) are the `svc` crate, tested on the host;
//! this module wraps them around the syscalls. A server owns a [`Core`] next to its own state and implements
//! [`Service`]; [`run`] is the loop.

use crate::abi::signals;
use crate::abi::status::Status;
use crate::sys;
use crate::PortPacket;
extern crate alloc;

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use svc::{AccountId, Accounts, Begin, ConnTable, CookieBegin, Limits, Room};

/// How often (ticks) a held reply that the kernel refused for **quota or memory** (not for room) is tried again. No signal says that a job's quota or the
/// system's memory has room again, so these are the only held replies on a timer; a reply held for room waits on the client's WRITABLE (OF3).
pub const REFUSED_RETRY_TICKS: u64 = 10;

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

/// What the loop calls on a server.
pub trait Service {
    /// Per-connection state (what the server needs to know about who it is talking to).
    type Conn;
    /// The runtime the server owns (the server keeps its `Core` next to its own state).
    fn core(&mut self) -> &mut Core<Self::Conn>;
    /// One request arrived on connection `key`, with the handles that came with it (the callee owns them:
    /// it must close or keep each). Replies go out through `core().send`.
    fn request(&mut self, key: u64, msg: &[u8], handles: &[u64]);
    /// A connection ended (its state is handed back so the server can release what it held).
    fn closed(&mut self, conn: Self::Conn);
    /// An event on something that is not a connection (a key the server bound itself on the port, for example
    /// a listener it watches). Keys the runtime hands out count up from 1; use keys with the top bit set.
    fn other_event(&mut self, _key: u64, _observed: u32) {}
    /// A back-end channel watched with [`Core::watch_backend`] has something to take: a reply, or its end. The server takes what
    /// its `pipeline::Backend` has until there is nothing, answers the connections that waited (`send`, then [`Core::resume`]),
    /// and unwatches a back end that has died (its channel would be reported for ever).
    fn backend(&mut self, _key: u64) {}

    /// The request key of `msg`, a request that arrived on connection `key`: the id the server remembers its outcome by (the
    /// transaction id) and whether it is a retry (OD189, `proto::retry`). A server returns `proto::<protocol>::request_key(msg)`
    /// for the requests of a protocol with replies (and `None` for a message that is not one: a datagram on an endpoint channel,
    /// say). The loop then keeps the outcome of every request whose key says `track`, answers a retry from it without calling
    /// [`Service::request`] again, and clears the retry mark before `request` sees a message.
    fn request_key(&mut self, _key: u64, _msg: &[u8]) -> Option<proto::retry::Key> {
        None
    }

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
    /// The held reply was refused for quota or memory (see `Core::refused_head`): the connection is in the list of those, linked through the
    /// slots themselves (no allocation, and the retry walks only them).
    refused: bool,
    refused_prev: Option<u64>,
    refused_next: Option<u64>,
}

/// How a read from a connection ended.
pub enum Read {
    /// A message and the handles that came with it.
    Msg(Vec<u8>, Vec<u64>),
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
    /// Connections whose held reply the kernel refused for quota or memory (`Sent`'s `Quota`/`NoMemory`/`Retry`): WRITABLE is up for them (it is about the
    /// client's queue only), so they are not bound for it; `retry_refused` tries them on a timer.
    refused_head: Option<u64>,
    refused_tail: Option<u64>,
    refused_len: usize,
    /// The tick at which `retry_refused` next tries them (set when the first one is refused, and after each try).
    next_retry: u64,
    /// The reply `run` keeps back to send with its next wait (`channel_reply_wait`, IPF1): the last one a request produced.
    pending: Option<Pending>,
    /// Set by `run` around a request: `send` keeps its reply in `pending`.
    defer: bool,
    /// The port keys of the back-end channels (`watch_backend`).
    backends: BTreeSet<u64>,
    /// Connections whose held reply the server wants to hear of when it is delivered (`notify_unheld`), and those delivered since (`take_unheld`).
    unheld: svc::DeliveryWatch,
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

/// A reply not yet written: the connection, its channel, the bytes and the handle that goes with them.
struct Pending {
    key: u64,
    ch: u64,
    bytes: Vec<u8>,
    handle: Option<u64>,
}

/// What a connection is bound for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Watch {
    /// Requests (READABLE) and the client leaving.
    Requests,
    /// A reply is held for room in the client's queue: WRITABLE (room for a maximum-size message) and the client leaving.
    Room,
    /// A reply is held and the kernel refused it for quota or memory: only the client leaving; the retry is on the timer.
    Leaving,
}

impl<C> Core<C> {
    /// What one connection of state `C` keeps in the server's heap, as a share (a node of an ordered map is at least 5/11 full, and the nodes
    /// above add a fifth: the whole node a lone entry may need, [`svc::conn_bytes`], over five and a fifth) and the room for its state when
    /// it ends. A server that makes the client pay for what its connections cost (netd charges it to the account, in bytes) adds this to the
    /// state's own cost.
    pub const fn conn_share_bytes() -> usize {
        svc::conn_bytes::<Slot<C>>() * 6 / 25 + core::mem::size_of::<C>()
    }

    /// A runtime on `port`: `pool` is the server's total (the root account's limits), `max_msg` the largest
    /// request in bytes, `max_handles` the most handles one request may carry (a message with more is a
    /// protocol violation), `hold_timeout` how long (ticks) a reply may be held before its connection ends.
    pub fn new(
        port: u64,
        pool: Limits,
        max_msg: usize,
        max_handles: usize,
        hold_timeout: u64,
    ) -> Core<C> {
        Core {
            port,
            accounts: Accounts::new(pool),
            conns: ConnTable::new(),
            own: BTreeSet::new(),
            rx: alloc::vec![0u8; max_msg],
            max_handles,
            hold_timeout,
            closed: Vec::new(),
            exit: None,
            refused_head: None,
            refused_tail: None,
            refused_len: 0,
            next_retry: 0,
            pending: None,
            defer: false,
            backends: BTreeSet::new(),
            unheld: svc::DeliveryWatch::new(),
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
        sys::port_rearm(self.port, key).status == 0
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

    /// A request that needs an id has arrived on connection `key` (OD189): what to do with it (see `svc::IdTable`). The caller
    /// is [`dispatch`], or a server outside the loop that keeps its own `Core`.
    pub fn begin_request(&mut self, key: u64, k: &proto::retry::Key) -> Begin {
        self.conns
            .begin_request(&mut self.accounts, &mut HeapRoom, key, k.id, k.fp, k.retry)
            .unwrap_or(Begin::InFlight)
    }

    /// A `Connect` or `Accept` with `cookie` has arrived on connection `key` (OD207; see `svc::CookieTable`).
    pub fn begin_cookie(&mut self, key: u64, cookie: u32) -> CookieBegin {
        self.conns
            .begin_cookie(&mut self.accounts, key, cookie)
            .unwrap_or(CookieBegin::InFlight)
    }

    /// Remember the notice that answers `cookie` on `key`, and send it there.
    pub fn send_cookie_notice(&mut self, key: u64, cookie: u32, notice: Vec<u8>) -> Sent {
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

    /// The outcomes the connection remembers and what they cost its account.
    pub fn ids_held(&self, key: u64) -> Option<(usize, u32)> {
        self.conns.ids_held(key)
    }

    /// Remember the reply about to be sent on `key` if its transaction id names a request being served that needs an id. `false`:
    /// the account cannot hold the outcome (not even after forgetting the connection's older ones), so the connection has been
    /// ended, as for a reply it cannot hold.
    fn note_reply(&mut self, key: u64, bytes: &[u8]) -> bool {
        let Some(id) = bytes
            .get(..4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        else {
            return true;
        };
        if self
            .conns
            .record_outcome(&mut self.accounts, key, id, bytes)
            .is_err()
        {
            self.close_conn(key);
            return false;
        }
        true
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
        let r = sys::channel_reply_wait(p.ch, &p.bytes, &hs[..n], port, packets, deadline);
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
        self.accounts.open(&mut HeapRoom, parent, limits)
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
        if !svc::ask_conn::<Slot<C>>(&mut HeapRoom, self.conns.len()) {
            return Err(svc::Refuse::NoMemory);
        }
        Ok(())
    }

    /// End the connections of `top` and the accounts below it whose peer is closed and that have nothing left to read. Only that
    /// subtree is walked (`ConnTable::keys_within`): the cost is the full account's own state, never every connection of the server.
    fn reap_closed(&mut self, top: AccountId) {
        for key in self.conns.keys_within(&self.accounts, top) {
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
            Watch::Leaving => signals::PEER_CLOSED,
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
            &mut HeapRoom,
            account,
            Slot {
                ch,
                koid,
                state,
                parked: false,
                refused: false,
                refused_prev: None,
                refused_next: None,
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
        self.refused_remove(key);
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
    pub fn reap_account(&mut self, mut a: AccountId) {
        while a != svc::ROOT {
            let parent = self.accounts.parent(a);
            if self.accounts.close(a).is_err() {
                break;
            }
            match parent {
                Some(p) => a = p,
                None => break,
            }
        }
    }

    /// A protocol violation: counted against the connection's account, the connection ends, the service
    /// does not.
    pub fn violation(&mut self, key: u64) {
        if let Some(a) = self.conns.account(key) {
            self.accounts.note_violation(a);
        }
        self.close_conn(key);
    }

    /// Send `bytes` (and `handle`, which the runtime now owns) on a connection. If the client has no room
    /// the reply is held and the connection is not read again until it drains; if the account cannot hold
    /// it, the connection ends.
    ///
    /// Inside a request `run` handles, the reply is kept back and written with `run`'s next wait (one call, `channel_reply_wait`), or before
    /// anything else the runtime writes, whichever comes first; the answer here is then `Sent`, and a write that fails later is handled as this one
    /// would have been (held, or the connection ended).
    pub fn send(&mut self, key: u64, bytes: Vec<u8>, handle: Option<u64>) -> Sent {
        self.send_vec(key, bytes, handle)
    }

    /// [`Core::send`] of a copy of `bytes` made without an abort (a fixed-size reply a server builds on its stack): if the heap cannot hold the copy
    /// the connection ends (a reply of this size cannot be made smaller), the handle is closed, and the server lives.
    pub fn send_copy(&mut self, key: u64, bytes: &[u8], handle: Option<u64>) -> Sent {
        match try_copy(bytes) {
            Some(v) => self.send_vec(key, v, handle),
            None => {
                if let Some(h) = handle {
                    sys::handle_close(h);
                }
                self.close_conn(key);
                Sent::Closed
            }
        }
    }

    fn send_vec(&mut self, key: u64, bytes: Vec<u8>, handle: Option<u64>) -> Sent {
        let close_handle = |h: Option<u64>| {
            if let Some(h) = h {
                sys::handle_close(h);
            }
        };
        // (in the order sent)
        self.flush();
        if self.conns.get(key).is_none() || !self.note_reply(key, &bytes) {
            close_handle(handle);
            return Sent::Closed;
        }
        let Some(slot) = self.conns.get(key) else {
            close_handle(handle);
            return Sent::Closed;
        };
        let p = Pending {
            key,
            ch: slot.ch,
            bytes,
            handle,
        };
        if self.defer && !self.conns.is_held(key) {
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
        let r = sys::channel_write(p.ch, p.bytes.as_ptr(), p.bytes.len(), hs.as_ptr(), n);
        self.written(p, r.status())
    }

    /// The write of `p` answered `status`: sent, held for the client's room, or the connection ended.
    fn written(&mut self, p: Pending, status: Option<Status>) -> Sent {
        let close_handle = |h: Option<u64>| {
            if let Some(h) = h {
                sys::handle_close(h);
            }
        };
        let Pending {
            key,
            ch,
            bytes,
            handle,
        } = p;
        match status {
            Some(Status::Ok) => Sent::Sent,
            Some(Status::ShouldWait)
            | Some(Status::Retry)
            | Some(Status::NoMemory)
            | Some(Status::Quota) => {
                match self.conns.hold(
                    &mut self.accounts,
                    &mut HeapRoom,
                    key,
                    bytes,
                    handle,
                    sys::clock_get(),
                ) {
                    Ok(()) => {
                        self.watch_held(key, ch, status);
                        Sent::Held
                    }
                    Err(_) => {
                        // too much is already waiting on clients that do not read: this one goes
                        close_handle(handle);
                        self.close_conn(key);
                        Sent::Closed
                    }
                }
            }
            _ => {
                // the client is gone or the write is hopeless
                close_handle(handle);
                self.close_conn(key);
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
    pub fn room_for_conn(&self) -> bool {
        self.room_for_closed_state() && svc::ask_conn::<Slot<C>>(&mut HeapRoom, self.conns.len())
    }

    /// Is there room for the vector of ended connections' states to hold one more (it grows by doubling, and the room is asked before it does)?
    /// What `try_add_conn` asks first, so that the probe of `room_for_conn` and the admission cannot differ.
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
            Some(Status::ShouldWait)
            | Some(Status::Retry)
            | Some(Status::NoMemory)
            | Some(Status::Quota) => Sent::Held,
            _ => {
                self.close_conn(key);
                Sent::Closed
            }
        }
    }

    /// Send one reply that carries several handles (a device claim). No hold: if the client has no room or is gone, the
    /// handles are closed and the connection ends (a claim reply is only ever the answer to a request just read).
    pub fn send_handles(&mut self, key: u64, bytes: Vec<u8>, handles: Vec<u64>) -> Sent {
        self.flush();
        if self.conns.get(key).is_none() || !self.note_reply(key, &bytes) {
            for h in handles {
                sys::handle_close(h);
            }
            return Sent::Closed;
        }
        let Some(slot) = self.conns.get(key) else {
            return Sent::Closed;
        };
        let r = sys::channel_write(
            slot.ch,
            bytes.as_ptr(),
            bytes.len(),
            handles.as_ptr(),
            handles.len(),
        );
        if r.status() == Some(Status::Ok) {
            return Sent::Sent;
        }
        for h in handles {
            sys::handle_close(h);
        }
        self.close_conn(key);
        Sent::Closed
    }

    /// Bind a connection whose reply the kernel just refused with `why`: for room, wait on WRITABLE; for quota or memory (WRITABLE is up for those), the timer.
    fn watch_held(&mut self, key: u64, ch: u64, why: Option<Status>) {
        if why == Some(Status::ShouldWait) && self.bind(key, ch, Watch::Room) {
            self.refused_remove(key);
        } else {
            // (quota or memory, or the port could not take the binding: the timer, and the hold timeout ends it if the client never reads)
            if self.refused_head.is_none() {
                self.next_retry = sys::clock_get().saturating_add(REFUSED_RETRY_TICKS);
            }
            self.refused_add(key);
            self.bind(key, ch, Watch::Leaving);
        }
    }

    /// The client's queue has room (its WRITABLE), or the timer for a reply refused for quota or memory: send the held reply again. A reply held longer than the
    /// timeout, or one whose client is gone, ends the connection.
    fn retry_held(&mut self, key: u64) {
        let Some(slot) = self.conns.get(key) else {
            return;
        };
        let ch = slot.ch;
        let Some(h) = self.conns.take_held(&mut self.accounts, key) else {
            return;
        };
        let hs = [h.handle.unwrap_or(0)];
        let n = usize::from(h.handle.is_some());
        let r = sys::channel_write(ch, h.bytes.as_ptr(), h.bytes.len(), hs.as_ptr(), n);
        match r.status() {
            Some(Status::Ok) => {
                self.refused_remove(key);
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
            | Some(Status::Retry)
            | Some(Status::NoMemory)
            | Some(Status::Quota)
                if sys::clock_get().saturating_sub(h.since) < self.hold_timeout =>
            {
                // still no room (or quota): keep it, with its first `since`
                if self
                    .conns
                    .rehold(&mut self.accounts, &mut HeapRoom, key, h)
                    .is_err()
                {
                    self.close_conn(key);
                } else {
                    self.watch_held(key, ch, r.status());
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

    /// Try again every reply the kernel refused for quota or memory (the timer: no signal says that those have room).
    pub fn retry_refused(&mut self) {
        let now = sys::clock_get();
        if self.refused_head.is_none() || now < self.next_retry {
            return;
        }
        self.next_retry = now.saturating_add(REFUSED_RETRY_TICKS);
        // (the list is walked in place, and at most as many steps as it had: a retry that ends a connection may take others with it, then the
        // walk goes on from the head, and a reply that is still refused stays where it is)
        let mut budget = self.refused_len;
        let mut cur = self.refused_head;
        while let Some(k) = cur {
            if budget == 0 {
                break;
            }
            budget -= 1;
            let next = self.conns.get(k).and_then(|s| s.refused_next);
            self.retry_held(k);
            cur = match next {
                Some(n) if self.conns.get(n).is_some_and(|s| s.refused) => Some(n),
                // (cannot happen: a retry changes only its own connection; start again from the oldest if it ever does)
                Some(_) => self.refused_head,
                None => None,
            };
        }
    }

    /// Put a connection in the list of refused replies, at the tail (the oldest refusal is retried first; nothing if it is there already).
    /// No allocation.
    fn refused_add(&mut self, key: u64) {
        let tail = self.refused_tail;
        match self.conns.get_mut(key) {
            Some(slot) if !slot.refused => {
                slot.refused = true;
                slot.refused_prev = tail;
                slot.refused_next = None;
            }
            _ => return,
        }
        match tail {
            Some(t) => {
                if let Some(s) = self.conns.get_mut(t) {
                    s.refused_next = Some(key);
                }
            }
            None => self.refused_head = Some(key),
        }
        self.refused_tail = Some(key);
        self.refused_len += 1;
    }

    fn refused_remove(&mut self, key: u64) {
        let (prev, next) = match self.conns.get_mut(key) {
            Some(slot) if slot.refused => {
                slot.refused = false;
                (slot.refused_prev.take(), slot.refused_next.take())
            }
            _ => return,
        };
        match prev {
            Some(p) => {
                if let Some(s) = self.conns.get_mut(p) {
                    s.refused_next = next;
                }
            }
            None => self.refused_head = next,
        }
        match next {
            Some(n) => {
                if let Some(s) = self.conns.get_mut(n) {
                    s.refused_prev = prev;
                }
            }
            None => self.refused_tail = prev,
        }
        self.refused_len -= 1;
    }

    /// End the connections whose reply has been held longer than the timeout (the client never reads).
    pub fn expire_held(&mut self) {
        let now = sys::clock_get();
        for k in self.conns.expired(now, self.hold_timeout) {
            if let Some(h) = self.conns.take_held(&mut self.accounts, k) {
                if let Some(handle) = h.handle {
                    sys::handle_close(handle);
                }
            }
            self.close_conn(k);
        }
    }

    /// When the loop must wake for held replies: the soonest timeout of a hold, and the retry timer while a reply refused for quota or memory is waiting.
    /// (A reply held for room has no timer but its timeout: it waits on WRITABLE.)
    pub fn next_hold_deadline(&self) -> Option<u64> {
        let expiry = self.conns.next_expiry(self.hold_timeout);
        let retry = if self.refused_head.is_none() {
            None
        } else {
            Some(self.next_retry)
        };
        match (expiry, retry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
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
        // (RETRY, AC6: nothing was taken, a page of the buffer a pager owed has come: read again now, a few times, then as if nothing were there; the
        // message stays queued and the channel readable)
        let mut tries = 0;
        let r = loop {
            let r = sys::channel_read(
                ch,
                self.rx.as_mut_ptr(),
                self.rx.len(),
                hs.as_mut_ptr(),
                self.max_handles.min(hs.len()),
            );
            if r.status() == Some(Status::Retry) && tries < 8 {
                tries += 1;
                continue;
            }
            break r;
        };
        match r.status() {
            Some(Status::Ok) => {}
            Some(Status::ShouldWait) | Some(Status::Retry) => return Read::Nothing,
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
        Read::Msg(msg, handles)
    }
}

/// The most handles one request may carry through the runtime (a message channel's own maximum).
const fn svc_max_handles() -> usize {
    crate::abi::limits::MAX_MSG_HANDLES
}

/// A copy that reports running out of memory instead of aborting the server.
pub fn try_copy(src: &[u8]) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(src.len()).ok()?;
    v.extend_from_slice(src);
    Some(v)
}

/// Hand one request to the server, through the table of request ids (OD189): a request that needs an id is remembered (its reply is
/// recorded when it is sent); a retry of one the table holds is answered from it and the server never sees it; a retry mark is
/// cleared before the server looks at the message.
pub fn dispatch<S: Service>(service: &mut S, key: u64, mut msg: Vec<u8>, handles: &[u64]) {
    let Some(k) = service.request_key(key, &msg) else {
        return service.request(key, &msg, handles);
    };
    if k.retry {
        proto::retry::clear(&mut msg);
    }
    if !k.track {
        return service.request(key, &msg, handles);
    }
    match service.core().begin_request(key, &k) {
        Begin::New => service.request(key, &msg, handles),
        Begin::Replay(bytes) => {
            // the first reply's handles went with it: a retry gets the outcome and no handles, and what this one came with is closed
            for &h in handles {
                sys::handle_close(h);
            }
            let _ = service.core().send(key, bytes, None);
        }
        Begin::InFlight => {
            for &h in handles {
                sys::handle_close(h);
            }
        }
        // the account has no room for the entry, or the first outcome could not be kept: nothing was done for this request, so the
        // connection ends (the client sees it end and knows) rather than answer wrongly or act twice
        Begin::Quota | Begin::NoMemory | Begin::Lost => {
            for &h in handles {
                sys::handle_close(h);
            }
            service.core().close_conn(key);
        }
    }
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
        service.core().retry_refused();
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
                Read::Msg(msg, handles) => {
                    service.core().defer = true;
                    dispatch(service, key, msg, &handles);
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
