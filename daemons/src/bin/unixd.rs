//! `unixd`: the AF_UNIX record service (D31, OD457, OQ7), published as `/svc/unix` (`proto::unixrec`). It keeps the state of the socket descriptions that more than one process holds,
//! so that what one holder does with one (`bind`, `listen`, `connect`, `shutdown`) is seen by every holder, as on Linux, where they share one open file description. The server
//! reads no state: a state is a body of bytes and up to three handles that the library's `unix.rs` makes and reads back, and **the server keeps neither**: it parks each state as one
//! message in the queue of the record's own channel `R` (the end every holder holds), and keeps a version, the claim and the line of claims.
//!
//! * **A record's life is its holders'.** `Make` carries the server's end of a channel **the maker made** (the maker's job pays for both ends and for every message parked in `R`'s queue, whatever capacity a holder sets), and the maker's end is `R`; every holder holds a handle to that one end (a `fork` clones
//!   it, a bundle carries a duplicate), so the kernel's count of holders is the record's: the server hears `PEER_CLOSED` when the last lets go and frees the record. The handles of the
//!   state sit in `R`'s queue, so a description that is sent into a queue only it reaches is held by queue entries alone, and the kernel's collector frees it (INVARIANTS IF1).
//! * **The server only writes `R`'s queue.** It holds the other end, so it cannot read what it parked and keeps nothing of it. A holder reads the state by peeking the queue
//!   (`channel_read` PEEK|DUP|FROM: duplicates, the message stays) and takes the newest message; the claim holder alone takes messages out, and only the ones older than its claim's
//!   version. See `proto::unixrec` for the order.
//! * **A claim is the one writer.** `Claim` carries an end `T` of a channel the caller made; the server serves the other end. The caller holds the record's claim until it sends
//!   `Commit` (which ends it) or `Release` on `T` or closes `T` (a caller that dies releases it, and nothing changes). A claim that finds the record claimed is **answered when the
//!   claim before it ends**: the wait is the server's, in the order the claims came, ended by the claim's end and by nothing else (no timer, no retry).
//! * **A commit is the server's one act**: park the new message, raise the version, flip `R`'s change bit, answer, end the claim. A committer that dies before the server reads the
//!   `Commit` changed nothing; one that dies after it has changed the record, and the flip was not its step.
//!
//! * **Trust.** The maker of a record chooses the server's end of `R` (`Make` checks it is a channel end with READ, WRITE, SIGNAL_PEER and INSPECT, a peer, and nothing in
//!   its own inbound queue, and refuses otherwise; what the maker wrote toward the other end through a duplicate is not visible to the server). A maker that kept a duplicate of that end can write into `R`'s queue (forge states, queue a message that no walk can pass, or a call request with handles), and read what
//!   holders send the server (their claims' ends). **That is the maker's own record's trouble**, and the holders of one description trust each other as the holders of one open file
//!   description do on Linux (it is theirs to change); no other record and no other job is touched, and the cost of a parked state is the maker's quota (a holder in another job can
//!   fill the maker job's whole IPC-byte allowance by never taking old states out: the maker's other calls then answer QUOTA, as a memory cgroup charges the creator of a socket).
//!
//! Handles: `ServiceRegistry` (a connection with PUBLISH, to publish `unix`).
#![no_std]
#![no_main]

use falloc::FVec;
use proto::frame::Frame;
use proto::startup::Role;
use proto::unixrec as pu;
use rt::abi::status::Status;
use rt::service::{self, Core, Req, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::{AccountId, Limits};

/// What one client (one process's connection) may have open at once: its records and its claims, and the bytes its records cost (a fixed cost each: the server keeps no body).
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

/// What a record costs, charged as held bytes: its slot in the table (`Slot`, with the `Rec` in it, and the room a claim's line and list start with is the claims' own, each a
/// connection of the account). The connection `R` itself and every claim are charged by the core as connections, and the account's connection limit (`CLIENT.conns`) binds first: a
/// record costs no more than this slot and its connection, whatever the holders do.
const RECORD_COST: u32 = core::mem::size_of::<Slot>().next_multiple_of(16) as u32;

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
    key: u64,
}

struct Rec {
    /// The account that was charged for the record (its maker's) and what it was charged.
    account: AccountId,
    charged: u32,
    /// The connection `R` is served on: its channel is the server's end, which the states are written to and whose peer's change bit is flipped.
    rkey: u64,
    /// The version of the state last parked.
    ver: u64,
    /// Which of the change bits the last commit raised.
    flip: bool,
    /// The key of the claim that holds the record.
    claim: Option<u64>,
    /// The claims that wait, in the order they came.
    waiters: FVec<Waiter>,
    /// Every claim connection of the record (held and waiting), closed with it.
    claims: FVec<u64>,
}

struct Slot {
    gen: u32,
    rec: Option<Rec>,
}

