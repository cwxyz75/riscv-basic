//! `unixd`: the AF_UNIX record service (D31, OD457), published as `/svc/unix` (`proto::unixrec`). It keeps the state of the socket descriptions that more than one process holds,
//! so that what one holder does with one (`bind`, `listen`, `connect`, `shutdown`) is seen by every holder, as on Linux, where they share one open file description. The server
//! reads no state: a record is a version, a body of bytes and up to three handles that the library's `unix.rs` makes and reads back; the server keeps them, hands out duplicates
//! and orders the changes.
//!
//! * **A record's life is its holders'.** `Make` answers one end `R` of a channel the server serves the other end of; every holder holds a handle to that one end (a `fork` clones
//!   it, a bundle carries a duplicate), so the kernel's count of holders is the record's: the server hears `PEER_CLOSED` when the last lets go, and frees the record with its handles.
//! * **A claim is the one writer.** `Claim` carries an end `T` of a channel the caller made; the server serves the other end. The caller holds the record's claim until it sends
//!   `Commit` or `Release` on `T` or closes `T` (a caller that dies releases it, and nothing changes). A claim that finds the record claimed is **answered when the claim before it ends**: the
//!   wait is the server's, in the order the claims came, ended by the claim's end and by nothing else (no timer, no retry).
//! * **A read takes no claim.** `Get` answers the last committed state, or `OK` with the version alone when the caller has it already.
//!
//! Handles: `ServiceRegistry` (a connection with PUBLISH, to publish `unix`).
#![no_std]
#![no_main]

