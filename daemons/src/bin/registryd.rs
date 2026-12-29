//! The service registry (slice SD, SD-SPEC.md, OD97): the directory `/svc`. It serves the file protocol as a
//! directory: `Readdir` lists the names a connection's **view** allows, `Open(name)+endpoint` forwards the
//! client's endpoint to the service's **listener** channel, `Publish`/`Unpublish` (the `PUBLISH` right) manage
//! names, `View` makes a narrower connection. A listener that closes makes its entry **stale**: clients then get
//! `UNAVAILABLE` until the service republishes. The registry never sees a conversation, only the first message
//! of each connection.
//!
//! **An open may wait** (OD420, SD-SPEC amendment 2026-12-17): `OPEN` with `a & OPEN_WAIT` on a name nobody has published, or whose service is gone,
//! is answered OK at once and the client's endpoint is **held** in the name's queue (charged to the opener's account); when the service publishes,
//! the registry forwards the held opens in the order they came, at most `FORWARD_BATCH` a pass of its loop. A full service queue (SHOULD_WAIT)
//! holds the forward and watches the listener for WRITABLE: it is never answered UNAVAILABLE. A held endpoint is watched for its client closing it.
//! No timer is involved: the registry wakes for a publish, a listener's WRITABLE and a client's PEER_CLOSED (and does not sleep while a queue
//! still has opens to forward).
#![no_std]
#![no_main]