struct Unixd {
    core: Core<Conn>,
    recs: FVec<Slot>,
}

/// Whether `h` is a channel end the server can serve as a record's. Checked, exactly: a channel (kind), with READ, WRITE and SIGNAL_PEER (the rights the server uses), a peer
/// (`peer_koid != 0`), and **INSPECT** (`channel_record` needs it: an end without it is refused, whatever its queue), and nothing in **this end's own inbound queue** (what a holder
/// wrote toward the server). **Not looked at**: what the maker already wrote toward the holders' end through a duplicate of this one, which the server cannot see (it holds no handle
/// of the other end); those are states the maker forged for its own record, which the trust paragraph of the module note covers.
fn usable_end(h: u64) -> bool {
    use rt::abi::rights::Rights;
    let need = (Rights::READ.0 | Rights::WRITE.0 | Rights::SIGNAL_PEER.0) as u64;
    let Ok(b) = sys::handle_basic(h) else {
        return false;
    };
    b.kind == rt::abi::info::kind::CHANNEL
        && b.rights & need == need
        && b.peer_koid != 0
        && sys::channel_record(h).is_ok_and(|i| i.queued_messages == 0)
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

    fn rec(&mut self, id: usize, gen: u32) -> Option<&mut Rec> {
        match self.recs.get_mut(id) {
            Some(Slot {
                gen: g,
                rec: Some(r),
            }) if *g == gen => Some(r),
            _ => None,
        }
    }

    /// What `Claim` answers: the record's version (the state is read from `R`'s queue).
    fn answer_ver(&mut self, rq: Req, txid: u32, id: usize, gen: u32) {
        let Some(r) = self.rec(id, gen) else {
            return self.refuse(rq, txid, pu::status::GONE);
        };
        let Ok(b) = pu::encode_ver(txid, r.ver) else {
            return self.refuse(rq, txid, pu::status::NO_MEMORY);
        };
        let _ = self.core.reply(rq, b, None);
    }

    /// Park a state as one message in the queue of `R`: `ver`, `body` and the handles `hs` (which the queue holds from then on). **On `Err` the handles are still the caller's.**
    fn park(&mut self, rkey: u64, ver: u64, body: &[u8], hs: &[u64]) -> Result<(), i32> {
        let Some(ch) = self.core.channel_of(rkey) else {
            return Err(pu::status::GONE);
        };
        let Ok(m) = pu::encode_parked(ver, body) else {
            return Err(pu::status::NO_MEMORY);
        };
        let w = sys::channel_write(ch, m.as_ptr(), m.len(), hs.as_ptr(), hs.len());
        match w.status() {
            Some(Status::Ok) => Ok(()),
            // (every holder has let go: the record is on its way out)
            Some(Status::PeerClosed) => Err(pu::status::GONE),
            // (the queue is full, or the maker's job is at its quota: nothing was parked, and the one who pays is the maker's job, never the server's)
            Some(Status::ShouldWait) | Some(Status::Quota) => Err(pu::status::QUOTA),
            _ => Err(pu::status::NO_MEMORY),
        }
    }

    fn make(&mut self, rq: Req, txid: u32, n: usize, body: &[u8], hs: &[u64]) {
        let close = |hs: &[u64]| {
            for &h in hs {
                sys::handle_close(h);
            }
        };
        // (the state's handles, and **the server's end of the record's channel, which the maker made**: the maker's job is charged for both ends and for every message parked, so
        // a holder that sets the queue's capacity as large as it likes can fill only the quota of the job that made the record)
        if hs.len() != n + 1 {
            close(hs);
            return self.refuse(rq, txid, pu::status::BAD_REQUEST);
        }
        let Some(account) = self.core.account_of(rq.key) else {
            close(hs);
            return;
        };
        // (the end is the maker's to choose, so it is looked at: a channel end that this server may read, write and signal the peer of (a doorbell nobody could hear, or a state that
        // cannot be parked, is no record), that has a peer, and that has nothing queued for the server already. What a maker who kept a duplicate of this end can do is the
        // maker's own record's trouble: see the module's notes on trust)
        if !usable_end(hs[n]) {
            close(hs);
            return self.refuse(rq, txid, pu::status::BAD_REQUEST);
        }
        let charged = RECORD_COST;
        if self.core.accounts().charge_held(account, charged).is_err() {
            close(hs);
            return self.refuse(rq, txid, pu::status::QUOTA);
        }
        let (state, mine) = (&hs[..n], hs[n]);
        // (a free slot, or a new one: room is made before the connection is, so that a refusal has nothing to undo)
        let id = match self.recs.iter().position(|s| s.rec.is_none()) {
            Some(i) => i,
            None => {
                if self.recs.try_push(Slot { gen: 0, rec: None }).is_err() {
                    close(hs);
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
                self.core.release_held(account, charged);
                let st = match e {
                    svc::Refuse::Quota => pu::status::QUOTA,
                    // (a handle that cannot be served, or the other end of one that is: the maker's mistake or doing)
                    svc::Refuse::Invalid => pu::status::BAD_REQUEST,
                    _ => pu::status::NO_MEMORY,
                };
                return self.refuse(rq, txid, st);
            }
        };
        // (the first state is parked before the record exists: a refusal ends the connection, whose close finds no record of this generation)
        if let Err(st) = self.park(key, 1, body, state) {
            close(state);
            self.core.release_held(account, charged);
            self.core.close_conn(key);
            return self.refuse(rq, txid, st);
        }
        self.recs[id] = Slot {
            gen,
            rec: Some(Rec {
                account,
                charged,
                rkey: key,
                ver: 1,
                flip: false,
                claim: None,
                waiters: FVec::new(),
                claims: FVec::new(),
            }),
        };
        // (a failure here leaves a record whose maker was told no: its end of `R` closes with the maker's error path, and the record is freed with it)
        self.answer_ver(rq, txid, id, gen);
    }

    fn claim(&mut self, rq: Req, txid: u32, hs: &[u64]) {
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
                key: t,
            });
        }
        if free {
            self.answer_ver(rq, txid, id, gen);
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
            self.answer_ver(w.req, w.txid, id, gen);
            return;
        }
    }

    fn commit(&mut self, rq: Req, txid: u32, body: &[u8], hs: &[u64]) {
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
        if hs.len() > pu::MAX_HANDLES {
            close(hs);
            return self.refuse(rq, txid, pu::status::BAD_REQUEST);
        }
        let Some((rkey, ver)) = self.rec(id, gen).map(|r| (r.rkey, r.ver + 1)) else {
            close(hs);
            return self.refuse(rq, txid, pu::status::GONE);
        };
        // (1. the new state is queued behind the old one: one message, so no reader pairs a body with the handles of another version. A refusal leaves the record as it was)
        if let Err(st) = self.park(rkey, ver, body, hs) {
            close(hs);
            return self.refuse(rq, txid, st);
        }
        // (2. the version rises, 3. the change bit flips: the server's, so that no holder's death between its commit and its flip leaves a poller asleep)
        let Some(r) = self.rec(id, gen) else { return };
        r.ver = ver;
        r.flip = !r.flip;
        let (clear, set) = if r.flip {
            (pu::CHANGED_B, pu::CHANGED_A)
        } else {
            (pu::CHANGED_A, pu::CHANGED_B)
        };
        if let Some(ch) = self.core.channel_of(rkey) {
            let _ = sys::object_signal_peer(ch, clear, set);
        }
        // (4. the answer goes out before the connection ends; the claim is over once it is committed. The older messages are taken out by the next claim)
        if let Ok(b) = pu::encode_ver(txid, ver) {
            let _ = self.core.reply(rq, b, None);
        }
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
        // (`R`'s queue carries the states and nothing else: an answer to a request that was written, not called, is written (rid 0), and on `R` it would be queued among the states, so
        // a request that is not a call on a record connection is dropped, unanswered; any holder can write to `R`, and a violation would end the record for all the others)
        if rq.rid == 0 && matches!(self.core.conn(key), Some(Conn::Record { .. })) {
            for &h in hs {
                sys::handle_close(h);
            }
            return;
        }
        let on_record = matches!(self.core.conn(key), Some(Conn::Record { .. }));
        let (txid, r) = match pu::decode_request(msg) {
            Ok(x) => x,
            Err(Some(t)) => {
                for &h in hs {
                    sys::handle_close(h);
                }
                return self.refuse(rq, t, pu::status::BAD_REQUEST);
            }
            // (a malformed call on `R` is refused, not a violation: a violation ends the server's end of `R`, and with it the record of every other holder; the caller is answered, with no
            // transaction number it could be matched by)
            Err(None) if on_record => {
                for &h in hs {
                    sys::handle_close(h);
                }
                return self.refuse(rq, 0, pu::status::BAD_REQUEST);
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
            (pu::Request::Claim, Some(Conn::Record { .. })) => self.claim(rq, txid, hs),
            (pu::Request::Commit { body }, Some(Conn::Claim { .. })) => {
                self.commit(rq, txid, body, hs)
            }
            (pu::Request::Release, Some(&Conn::Claim { id, gen, .. })) if hs.is_empty() => {
                // (the claim ends with no change; a release by a claim that is only waiting is refused: the caller's call for it is still unanswered)
                let holds = self.rec(id, gen).is_some_and(|r| r.claim == Some(key));
                if !holds {
                    return self.refuse(rq, txid, pu::status::NOT_YOURS);
                }
                if let Ok(b) = pu::encode_status(txid, pu::status::OK) {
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
            // the last holder let go (R's queue, and the handles in it, went with it): the record goes, and the claims on it end
            Conn::Record { id, gen } => {
                let Some(r) =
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