use falloc::{FVec, NoMemory};
use proto::frame::Frame;
use proto::startup::Role;
use proto::unixrec as pu;
use rt::abi::rights::Rights;
use rt::service::{self, Core, Req, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::{AccountId, Limits};

/// What one client (one process's connection) may have open at once: its records and its claims, and the bytes its records keep (their bodies and a fixed cost each).
const CLIENT: Limits = Limits {
    conns: 2048,
    held_bytes: 2 * 1024 * 1024,
    inflight: u32::MAX,
    stream_bytes: u64::MAX,
    file_bytes: u32::MAX,
};

/// What all clients together may have: the server's own memory is the clients' to fill, and this is where it stops.
const ROOT: Limits = Limits {
    conns: 32 * 1024,
    held_bytes: 64 * 1024 * 1024,
    inflight: u32::MAX,
    stream_bytes: u64::MAX,
    file_bytes: u32::MAX,
};

/// What a record costs beside its body (its slot, its handles, its connection's state), charged as held bytes.
const RECORD_COST: u32 = 256;

/// The claims one record may have at once (held and waiting): the holders of one description are a few threads of a few processes. A hostile holder can make a record's other
/// holders wait for its claim, and no more than this many connections of the maker's account.
const MAX_CLAIMS: usize = 32;

enum Conn {
    /// The listener the registry forwards opens to.
    Listener,
    /// A client's connection to the service.
    Service,
    /// A record's `R`.
    Record { id: usize, gen: u32 },
    /// A claim's `T`, with its own key (the record lists its claims by key).
    Claim { id: usize, gen: u32, key: u64 },
}

/// A claim that waits for the record.
struct Waiter {
    req: Req,
    txid: u32,
    since: u64,
    key: u64,
}

struct Rec {
    /// The account that was charged for the record (its maker's) and what it was charged.
    account: AccountId,
    charged: u32,
    ver: u64,
    body: FVec<u8>,
    handles: [u64; pu::MAX_HANDLES],
    nh: usize,
    /// The key of the claim that holds the record.
    claim: Option<u64>,
    /// The claims that wait, in the order they came.
    waiters: FVec<Waiter>,
    /// Every claim connection of the record (held and waiting), closed with it.
    claims: FVec<u64>,
}

impl Rec {
    fn drop_handles(&mut self) {
        for h in &mut self.handles[..self.nh] {
            sys::handle_close(*h);
            *h = 0;
        }
        self.nh = 0;
    }
}

struct Slot {
    gen: u32,
    rec: Option<Rec>,
}

struct Unixd {
    core: Core<Conn>,
    recs: FVec<Slot>,
}

/// Duplicates of the record's handles, for a reply: all or none.
fn dups(r: &Rec) -> Result<FVec<u64>, NoMemory> {
    let mut out: FVec<u64> = FVec::try_with_capacity(r.nh)?;
    for &h in &r.handles[..r.nh] {
        let d = sys::handle_duplicate(h, Rights::SAME.0);
        if d.status != 0 {
            for &x in out.iter() {
                sys::handle_close(x);
            }
            return Err(NoMemory);
        }
        // (room was reserved)
        let _ = out.try_push(d.a1 as u64);
    }
    Ok(out)
}

impl Unixd {
    fn refuse(&mut self, rq: Req, txid: u32, status: i32) {
        let key = rq.key;
        match pu::encode_status(txid, status) {
            Ok(b) => {
                let _ = self.core.reply(rq, b, None);
            }
            // (no room even for this: the call is not left unanswered, its connection ends and the caller hears that)
            Err(_) => self.core.close_conn(key),
        }
    }

    /// The cost of a record of `body` bytes.
    fn cost(body: usize) -> u32 {
        (body as u32).saturating_add(RECORD_COST)
    }

    fn rec(&mut self, id: usize, gen: u32) -> Option<&mut Rec> {
        match self.recs.get_mut(id) {
            Some(Slot {
                gen: g,
                rec: Some(r),
            }) if *g == gen => Some(r),
            _ => None,
        }
    }

    /// The state as `Get` and `Claim` answer it: the version alone if the caller has it, else the body and duplicates of the handles.
    fn answer_state(&mut self, rq: Req, txid: u32, since: u64, id: usize, gen: u32) {
        let Some(r) = self.rec(id, gen) else {
            return self.refuse(rq, txid, pu::status::GONE);
        };
        if r.ver == since {
            let Ok(b) = pu::encode_state(txid, r.ver, &[]) else {
                return self.refuse(rq, txid, pu::status::NO_MEMORY);
            };
            let _ = self.core.reply(rq, b, None);
            return;
        }
        let (Ok(b), Ok(hs)) = (pu::encode_state(txid, r.ver, &r.body), dups(r)) else {
            return self.refuse(rq, txid, pu::status::NO_MEMORY);
        };
        let _ = self.core.reply_handles(rq, b, hs);
    }

    fn make(&mut self, rq: Req, txid: u32, n: usize, body: &[u8], hs: &[u64]) {
        let close = |hs: &[u64]| {
            for &h in hs {
                sys::handle_close(h);
            }
        };
        if hs.len() != n {
            close(hs);
            return self.refuse(rq, txid, pu::status::BAD_REQUEST);
        }
        let Some(account) = self.core.account_of(rq.key) else {
            close(hs);
            return;
        };
        let Ok(keep) = FVec::try_from_slice(body) else {
            close(hs);
            return self.refuse(rq, txid, pu::status::NO_MEMORY);
        };
        let charged = Self::cost(body.len());
        if self.core.accounts().charge_held(account, charged).is_err() {
            close(hs);
            return self.refuse(rq, txid, pu::status::QUOTA);
        }
        let c = sys::channel_create();
        if c.status != 0 {
            close(hs);
            self.core.release_held(account, charged);
            return self.refuse(rq, txid, pu::status::NO_MEMORY);
        }
        let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
        // (a free slot, or a new one: room is made before the connection is, so that a refusal has nothing to undo)
        let id = match self.recs.iter().position(|s| s.rec.is_none()) {
            Some(i) => i,
            None => {
                if self.recs.try_push(Slot { gen: 0, rec: None }).is_err() {
                    close(hs);
                    sys::handle_close(mine);
                    sys::handle_close(theirs);
                    self.core.release_held(account, charged);
                    return self.refuse(rq, txid, pu::status::NO_MEMORY);
                }
                self.recs.len() - 1
            }
        };
        let gen = self.recs[id].gen.wrapping_add(1);
        let key = match self
            .core
            .try_add_conn(mine, account, Conn::Record { id, gen })
        {
            Ok(k) => k,
            Err(e) => {
                close(hs);
                sys::handle_close(mine);
                sys::handle_close(theirs);
                self.core.release_held(account, charged);
                let st = match e {
                    svc::Refuse::Quota => pu::status::QUOTA,
                    _ => pu::status::NO_MEMORY,
                };
                return self.refuse(rq, txid, st);
            }
        };
        let _ = key;
        let mut handles = [0u64; pu::MAX_HANDLES];
        handles[..n].copy_from_slice(hs);
        self.recs[id] = Slot {
            gen,
            rec: Some(Rec {
                account,
                charged,
                ver: 1,
                body: keep,
                handles,
                nh: n,
                claim: None,
                waiters: FVec::new(),
                claims: FVec::new(),
            }),
        };
        let Ok(b) = pu::encode_state(txid, 1, &[]) else {
            // (the record's own end closing frees it, with its handles: the caller is told)
            sys::handle_close(theirs);
            return self.refuse(rq, txid, pu::status::NO_MEMORY);
        };
        let mut out: FVec<u64> = FVec::new();
        if out.try_push(theirs).is_err() {
            sys::handle_close(theirs);
            return self.refuse(rq, txid, pu::status::NO_MEMORY);
        }
        let _ = self.core.reply_handles(rq, b, out);
    }

    fn claim(&mut self, rq: Req, txid: u32, since: u64, hs: &[u64]) {
        let key = rq.key;
        let (Some(Conn::Record { id, gen }), 1) = (self.core.conn(key), hs.len()) else {
            for &h in hs {
                sys::handle_close(h);
            }
            return self.refuse(rq, txid, pu::status::NOT_YOURS);
        };
        let (id, gen) = (*id, *gen);
        let Some(account) = self.core.account_of(key) else {
            sys::handle_close(hs[0]);
            return;
        };
        if self.rec(id, gen).is_none() {
            sys::handle_close(hs[0]);
            return self.refuse(rq, txid, pu::status::GONE);
        }
        // (the room for the claim's key and its place in the line is taken before the connection is made)
        if self
            .rec(id, gen)
            .is_some_and(|r| r.claims.len() >= MAX_CLAIMS)
        {
            sys::handle_close(hs[0]);
            return self.refuse(rq, txid, pu::status::QUOTA);
        }
        let reserved = match self.rec(id, gen) {
            Some(r) => r.claims.try_reserve(1).is_ok() && r.waiters.try_reserve(1).is_ok(),
            None => false,
        };
        if !reserved {
            sys::handle_close(hs[0]);
            return self.refuse(rq, txid, pu::status::NO_MEMORY);
        }
        let t = match self
            .core
            .try_add_conn(hs[0], account, Conn::Claim { id, gen, key: 0 })
        {
            Ok(k) => k,
            Err(e) => {
                sys::handle_close(hs[0]);
                let st = match e {
                    svc::Refuse::Quota => pu::status::QUOTA,
                    _ => pu::status::NO_MEMORY,
                };
                return self.refuse(rq, txid, st);
            }
        };
        if let Some(Conn::Claim { key: k, .. }) = self.core.conn_mut(t) {
            *k = t;
        }
        let Some(r) = self.rec(id, gen) else { return };
        // (room was reserved above)
        let _ = r.claims.try_push(t);
        let free = r.claim.is_none();
        if free {
            r.claim = Some(t);
        } else {
            let _ = r.waiters.try_push(Waiter {
                req: rq,
                txid,
                since,
                key: t,
            });
        }
        if free {
            self.answer_state(rq, txid, since, id, gen);
        }
    }

    /// The claim `key` of record `id` is over (committed, or its connection ended): the next waiting claim, if one is alive, holds it.
    fn pass_on(&mut self, id: usize, gen: u32, key: u64) {
        loop {
            let Some(r) = self.rec(id, gen) else { return };
            r.claims.retain(|&k| k != key);
            if r.claim == Some(key) {
                r.claim = None;
            }
            if r.claim.is_some() || r.waiters.is_empty() {
                return;
            }
            let Some(w) = r.waiters.remove(0) else {
                return;
            };
            // (a waiting claim whose connection has ended is passed over: its caller is gone)
            if !self.core.has_conn(w.key) {
                continue;
            }
            if let Some(r) = self.rec(id, gen) {
                r.claim = Some(w.key);
            }
            self.answer_state(w.req, w.txid, w.since, id, gen);
            return;
        }
    }

    fn commit(&mut self, rq: Req, txid: u32, keep: bool, body: &[u8], hs: &[u64]) {
        let key = rq.key;
        let close = |hs: &[u64]| {
            for &h in hs {
                sys::handle_close(h);
            }
        };
        let Some(&Conn::Claim { id, gen, .. }) = self.core.conn(key) else {
            close(hs);
            return self.refuse(rq, txid, pu::status::NOT_YOURS);
        };
        let holds = self.rec(id, gen).is_some_and(|r| r.claim == Some(key));
        if !holds {
            close(hs);
            return self.refuse(rq, txid, pu::status::NOT_YOURS);
        }
        if (keep && !hs.is_empty()) || hs.len() > pu::MAX_HANDLES {
            close(hs);
            return self.refuse(rq, txid, pu::status::BAD_REQUEST);
        }
        let Ok(new_body) = FVec::<u8>::try_from_slice(body) else {
            close(hs);
            return self.refuse(rq, txid, pu::status::NO_MEMORY);
        };
        // (the record's charge follows its body)
        let cost = Self::cost(body.len());
        let Some((account, old)) = self.rec(id, gen).map(|r| (r.account, r.charged)) else {
            close(hs);
            return self.refuse(rq, txid, pu::status::GONE);
        };
        if cost > old {
            if self
                .core
                .accounts()
                .charge_held(account, cost - old)
                .is_err()
            {
                close(hs);
                return self.refuse(rq, txid, pu::status::QUOTA);
            }
        } else if cost < old {
            self.core.release_held(account, old - cost);
        }
        let Some(r) = self.rec(id, gen) else { return };
        r.charged = cost;
        r.body = new_body;
        if !keep {
            r.drop_handles();
            r.handles[..hs.len()].copy_from_slice(hs);
            r.nh = hs.len();
        }
        r.ver += 1;
        let ver = r.ver;
        if let Ok(b) = pu::encode_state(txid, ver, &[]) {
            let _ = self.core.reply(rq, b, None);
        }
        // (the answer goes out before the connection ends; the claim is over once it is committed)
        self.core.close_conn(key);
        self.pass_on(id, gen, key);
    }

    fn info(&mut self, rq: Req, txid: u32) {
        let mut i = pu::Info {
            records: 0,
            claims: 0,
            waiting: 0,
        };
        for s in self.recs.iter() {
            if let Some(r) = &s.rec {
                i.records += 1;
                i.claims += u32::from(r.claim.is_some());
                i.waiting += r.waiters.len() as u32;
            }
        }
        match pu::encode_info_reply(txid, &i) {
            Ok(b) => {
                let _ = self.core.reply(rq, b, None);
            }
            Err(_) => self.refuse(rq, txid, pu::status::NO_MEMORY),
        }
    }
}

impl Service for Unixd {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        if matches!(self.core.conn(key), Some(Conn::Listener)) {
            // a forwarded Open: the client's endpoint becomes a connection in an account of its own
            let ok = proto::file::decode_request(msg)
                .is_ok_and(|r| r.op == proto::file::op::OPEN && r.payload.is_empty())
                && hs.len() == 1;
            if !ok {
                for &h in hs {
                    sys::handle_close(h);
                }
                return;
            }
            let Ok(account) = self.core.open_account(svc::ROOT, CLIENT) else {
                sys::handle_close(hs[0]);
                return;
            };
            if self.core.add_conn(hs[0], account, Conn::Service).is_none() {
                sys::handle_close(hs[0]);
                self.core.reap_account(account);
            }
            return;
        }
        let (txid, r) = match pu::decode_request(msg) {
            Ok(x) => x,
            Err(Some(t)) => {
                for &h in hs {
                    sys::handle_close(h);
                }
                return self.refuse(rq, t, pu::status::BAD_REQUEST);
            }
            Err(None) => {
                for &h in hs {
                    sys::handle_close(h);
                }
                return self.core.violation(key);
            }
        };
        match (r, self.core.conn(key)) {
            (pu::Request::Make { handles, body }, Some(Conn::Service)) => {
                self.make(rq, txid, handles, body, hs)
            }
            (pu::Request::Get { since }, Some(&Conn::Record { id, gen })) if hs.is_empty() => {
                self.answer_state(rq, txid, since, id, gen)
            }
            (pu::Request::Claim { since }, Some(Conn::Record { .. })) => {
                self.claim(rq, txid, since, hs)
            }
            (pu::Request::Commit { keep, body }, Some(Conn::Claim { .. })) => {
                self.commit(rq, txid, keep, body, hs)
            }
            (pu::Request::Release, Some(&Conn::Claim { id, gen, .. })) if hs.is_empty() => {
                // (the claim ends with no change; a release by a claim that is only waiting is refused: the caller's call for it is still unanswered)
                let holds = self.rec(id, gen).is_some_and(|r| r.claim == Some(key));
                if !holds {
                    return self.refuse(rq, txid, pu::status::NOT_YOURS);
                }
                if let Ok(b) = pu::encode_state(txid, 0, &[]) {
                    let _ = self.core.reply(rq, b, None);
                }
                self.core.close_conn(key);
                self.pass_on(id, gen, key);
            }
            (pu::Request::Info, Some(_)) if hs.is_empty() => self.info(rq, txid),
            _ => {
                for &h in hs {
                    sys::handle_close(h);
                }
                self.refuse(rq, txid, pu::status::NOT_YOURS)
            }
        }
    }

    fn closed(&mut self, conn: Conn) {
        match conn {
            Conn::Listener | Conn::Service => {}
            // the last holder let go: the record and its handles go, and the claims on it end
            Conn::Record { id, gen } => {
                let Some(mut r) =
                    self.recs.get_mut(id).and_then(
                        |s| {
                            if s.gen == gen {
                                s.rec.take()
                            } else {
                                None
                            }
                        },
                    )
                else {
                    return;
                };
                r.drop_handles();
                self.core.release_held(r.account, r.charged);
                for w in r.waiters.iter() {
                    self.refuse(w.req, w.txid, pu::status::GONE);
                }
                for &k in r.claims.iter() {
                    self.core.close_conn(k);
                }
            }
            // a claim ended without a commit (its caller closed `T` or died), or after one
            Conn::Claim { id, gen, key } => {
                if let Some(r) = self.rec(id, gen) {
                    // (a claim that waits is taken out of the line; its caller's call, if any is left, is answered)
                    let at = r.waiters.iter().position(|w| w.key == key);
                    let gone = at.and_then(|i| r.waiters.remove(i));
                    if let Some(w) = gone {
                        self.refuse(w.req, w.txid, pu::status::NOT_YOURS);
                    }
                    self.pass_on(id, gen, key);
                }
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
    let Some(registry) = env.handle(Role::ServiceRegistry) else {
        return 3;
    };
    let p = sys::port_create();
    if p.status != 0 {
        return 5;
    }
    let mut d = Unixd {
        core: Core::new(
            p.a1 as u64,
            ROOT,
            rt::abi::limits::MAX_MSG_BYTES,
            rt::abi::limits::MAX_MSG_HANDLES,
            30_000,
            Frame::Unix,
        ),
        recs: FVec::new(),
    };
    // publish `unix` (a published name is served as a listener: forwarded opens arrive on `mine`)
    let mut fs = rt::fs::Fs::new(registry);
    let c = sys::channel_create();
    if c.status != 0 {
        return 6;
    }
    let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
    if fs.publish(b"unix", theirs).is_err() {
        return 7;
    }
    if d.core.add_conn(mine, svc::ROOT, Conn::Listener).is_none() {
        return 8;
    }
    service::run(&mut d)
}
