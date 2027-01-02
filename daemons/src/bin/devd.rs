//! `devd`: the `/dev` server (USER-VIEW-SPEC sections 7 and 8, step UV2): a directory of small byte-stream files with a POSIX
//! flavour: `null` (reads end at once, writes vanish), `zero` (reads are zeros, writes vanish) and, if the random service is
//! reachable, `urandom` (bytes from `/svc/random`). It speaks the file protocol like any other server: a program is given a
//! connection to its root at `/dev` in its namespace table. Hardware stays behind services (`devmgr`), not `/dev` nodes.
//!
//! Handles: `ServiceFs` (the root directory connection), optionally `ServiceRegistry` (a view that allows `random`).
//!
//! A read of `urandom` is a pipelined call to the random service (OD280 D7): the connection is parked until the bytes come, the
//! others are served meanwhile. The random service's channel holds [`RANDOM_DEPTH`] requests; a read that finds it full waits in a queue
//! with no count of its own, charged to the reader's account as held bytes (QDEF2: [`svc::waitq::entry_bytes`] and the bytes it will collect), and
//! is sent when a reply has made room; the queue is the memory of the server, which admits a new entry only if its heap can grow
//! (`NO_MEMORY` otherwise). Once the service has died a read is an I/O error.
#![no_std]
#![no_main]