use falloc::{FMap, FVec, NoMemory, OrAbort, Reserved};
use proto::file::{self, op, rights as pr, status};
use proto::startup::Role;
use rt::abi::signals;
use rt::abi::status::Status;
use rt::service::{self, Core, Req, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::{AccountId, Directory, Pass, Pending, Route, Sent, View};

/// The registry's total pool (OD84): connections (clients, views, and the published listeners' own slots are
/// not connections) and held bytes.
const POOL: svc::Limits = svc::Limits::NONE;
const HOLD_TIMEOUT: u64 = 30_000;
/// Port keys with this bit set are listeners the registry watches (the runtime's connection keys count up
/// from 1 and never reach it).
const LISTENER_KEY: u64 = 1 << 63;
/// Keys of the other things the registry binds: a listener with a held forward, watched for WRITABLE (`WRITABLE_KEY | listener`), and the
/// endpoint of a held open, watched for its client closing it (`PENDING_KEY | endpoint`).
const WRITABLE_KEY: u64 = 1 << 62;
const PENDING_KEY: u64 = 1 << 61;
const KEY_MASK: u64 = !(LISTENER_KEY | WRITABLE_KEY | PENDING_KEY);
// (The tags of bits 62 and 61 narrow that margin to 2^37 reuses of a slot, still beyond what a registry sees.)
// (A listener's port key is the tag OR the listener's handle: a 64-bit handle has bit 63 clear until its slot has been reused 2^39 times, about 17 years
// at a million reuses a second (KERNEL-V1-SPEC 3.2), so the two do not meet.)

struct Conn {
    /// The connection's view in `Registry::views` (`None`: the full view). Connections cloned from one another share it, each counted.
    view: Option<u64>,
    rights: u32,
    /// The account charged for the view's names and what it was charged (held bytes, QDEF3); `closed` credits it.
    account: AccountId,
    view_bytes: u32,
}

/// A narrowed view and the connections that use it: it goes with the last of them. (Shared, not copied: a view may hold thousands of names.)
struct Narrowed {
    view: View,
    users: u32,
}

/// What a new connection sees.
enum Sees {
    /// The view of the connection it is cloned from.
    Same(Option<u64>),
    /// A view of its own.
    New(View),
}

struct Registry {
    core: Core<Conn>,
    /// name -> the listener channel handle
    dir: Directory<u64>,
    /// The narrowed views, by the number the connections hold.
    views: FMap<u64, Narrowed>,
    next_view: u64,
    /// The full view.
    all: View,
    /// No name: what a connection whose narrowed view is missing sees (never the full view).
    none: View,
    /// Where a listing is built: its entries, and the reply that carries them. Reserved at startup to the largest page, so a listing takes no
    /// room (`sessiond` lists the registry to sync the volumes when a session ends, FA0).
    entries: FVec<u8>,
    listing: FVec<u8>,
}

fn encode_reply(txid: u32, status: i32, a: u64, payload: &[u8]) -> Option<falloc::FVec<u8>> {
    file::Reply {
        txid,
        status,
        a,
        payload,
    }
    .encode()
    .ok()
}

impl Registry {
    fn send(&mut self, rq: Req, txid: u32, status: i32, a: u64, payload: &[u8]) {
        // (a header alone is built on the stack: what was done is what is answered, memory or none)
        if payload.is_empty() {
            let header = file::reply_header(txid, status, a);
            let _ = self.core.reply_copy(rq, &header, None);
            return;
        }
        match encode_reply(txid, status, a, payload) {
            Some(bytes) => {
                let _ = self.core.reply(rq, bytes, None);
            }
            // (out of memory for a reply: a short NO_MEMORY, a header alone, and the connection lives)
            None => self.send(rq, txid, rt::abi::status::Status::NoMemory.code(), 0, &[]),
        }
    }

    fn drop_listener(&self, h: u64) {
        sys::port_unbind(self.core.port(), LISTENER_KEY | h);
        sys::port_unbind(self.core.port(), WRITABLE_KEY | h);
        sys::handle_close(h);
    }

    /// The view numbered `id`.
    fn view<'a>(
        views: &'a FMap<u64, Narrowed>,
        all: &'a View,
        none: &'a View,
        id: Option<u64>,
    ) -> &'a View {
        match id {
            None => all,
            Some(id) => views.get(&id).map_or(none, |n| &n.view),
        }
    }

    /// A new connection to this registry for `endpoint`, with `sees` and `rights`, charged to the account of
    /// `from`. An error if the runtime refuses it (not a channel, the account full, the heap): the handle stays the caller's.
    fn add(
        &mut self,
        from: u64,
        endpoint: u64,
        sees: Sees,
        rights: u32,
    ) -> Result<u64, svc::Refuse> {
        let account = self.core.account_of(from).ok_or(svc::Refuse::NoSuchConn)?;
        // a view of its own takes a place in the map before the connection is made, so that nothing after the connection can fail
        let (id, view_bytes) = match &sees {
            Sees::Same(id) => (
                *id,
                Self::view(&self.views, &self.all, &self.none, *id).bytes(),
            ),
            Sees::New(v) => {
                self.views
                    .reserve(1)
                    .map_err(|NoMemory| svc::Refuse::NoMemory)?;
                (Some(self.next_view), v.bytes())
            }
        };
        // the view's names are held for the connection that asked for them: charged to its account, and given back when the
        // connection that owns the view ends (or here, if it cannot be made)
        if view_bytes != 0 {
            self.core.accounts().can_charge_held(account, view_bytes)?;
            self.core.accounts().charge_held(account, view_bytes)?;
        }
        let r = self.core.try_add_conn(
            endpoint,
            account,
            Conn {
                view: id,
                rights,
                account,
                view_bytes,
            },
        );
        match &r {
            Err(_) if view_bytes != 0 => self.core.release_held(account, view_bytes),
            Err(_) => {}
            Ok(_) => match sees {
                Sees::Same(id) => {
                    if let Some(n) = id.and_then(|id| self.views.get_mut(&id)) {
                        n.users += 1;
                    }
                }
                Sees::New(view) => {
                    self.views
                        .insert_reserved(self.next_view, Narrowed { view, users: 1 })
                        .map(drop)
                        .reserved();
                    self.next_view += 1;
                }
            },
        }
        r
    }

    /// A name went away (unpublished or replaced): close its listener, and end its payer's account if the name was all that kept it.
    fn name_gone(&mut self, gone: svc::Gone<u64>) {
        self.drop_listener(gone.listener);
        self.core.reap_account(gone.payer);
    }

    /// The forward of an open to a service: an `OPEN` with an empty path and the client's endpoint. `None` if it cannot be encoded (no memory).
    fn forward_bytes(flags: u16, rights: u32) -> Option<falloc::FVec<u8>> {
        file::Request {
            txid: 0,
            op: op::OPEN,
            flags,
            rights,
            a: 0,
            b: 0,
            payload: &[],
        }
        .encode()
        .ok()
    }

    /// Offer one open to `listener`: what became of it. The endpoint is the service's if `Delivered`; the caller closes it otherwise.
    fn offer(listener: u64, p: &Pending<u64>) -> Sent {
        let Some(bytes) = Self::forward_bytes(p.flags, p.rights) else {
            return Sent::Refused;
        };
        let hs = [p.endpoint];
        let r = sys::channel_write(listener, bytes.as_ptr(), bytes.len(), hs.as_ptr(), 1);
        match r.status() {
            Some(Status::Ok) => Sent::Delivered,
            Some(Status::PeerClosed) => Sent::Closed,
            Some(Status::ShouldWait) => Sent::Full,
            // (QUOTA or NO_MEMORY: a shortage now is a failure now; nothing is waited for, and anything else is no better)
            _ => Sent::Refused,
        }
    }

    /// An open held in a name's queue has left it (forwarded, refused, cancelled or its name unpublished): stop watching its endpoint, and close
    /// it unless the service has it. (The opener's account is ended by whoever took the open out of the directory.)
    fn unwatch(port: u64, p: Pending<u64>, delivered: bool) {
        sys::port_unbind(port, PENDING_KEY | p.endpoint);
        if !delivered {
            sys::handle_close(p.endpoint);
        }
    }

    /// Hold an open of `name` (the client's endpoint `ep` goes in the name's queue) and answer OK, or answer why not: the open leaves nothing
    /// behind if it is refused. `blocked_on` is the listener that refused a forward for lack of room, which is now watched for WRITABLE.
    fn hold(
        &mut self,
        rq: Req,
        name: &[u8],
        req: &file::Request,
        ep: u64,
        blocked_on: Option<u64>,
    ) {
        let txid = req.txid;
        let refuse = |me: &mut Self, st: i32| {
            sys::handle_close(ep);
            me.send(rq, txid, st, 0, &[]);
        };
        let payer = self
            .core
            .account_of(rq.key)
            .expect("a request came from a live connection");
        // (watched first: a client that has closed its end already is reported by the next wait)
        let bound = sys::port_bind(self.core.port(), ep, signals::PEER_CLOSED, PENDING_KEY | ep);
        if bound.status != 0 {
            let st = if bound.status == Status::Quota.code() {
                status::QUOTA
            } else {
                Status::NoMemory.code()
            };
            return refuse(self, st);
        }
        if let Err(e) =
            self.dir
                .enqueue(name, ep, req.flags, req.rights, payer, self.core.accounts())
        {
            sys::port_unbind(self.core.port(), PENDING_KEY | ep);
            let st = match e {
                svc::Refuse::Quota => status::QUOTA,
                svc::Refuse::NoMemory => Status::NoMemory.code(),
                _ => status::BAD_REQUEST,
            };
            return refuse(self, st);
        }
        if let Some(l) = blocked_on {
            // (the open is the whole queue, or the queue is blocked already: if the port cannot watch the listener, this open is the one refused)
            if self.dir.block(l) && !self.watch_writable(l) {
                if let Some(p) = self.dir.cancel(ep, self.core.accounts()) {
                    let payer = p.payer;
                    Self::unwatch(self.core.port(), p, false);
                    self.core.reap_account(payer);
                }
                return self.send(rq, txid, Status::NoMemory.code(), 0, &[]);
            }
        }
        self.send(rq, txid, 0, 1, &[]);
    }

    /// Watch the listener `l`, whose queue is blocked, for WRITABLE: one binding for a listener, however long its backlog. False if the port
    /// cannot take the binding (a shortage: the caller fails an open now rather than wait for a wake that would not come).
    fn watch_writable(&mut self, l: u64) -> bool {
        // (a binding left by a queue that went away while blocked, its last open having closed, is replaced, not refused as a key in use)
        sys::port_unbind(self.core.port(), WRITABLE_KEY | l);
        sys::port_bind(self.core.port(), l, signals::WRITABLE, WRITABLE_KEY | l).status == 0
    }

    /// One pass over the queue `l` serves: its opens go to the service in order (`Directory::forward_pass`).
    fn forward(&mut self, l: u64) {
        let port = self.core.port();
        let end = self.dir.forward_pass(
            l,
            self.core.accounts(),
            &mut |p| Self::offer(l, p),
            &mut |p, ok| Self::unwatch(port, p, ok),
        );
        match end {
            Pass::Blocked => {
                if !self.watch_writable(l) {
                    // (no wake would come: the open at the head fails now, as a shortage does, and the pass runs again for the rest)
                    if let Some(p) = self.dir.pop(l, self.core.accounts()) {
                        let payer = p.payer;
                        Self::unwatch(port, p, false);
                        self.core.reap_account(payer);
                    }
                    self.dir.unblock(l);
                }
            }
            Pass::Stale => self.listener_closed(l),
            Pass::Done | Pass::More => {}
        }
    }

    /// The listener `l` is closed: its name goes stale (the entry stays, so a restart can replace it) and its queue waits for the republish.
    fn listener_closed(&mut self, l: u64) {
        self.dir.mark_stale_listener(l);
        // (stop watching: the closed channel would fire again at once)
        sys::port_unbind(self.core.port(), LISTENER_KEY | l);
        sys::port_unbind(self.core.port(), WRITABLE_KEY | l);
    }
}