use falloc::{FVec, OrAbort, Reserved};
use proto::file::{self, flags, op, rights as pr, status};
use proto::startup::Role;
use rt::pipeline::{Backend, Event};
use rt::service::{self, Core, Req, Sent, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::waitq::WaitQueue;
use svc::{AccountId, Limits};

/// None of its own in any field (QDEF2): the waiting reads and the connections are charged to their accounts and admitted by the heap.
const POOL: Limits = Limits::NONE;

/// The most reads of the random service outstanding at once: what its channel holds. Reads beyond it wait in `Devd::waiting`.
const RANDOM_DEPTH: usize = 128;
/// The port key of the random service's channel.
const RANDOM_KEY: u64 = 1 << 63;

/// A read of `urandom` that waits for the random service: who asked, and the bytes so far (the service gives at most
/// `proto::random::MAX_READ` at a time).
struct Fill {
    rq: Req,
    txid: u32,
    len: usize,
    bytes: FVec<u8>,
    /// What the read is charged to its reader's account (held bytes) while it waits and until it is answered.
    charge: Option<(AccountId, u32)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Node {
    Root,
    Null,
    Zero,
    Urandom,
}

struct Conn {
    node: Node,
    rights: u32,
}

struct Devd {
    core: Core<Conn>,
    random: Option<Backend<Fill>>,
    /// The reads that wait for room in the random service's channel, oldest first. A read whose connection has closed is dropped when
    /// it reaches the front (its charge credited then): no close walks the queue.
    waiting: WaitQueue<Fill>,
}

impl Devd {
    /// Ask the random service for the next piece of a read; an error reply if it cannot be asked. `queue`: a read that is new (not one
    /// that has had a piece already) waits its turn behind the ones queued, and when the channel is full.
    fn ask_random(&mut self, fill: Fill, queue: bool) {
        let n = (fill.len - fill.bytes.len()).min(proto::random::MAX_READ) as u16;
        let dead = self.random.as_ref().is_none_or(|r| r.is_dead());
        let full = self
            .random
            .as_ref()
            .is_some_and(|r| r.outstanding() >= RANDOM_DEPTH);
        if queue && !dead && (full || !self.waiting.is_empty()) {
            return self.enqueue(fill);
        }
        let refused = match self.random.as_mut() {
            Some(r) => r.submit(fill, |txid| proto::random::encode_read(txid, n)),
            None => return,
        };
        match refused {
            Ok(()) => {}
            Err((_, fill)) => {
                self.answer_read(fill.rq, fill.txid, fill.charge, status::IO_ERROR, &[])
            }
        }
    }

    /// Queue a read that cannot be sent yet: charged to the reader's account as held bytes, and admitted only if the heap can grow.
    fn enqueue(&mut self, fill: Fill) {
        let refuse = |me: &mut Devd, fill: Fill, st: i32| {
            me.answer_read(fill.rq, fill.txid, fill.charge, st, &[]);
        };
        let Some(account) = self.core.account_of(fill.rq.key) else {
            return;
        };
        let own = u32::try_from(fill.len).unwrap_or(u32::MAX);
        if let Err((fill, e)) = self
            .waiting
            .enqueue(self.core.accounts(), account, own, fill)
        {
            let st = match e {
                svc::Refuse::NoMemory => rt::abi::status::Status::NoMemory.code(),
                _ => status::QUOTA,
            };
            refuse(self, fill, st);
        }
    }

    /// The channel has room: send the reads that wait, oldest first. One whose connection has closed is dropped and its charge
    /// credited.
    fn pump(&mut self) {
        while self
            .random
            .as_ref()
            .is_some_and(|r| !r.is_dead() && r.outstanding() < RANDOM_DEPTH)
        {
            let Some(w) = self.waiting.pop() else {
                return;
            };
            let mut fill = w.item;
            // (a reader whose connection has closed: the connection is not watched while its read waits, so the close is seen here, by its
            // channel, as the runtime sees it when an account is full)
            let key = fill.rq.key;
            let left = self.core.channel_of(key).is_some_and(|ch| {
                let r = sys::object_signals(ch);
                r.status == 0 && r.a1 as u32 & rt::abi::signals::PEER_CLOSED != 0
            });
            if left {
                self.core.close_conn(key);
            }
            if !self.core.has_conn(key) {
                self.core.release_held(w.account, w.bytes);
                continue;
            }
            fill.charge = Some((w.account, w.bytes));
            self.ask_random(fill, false);
        }
        // (a back end that has died answers the ones that wait: their reads fail, as the ones outstanding did)
        if self.random.as_ref().is_none_or(|r| r.is_dead()) {
            while let Some(w) = self.waiting.pop() {
                let mut fill = w.item;
                if self.core.has_conn(fill.rq.key) {
                    fill.charge = Some((w.account, w.bytes));
                    self.answer_read(fill.rq, fill.txid, fill.charge, status::IO_ERROR, &[]);
                } else {
                    self.core.release_held(w.account, w.bytes);
                }
            }
        }
    }

    /// Reply to a read that may have been parked, read the connection again, and give back what the read was charged.
    fn answer_read(
        &mut self,
        rq: Req,
        txid: u32,
        charge: Option<(AccountId, u32)>,
        st: i32,
        bytes: &[u8],
    ) {
        self.send(rq, txid, st, bytes.len() as u64, bytes);
        self.core.resume(rq.key);
        if let Some((account, n)) = charge {
            self.core.release_held(account, n);
        }
    }

    /// What became of one request of the random service.
    fn filled(&mut self, e: Event<Fill>) {
        let (mut fill, reply) = match e {
            Event::Reply {
                token,
                bytes,
                handles,
            } => {
                for &h in handles.iter() {
                    sys::handle_close(h);
                }
                (token, Some(bytes))
            }
            Event::Unavailable { token } => (token, None),
        };
        let want = (fill.len - fill.bytes.len()).min(proto::random::MAX_READ);
        match reply.as_deref().and_then(proto::random::decode_reply) {
            Some((_, proto::random::status::OK, body)) if body.len() == want => {
                // (the read reserved its whole length when it came)
                fill.bytes.try_extend_from_slice(body).reserved();
                if fill.bytes.len() < fill.len {
                    self.ask_random(fill, false);
                } else {
                    self.answer_read(fill.rq, fill.txid, fill.charge, 0, &fill.bytes);
                }
            }
            Some((_, proto::random::status::NO_MEMORY, _)) => self.answer_read(
                fill.rq,
                fill.txid,
                fill.charge,
                rt::abi::status::Status::NoMemory.code(),
                &[],
            ),
            _ => self.answer_read(fill.rq, fill.txid, fill.charge, status::IO_ERROR, &[]),
        }
    }

    /// The names in the directory (no allocation).
    fn names(&self) -> &'static [(&'static [u8], Node)] {
        const WITH: [(&[u8], Node); 3] = [
            (b"null", Node::Null),
            (b"zero", Node::Zero),
            (b"urandom", Node::Urandom),
        ];
        if self.random.is_some() {
            &WITH
        } else {
            &WITH[..2]
        }
    }

    fn send(&mut self, rq: Req, txid: u32, st: i32, a: u64, payload: &[u8]) {
        // (a header alone is built on the stack: what was done is what is answered, memory or none)
        if payload.is_empty() {
            let header = file::reply_header(txid, st, a);
            if self.core.reply_copy(rq, &header, None) == Sent::Closed {
                while self.core.pop_closed().is_some() {}
            }
            return;
        }
        let bytes = file::Reply {
            txid,
            status: st,
            a,
            payload,
        }
        .encode();
        match bytes {
            Ok(b) => {
                if self.core.reply(rq, b, None) == Sent::Closed {
                    while self.core.pop_closed().is_some() {}
                }
            }
            // (the heap is out of memory for a reply: a short NO_MEMORY, which is a header alone, and the connection lives)
            Err(file::FrameError::NoMemory) => {
                self.send(rq, txid, rt::abi::status::Status::NoMemory.code(), 0, &[])
            }
            Err(_) => self.core.close_conn(rq.key),
        }
    }
}