impl Service for Registry {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn closed(&mut self, conn: Conn) {
        if conn.view_bytes != 0 {
            self.core.release_held(conn.account, conn.view_bytes);
        }
        if let Some(id) = conn.view {
            if let Some(n) = self.views.get_mut(&id) {
                n.users -= 1;
                if n.users == 0 {
                    self.views.remove(&id);
                }
            }
        }
    }

    /// A listener closed (its name goes stale), a listener with held forwards is writable again, or the client of a held open closed its end.
    fn other_event(&mut self, key: u64, observed: u32) {
        let h = key & KEY_MASK;
        if key & LISTENER_KEY != 0 {
            if observed & signals::PEER_CLOSED != 0 {
                self.listener_closed(h);
            }
        } else if key & WRITABLE_KEY != 0 {
            if observed & signals::WRITABLE != 0 {
                // (one wake for the listener: its queue is ready, and watched for WRITABLE again only if the next pass is refused)
                sys::port_unbind(self.core.port(), key);
                self.dir.unblock(h);
            }
        } else if key & PENDING_KEY != 0 && observed & signals::PEER_CLOSED != 0 {
            // (found by its endpoint: no walk of the queue)
            if let Some(p) = self.dir.cancel(h, self.core.accounts()) {
                let payer = p.payer;
                Self::unwatch(self.core.port(), p, false);
                self.core.reap_account(payer);
            }
        }
    }

    /// A pass over the queue of one name with opens to forward.
    fn tick(&mut self) {
        if let Some(l) = self.dir.next_ready() {
            self.forward(l);
        }
    }

    /// The loop does not sleep while a queue has opens to forward: a deadline already passed, no timer. (A pass forwards at most `FORWARD_BATCH`
    /// from one name, so that one name cannot starve the events of the rest; what it left is the next pass.)
    fn next_deadline(&mut self) -> Option<u64> {
        self.dir.has_ready().then_some(0)
    }

    fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        let close_all = |hs: &[u64]| {
            for &h in hs {
                sys::handle_close(h);
            }
        };
        let endpoint = (hs.len() == 1).then(|| hs[0]);
        let Ok(req) = file::decode_request(msg) else {
            close_all(hs);
            match file::peek_txid(msg) {
                Some(t) => self.send(rq, t, status::BAD_REQUEST, 0, &[]),
                None => self.core.close_conn(key),
            }
            return;
        };
        let txid = req.txid;
        let want = op::handles(req.op);
        if want.is_none() || want != Some(hs.len()) {
            close_all(hs);
            return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
        }
        let denied = Status::AccessDenied.code();
        let (view, rights) = {
            let c = self
                .core
                .conn(key)
                .expect("a request came from a live connection");
            (c.view, c.rights)
        };
        match req.op {
            op::OPEN => {
                let ep = endpoint.expect("OPEN carries one handle");
                if rights & pr::READ == 0 || req.rights & !rights != 0 {
                    sys::handle_close(ep);
                    return self.send(rq, txid, denied, 0, &[]);
                }
                let Ok(name) = core::str::from_utf8(req.payload).map(|s| s.as_bytes()) else {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
                };
                let wait = req.a & file::registry::OPEN_WAIT != 0;
                let route = self.dir.route(
                    Self::view(&self.views, &self.all, &self.none, view),
                    name,
                    wait,
                );
                match route {
                    Route::NotFound => {
                        sys::handle_close(ep);
                        self.send(rq, txid, status::NOT_FOUND, 0, &[]);
                    }
                    Route::Unavailable => {
                        sys::handle_close(ep);
                        self.send(rq, txid, status::UNAVAILABLE, 0, &[]);
                    }
                    // (not published yet, or its service is gone and the open asked to wait; or opens are held for it and this one goes behind them)
                    Route::Queue => self.hold(rq, name, &req, ep, None),
                    Route::Forward(listener) => {
                        // forward the client's request, with its endpoint, to the service: an Open with an empty path
                        let p = Pending {
                            endpoint: ep,
                            flags: req.flags,
                            rights: req.rights,
                            payer: AccountId(0),
                        };
                        match Self::offer(listener, &p) {
                            Sent::Delivered => self.send(rq, txid, 0, 1, &[]),
                            Sent::Closed => {
                                // the service is gone: its name goes stale. An open that waits is held for the republish; the rest is told
                                self.listener_closed(listener);
                                if wait {
                                    self.hold(rq, name, &req, ep, None);
                                } else {
                                    sys::handle_close(ep);
                                    self.send(rq, txid, status::UNAVAILABLE, 0, &[]);
                                }
                            }
                            // the service's queue is full, which is not the service being gone: the open is held, and goes when the listener is writable
                            Sent::Full => self.hold(rq, name, &req, ep, Some(listener)),
                            // a shortage now is a failure now (QUOTA or NO_MEMORY): the client is told
                            Sent::Refused => {
                                sys::handle_close(ep);
                                self.send(rq, txid, Status::NoMemory.code(), 0, &[]);
                            }
                        }
                    }
                }
            }
            op::READDIR => {
                if rights & pr::ENUMERATE == 0 {
                    return self.send(rq, txid, denied, 0, &[]);
                }
                let after = req.payload;
                // (built entry by entry into the buffers reserved at startup: the largest page fits, so nothing here can be refused)
                let page = file::dir_page(req.b);
                self.entries.clear();
                let (out, mut n, mut refused) = (&mut self.entries, 0u64, false);
                let seen = Self::view(&self.views, &self.all, &self.none, view);
                self.dir
                    .visit_after(seen, after, 128, &mut |name| match file::push_entry(
                        out, page, false, false, 0, name,
                    ) {
                        Err(_) => {
                            refused = true;
                            false
                        }
                        Ok(false) => false,
                        Ok(true) => {
                            n += 1;
                            true
                        }
                    });
                if refused {
                    return self.send(rq, txid, Status::NoMemory.code(), 0, &[]);
                }
                self.listing.clear();
                let reply = file::Reply {
                    txid,
                    status: 0,
                    a: n,
                    payload: &self.entries,
                };
                if reply.encode_into(&mut self.listing).is_err() {
                    return self.send(rq, txid, Status::NoMemory.code(), 0, &[]);
                }
                let _ = self.core.reply_borrowed(rq, &self.listing);
            }
            op::CLONE => {
                let ep = endpoint.expect("CLONE carries one handle");
                if req.rights & !rights != 0 {
                    sys::handle_close(ep);
                    return self.send(rq, txid, denied, 0, &[]);
                }
                match self.add(key, ep, Sees::Same(view), req.rights) {
                    Ok(_) => self.send(rq, txid, 0, 2, &[]),
                    Err(e) => {
                        sys::handle_close(ep);
                        let st = match e {
                            svc::Refuse::NoMemory => Status::NoMemory.code(),
                            _ => status::QUOTA,
                        };
                        self.send(rq, txid, st, 0, &[]);
                    }
                }
            }
            op::VIEW => {
                let ep = endpoint.expect("VIEW carries one handle");
                if req.rights & !rights != 0 {
                    sys::handle_close(ep);
                    return self.send(rq, txid, denied, 0, &[]);
                }
                // (the list of names is a pointer and a length each: a heap that cannot hold it is NO_MEMORY)
                let names: Result<FVec<&[u8]>, NoMemory> = if req.payload.is_empty() {
                    Ok(FVec::new())
                } else {
                    FVec::try_collect(req.payload.split(|&b| b == 0))
                };
                let Ok(names) = names else {
                    sys::handle_close(ep);
                    return self.send(rq, txid, Status::NoMemory.code(), 0, &[]);
                };
                let narrower =
                    match Self::view(&self.views, &self.all, &self.none, view).restrict(&names) {
                        Ok(v) => v,
                        Err(e) => {
                            sys::handle_close(ep);
                            // a name that is not allowed (or not valid): a view cannot grant more than its parent
                            let st = if e == svc::Refuse::NoMemory {
                                Status::NoMemory.code()
                            } else {
                                status::BAD_REQUEST
                            };
                            return self.send(rq, txid, st, 0, &[]);
                        }
                    };
                match self.add(key, ep, Sees::New(narrower), req.rights) {
                    Ok(_) => self.send(rq, txid, 0, 2, &[]),
                    Err(e) => {
                        sys::handle_close(ep);
                        let st = match e {
                            svc::Refuse::NoMemory => Status::NoMemory.code(),
                            _ => status::QUOTA,
                        };
                        self.send(rq, txid, st, 0, &[]);
                    }
                }
            }
            op::PUBLISH => {
                let ep = endpoint.expect("PUBLISH carries one handle");
                if rights & pr::PUBLISH == 0 {
                    sys::handle_close(ep);
                    return self.send(rq, txid, denied, 0, &[]);
                }
                if !svc::directory::valid_name(req.payload) {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
                }
                // the listener must be something we can watch for closing (a channel end)
                let probe =
                    sys::channel_read(ep, core::ptr::null_mut(), 0, core::ptr::null_mut(), 0);
                if matches!(
                    probe.status(),
                    Some(Status::WrongType) | Some(Status::AccessDenied) | Some(Status::BadHandle)
                ) {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
                }
                let bound = sys::port_bind(
                    self.core.port(),
                    ep,
                    signals::PEER_CLOSED,
                    LISTENER_KEY | ep,
                );
                if bound.status != 0 {
                    sys::handle_close(ep);
                    let st = if bound.status == Status::Quota.code() {
                        status::QUOTA
                    } else if bound.status == Status::NoMemory.code() {
                        Status::NoMemory.code()
                    } else {
                        status::BAD_REQUEST
                    };
                    return self.send(rq, txid, st, 0, &[]);
                }
                let payer = self
                    .core
                    .account_of(key)
                    .expect("a request came from a live connection");
                match self
                    .dir
                    .publish(req.payload, ep, payer, self.core.accounts())
                {
                    Ok(old) => {
                        if let Some(o) = old {
                            self.name_gone(o);
                        }
                        self.send(rq, txid, 0, 0, &[]);
                    }
                    Err(e) => {
                        sys::port_unbind(self.core.port(), LISTENER_KEY | ep);
                        sys::handle_close(ep);
                        let st = match e {
                            svc::Refuse::Quota => status::QUOTA,
                            svc::Refuse::NoMemory => Status::NoMemory.code(),
                            _ => status::EXISTS,
                        };
                        self.send(rq, txid, st, 0, &[]);
                    }
                }
            }
            op::UNPUBLISH => {
                if rights & pr::PUBLISH == 0 {
                    return self.send(rq, txid, denied, 0, &[]);
                }
                match self.dir.unpublish(req.payload, self.core.accounts()) {
                    Some(g) => {
                        self.name_gone(g);
                        // (the opens held for the name are closed: their clients see PEER_CLOSED)
                        while let Some(p) = self.dir.pop_named(req.payload, self.core.accounts()) {
                            let payer = p.payer;
                            Self::unwatch(self.core.port(), p, false);
                            self.core.reap_account(payer);
                        }
                        self.send(rq, txid, 0, 0, &[]);
                    }
                    None => self.send(rq, txid, status::NOT_FOUND, 0, &[]),
                }
            }
            _ => {
                close_all(hs);
                self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
            }
        }
    }
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let Some(root_ch) = env.handle(Role::ServiceRegistry) else {
        return 3;
    };
    let p = sys::port_create();
    if p.status != 0 {
        return 7;
    }
    let mut reg = Registry {
        core: Core::new(
            p.a1 as u64,
            POOL,
            file::MAX_MESSAGE,
            1,
            HOLD_TIMEOUT,
            rt::service::Frame::File,
        ),
        dir: Directory::new(),
        views: FMap::new(),
        next_view: 0,
        all: View::all(),
        none: View::none(),
        entries: FVec::try_with_capacity(file::MAX_IO).or_abort("the listing's entries"),
        listing: FVec::try_with_capacity(file::REPLY_HEADER + file::MAX_IO)
            .or_abort("the listing's reply"),
    };
    // the service channel is the full directory connection, with every right
    if reg
        .core
        .add_conn(
            root_ch,
            svc::ROOT,
            Conn {
                view: None,
                rights: pr::ALL,
                account: svc::ROOT,
                view_bytes: 0,
            },
        )
        .is_none()
    {
        return 9;
    }
    service::run(&mut reg)
}