impl Service for Devd {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn request(&mut self, rq: Req, msg: &[u8], handles: &[u64]) {
        let key = rq.key;
        let ep = handles.first().copied();
        let close_ep = |h: Option<u64>| {
            if let Some(h) = h {
                sys::handle_close(h);
            }
        };
        let Ok(req) = file::decode_request(msg) else {
            close_ep(ep);
            match file::peek_txid(msg) {
                Some(t) => self.send(rq, t, status::BAD_REQUEST, 0, &[]),
                None => self.core.close_conn(key),
            }
            return;
        };
        let txid = req.txid;
        if op::handles(req.op) != Some(usize::from(ep.is_some())) {
            close_ep(ep);
            return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
        }
        let (node, rights) = {
            let c = self
                .core
                .conn(key)
                .expect("a request came from a live connection");
            (c.node, c.rights)
        };
        let is_dir = node == Node::Root;
        let denied = rt::abi::status::Status::AccessDenied.code();
        let need = |r: u32| rights & r == r;
        // directory-only and file-only operations
        if req.op != op::CLONE && op::is_directory_op(req.op) != is_dir {
            close_ep(ep);
            let st = if is_dir {
                status::IS_DIRECTORY
            } else {
                status::NOT_DIRECTORY
            };
            return self.send(rq, txid, st, 0, &[]);
        }
        match req.op {
            op::OPEN | op::CLONE => {
                let path: &[u8] = if req.op == op::OPEN { req.payload } else { &[] };
                let Some(ep) = ep else {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
                };
                if (req.op == op::OPEN && !need(pr::READ)) || req.rights & !rights != 0 {
                    sys::handle_close(ep);
                    return self.send(rq, txid, denied, 0, &[]);
                }
                let target = if path.is_empty() {
                    Some(node)
                } else {
                    let found = self
                        .names()
                        .iter()
                        .find(|(n, _)| *n == path)
                        .map(|&(_, n)| n);
                    match found {
                        None if file::split_path(path).is_err() => {
                            sys::handle_close(ep);
                            return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
                        }
                        n => n,
                    }
                };
                // Nothing is made here. A device that is there is opened as Linux opens one: `CREATE` finds it (`EXCLUSIVE` with it finds it too many), and
                // `TRUNCATE` has nothing to cut (`> /dev/null`).
                let creating = req.flags & flags::CREATE != 0 && !path.is_empty();
                let Some(target) = target else {
                    sys::handle_close(ep);
                    let st = if creating { denied } else { status::NOT_FOUND };
                    return self.send(rq, txid, st, 0, &[]);
                };
                if creating && req.flags & flags::EXCLUSIVE != 0 {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::EXISTS, 0, &[]);
                }
                let target_is_dir = target == Node::Root;
                if req.flags & flags::DIRECTORY != 0 && !target_is_dir {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::NOT_DIRECTORY, 0, &[]);
                }
                if target_is_dir && req.flags & flags::DIRECTORY == 0 && !path.is_empty() {
                    sys::handle_close(ep);
                    return self.send(rq, txid, status::IS_DIRECTORY, 0, &[]);
                }
                let account = self
                    .core
                    .account_of(key)
                    .expect("a live connection has an account");
                if let Err(e) = self.core.try_add_conn(
                    ep,
                    account,
                    Conn {
                        node: target,
                        rights: req.rights,
                    },
                ) {
                    sys::handle_close(ep);
                    let st = match e {
                        svc::Refuse::NoMemory => rt::abi::status::Status::NoMemory.code(),
                        svc::Refuse::Quota => status::QUOTA,
                        _ => status::BAD_REQUEST,
                    };
                    return self.send(rq, txid, st, 0, &[]);
                }
                self.send(rq, txid, 0, if target_is_dir { 2 } else { 1 }, &[]);
            }
            op::READDIR => {
                if !need(pr::ENUMERATE) {
                    return self.send(rq, txid, denied, 0, &[]);
                }
                // (at most three names: a page of entries in the framing of the protocol, `kind, id, name_len, name`, built a name at a time)
                let names = self.names();
                let mut list: [&[u8]; 3] = [b""; 3];
                for (slot, (n, _)) in list.iter_mut().zip(names) {
                    *slot = n;
                }
                let page = file::dir_page(req.b);
                let mut out = falloc::FVec::new();
                let mut count = 0u64;
                if let Some(from) = proto::procfs::static_from(&list[..names.len()], req.payload) {
                    for name in &list[from..names.len()] {
                        match file::push_entry(&mut out, page, false, false, 0, name) {
                            Err(_) => {
                                return self.send(
                                    rq,
                                    txid,
                                    rt::abi::status::Status::NoMemory.code(),
                                    0,
                                    &[],
                                )
                            }
                            Ok(false) => break,
                            Ok(true) => count += 1,
                        }
                    }
                }
                self.send(rq, txid, 0, count, &out);
            }
            op::STAT | op::FSTAT => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[]);
                }
                let target = if req.op == op::FSTAT || req.payload.is_empty() {
                    Some(node)
                } else {
                    self.names()
                        .iter()
                        .find(|(n, _)| *n == req.payload)
                        .map(|&(_, n)| n)
                };
                let Some(t) = target else {
                    return self.send(rq, txid, status::NOT_FOUND, 0, &[]);
                };
                let info = file::StatInfo {
                    kind: if t == Node::Root { 2 } else { 1 },
                    size: 0,
                    mtime: 0,
                    mode: if t == Node::Root { 0o755 } else { 0o666 },
                    uid: file::ABSENT,
                    gid: file::ABSENT,
                    // (this server's nodes carry no id: a client names them by path)
                    ino: 0,
                    dev: 0,
                };
                self.send(rq, txid, 0, 0, &info.to_bytes());
            }
            op::GETSIZE => self.send(rq, txid, 0, 0, &[]),
            op::SETSIZE => {
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[]);
                }
                self.send(rq, txid, 0, 0, &[]);
            }
            op::READ => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[]);
                }
                let len = req.b as usize;
                if len > file::MAX_IO {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
                }
                match node {
                    Node::Null => self.send(rq, txid, 0, 0, &[]),
                    Node::Zero => {
                        let Ok(mut z) = FVec::try_with_capacity(len) else {
                            return self.send(
                                rq,
                                txid,
                                rt::abi::status::Status::NoMemory.code(),
                                0,
                                &[],
                            );
                        };
                        z.try_resize(len, 0).reserved();
                        self.send(rq, txid, 0, len as u64, &z);
                    }
                    Node::Urandom if len == 0 => self.send(rq, txid, 0, 0, &[]),
                    Node::Urandom => {
                        let Ok(bytes) = FVec::try_with_capacity(len) else {
                            return self.send(
                                rq,
                                txid,
                                rt::abi::status::Status::NoMemory.code(),
                                0,
                                &[],
                            );
                        };
                        self.core.park(key);
                        self.ask_random(
                            Fill {
                                rq,
                                txid,
                                len,
                                bytes,
                                charge: None,
                            },
                            true,
                        );
                    }
                    Node::Root => self.send(rq, txid, status::IS_DIRECTORY, 0, &[]),
                }
            }
            op::WRITE => {
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[]);
                }
                // everything written to a device file here is accepted and dropped
                match node {
                    Node::Null | Node::Zero => {
                        self.send(rq, txid, 0, req.payload.len() as u64, &[])
                    }
                    _ => self.send(rq, txid, denied, 0, &[]),
                }
            }
            _ => {
                close_ep(ep);
                self.send(rq, txid, status::BAD_REQUEST, 0, &[]);
            }
        }
    }

    fn closed(&mut self, _conn: Conn) {}

    fn backend(&mut self, _key: u64) {
        while let Some(e) = self.random.as_mut().and_then(|r| r.next()) {
            self.filled(e);
        }
        self.pump();
        // (the backend stays, dead: `urandom` stays in the directory and its reads fail)
        if self.random.as_ref().is_some_and(|r| r.is_dead()) {
            self.core.unwatch_backend(RANDOM_KEY);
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
    let Some(root_ch) = env.handle(Role::ServiceFs) else {
        return 3;
    };
    // `urandom` exists only if the view has the random service and it answers. The open returns at once and the registry holds it until `rngd`
    // publishes (OD420); the one first call below, which asks for a byte, has a deadline of devd's own, 300 ms (the service is optional here: devd
    // does not wait for it, and a generator that is not up by then leaves no `urandom`). Any answer, a refusal for want of a seed included, shows it is there.
    let random = env.handle(Role::ServiceRegistry).and_then(|h| {
        let mut v = rt::fs::Fs::new(h);
        let r = rt::random::Random::connect(&mut v).ok()?;
        let mut b: Backend<Fill> =
            Backend::new(r.into_channel(), RANDOM_DEPTH, 8 + proto::random::MAX_READ)
                .or_abort("the random backend");
        match b.call_until(
            |id| proto::random::encode_read(id, 1),
            sys::clock_get() + 300,
        ) {
            Ok(_) => Some(b),
            Err(_) => {
                sys::handle_close(b.channel());
                None
            }
        }
    });
    let p = sys::port_create();
    if p.status != 0 {
        return 4;
    }
    let mut d = Devd {
        core: Core::new(
            p.a1 as u64,
            POOL,
            file::MAX_MESSAGE,
            1,
            30_000,
            rt::service::Frame::File,
        ),
        random,
        waiting: WaitQueue::new(),
    };
    if d.core
        .add_conn(
            root_ch,
            svc::ROOT,
            Conn {
                node: Node::Root,
                rights: pr::ALL,
            },
        )
        .is_none()
    {
        return 5;
    }
    if let Some(ch) = d.random.as_ref().map(|r| r.channel()) {
        if !d.core.watch_backend(ch, RANDOM_KEY) {
            return 6;
        }
    }
    service::run(&mut d)
}
