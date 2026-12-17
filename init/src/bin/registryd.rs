//! The service registry (slice SD, SD-SPEC.md, OD97): the directory `/svc`. It serves the file protocol as a
//! directory: `Readdir` lists the names a connection's **view** allows, `Open(name)+endpoint` forwards the
//! client's endpoint to the service's **listener** channel, `Publish`/`Unpublish` (the `PUBLISH` right) manage
//! names, `View` makes a narrower connection. A listener that closes makes its entry **stale**: clients then get
//! `UNAVAILABLE` until the service republishes. The registry never sees a conversation, only the first message
//! of each connection.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::rc::Rc;
use alloc::vec::Vec;
use proto::file::{self, op, rights as pr, status};
use proto::startup::Role;
use rt::abi::signals;
use rt::abi::status::Status;
use rt::service::{self, Core, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::{AccountId, Directory, Lookup, Room, View};

/// The registry's total pool (OD84): connections (clients, views, and the published listeners' own slots are
/// not connections) and held bytes.
const POOL: svc::Limits = svc::Limits::NONE;
const HOLD_TIMEOUT: u64 = 30_000;
/// Port keys with this bit set are listeners the registry watches (the runtime's connection keys count up
/// from 1 and never reach it).
const LISTENER_KEY: u64 = 1 << 63;
// (A listener's port key is the tag OR the listener's handle: a 64-bit handle has bit 63 clear until its slot has been reused 2^39 times, about 17 years
// at a million reuses a second (KERNEL-V1-SPEC 3.2), so the two do not meet.)

struct Conn {
    /// Shared, not copied: a request takes a count of it (the view may hold thousands of names).
    view: Rc<View>,
    rights: u32,
    /// The account charged for the view's names and what it was charged (held bytes, QDEF3); `closed` credits it.
    account: AccountId,
    view_bytes: u32,
}

struct Registry {
    core: Core<Conn>,
    /// name -> the listener channel handle
    dir: Directory<u64>,
}

fn encode_reply(txid: u32, status: i32, a: u64, payload: &[u8]) -> Option<Vec<u8>> {
    file::Reply {
        txid,
        status,
        a,
        payload,
    }
    .try_encode()?
    .ok()
}

impl Registry {
    fn send(&mut self, key: u64, txid: u32, status: i32, a: u64, payload: &[u8]) {
        match encode_reply(txid, status, a, payload) {
            Some(bytes) => {
                let _ = self.core.send(key, bytes, None);
            }
            // (out of memory for a reply: a short NO_MEMORY, a header alone, and the connection lives)
            None if !payload.is_empty() => {
                self.send(key, txid, rt::abi::status::Status::NoMemory.code(), 0, &[])
            }
            None => self.core.close_conn(key),
        }
    }

    fn drop_listener(&self, h: u64) {
        sys::port_unbind(self.core.port(), LISTENER_KEY | h);
        sys::handle_close(h);
    }

    /// A new connection to this registry for `endpoint`, with `view` and `rights`, charged to the account of
    /// `from`. An error if the runtime refuses it (not a channel, the account full, the heap): the handle stays the caller's.
    fn add(
        &mut self,
        from: u64,
        endpoint: u64,
        view: Rc<View>,
        rights: u32,
    ) -> Result<u64, svc::Refuse> {
        let account = self.core.account_of(from).ok_or(svc::Refuse::NoSuchConn)?;
        // the view's names are held for the connection that asked for them: charged to its account, and given back when the
        // connection that owns the view ends (or here, if it cannot be made)
        let view_bytes = view.bytes();
        if view_bytes != 0 {
            self.core.accounts().can_charge_held(account, view_bytes)?;
            if !service::HeapRoom.room(view_bytes as usize) {
                return Err(svc::Refuse::NoMemory);
            }
            self.core.accounts().charge_held(account, view_bytes)?;
        }
        let r = self.core.try_add_conn(
            endpoint,
            account,
            Conn {
                view,
                rights,
                account,
                view_bytes,
            },
        );
        if r.is_err() && view_bytes != 0 {
            self.core.release_held(account, view_bytes);
        }
        r
    }

    /// A name went away (unpublished or replaced): close its listener, and end its payer's account if the name was all that kept it.
    fn name_gone(&mut self, gone: svc::Gone<u64>) {
        self.drop_listener(gone.listener);
        self.core.reap_account(gone.payer);
    }
}

impl Service for Registry {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    /// The id a retry of a request is looked up by (OD189, `docs/reference/REQUEST-IDS.md`).
    fn request_key(&mut self, _key: u64, msg: &[u8]) -> Option<proto::retry::Key> {
        proto::file::request_key(msg)
    }

    fn closed(&mut self, conn: Conn) {
        if conn.view_bytes != 0 {
            self.core.release_held(conn.account, conn.view_bytes);
        }
    }

    /// A listener closed: its name goes stale (the entry stays, so a restart can replace it).
    fn other_event(&mut self, key: u64, observed: u32) {
        if key & LISTENER_KEY == 0 || observed & signals::PEER_CLOSED == 0 {
            return;
        }
        let h = key & !LISTENER_KEY;
        self.dir.mark_stale_listener(h);
        // (stop watching: the closed channel would fire again at once)
        sys::port_unbind(self.core.port(), key);
    }

    fn request(&mut self, key: u64, msg: &[u8], hs: &[u64]) {
        let close_all = |hs: &[u64]| {
            for &h in hs {
                sys::handle_close(h);
            }
        };
        let endpoint = (hs.len() == 1).then(|| hs[0]);
        let Ok(req) = file::decode_request(msg) else {
            close_all(hs);
            match file::peek_txid(msg) {
                Some(t) => self.send(key, t, status::BAD_REQUEST, 0, &[]),
                None => self.core.close_conn(key),
            }
            return;
        };
        let txid = req.txid;
        let want = op::handles(req.op);
        if want.is_none() || want != Some(hs.len()) {
            close_all(hs);
            return self.send(key, txid, status::BAD_REQUEST, 0, &[]);
        }
        let denied = Status::AccessDenied.code();
        let (view, rights) = {
            let c = self
                .core
                .conn(key)
                .expect("a request came from a live connection");
            (Rc::clone(&c.view), c.rights)
        };
        match req.op {
            op::OPEN => {
                let ep = endpoint.expect("OPEN carries one handle");
                if rights & pr::READ == 0 || req.rights & !rights != 0 {
                    sys::handle_close(ep);
                    return self.send(key, txid, denied, 0, &[]);
                }
                let Ok(name) = core::str::from_utf8(req.payload).map(|s| s.as_bytes()) else {
                    sys::handle_close(ep);
                    return self.send(key, txid, status::BAD_REQUEST, 0, &[]);
                };
                let listener = match self.dir.lookup(&view, name) {
                    Ok(l) => *l,
                    Err(Lookup::NotFound) => {
                        sys::handle_close(ep);
                        return self.send(key, txid, status::NOT_FOUND, 0, &[]);
                    }
                    Err(Lookup::Unavailable) => {
                        sys::handle_close(ep);
                        return self.send(key, txid, status::UNAVAILABLE, 0, &[]);
                    }
                };
                // forward the client's request, with its endpoint, to the service: an Open with an empty path
                let fwd = file::Request {
                    txid: 0,
                    op: op::OPEN,
                    flags: req.flags,
                    rights: req.rights,
                    a: 0,
                    b: 0,
                    payload: &[],
                }
                .encode();
                let Ok(bytes) = fwd else {
                    sys::handle_close(ep);
                    return self.send(key, txid, status::BAD_REQUEST, 0, &[]);
                };
                let hs1 = [ep];
                let r = sys::channel_write(listener, bytes.as_ptr(), bytes.len(), hs1.as_ptr(), 1);
                match r.status() {
                    Some(Status::Ok) => self.send(key, txid, 0, 1, &[]),
                    Some(Status::PeerClosed) => {
                        // the service is gone: its name goes stale and the client may retry later
                        sys::handle_close(ep);
                        self.dir.mark_stale(name);
                        self.send(key, txid, status::UNAVAILABLE, 0, &[]);
                    }
                    _ => {
                        // the listener's queue is full (or out of memory): nothing is queued here
                        sys::handle_close(ep);
                        self.send(key, txid, status::UNAVAILABLE, 0, &[]);
                    }
                }
            }
            op::READDIR => {
                if rights & pr::ENUMERATE == 0 {
                    return self.send(key, txid, denied, 0, &[]);
                }
                let after = req.payload;
                // (built entry by entry into one buffer: a heap that cannot hold the page is NO_MEMORY, and the connection lives)
                let page = file::dir_page(req.b);
                let (mut out, mut n, mut refused) = (Vec::new(), 0u64, false);
                self.dir
                    .visit_after(&view, after, 128, &mut |name| match file::push_entry(
                        &mut out,
                        page,
                        false,
                        false,
                        name,
                        &mut proto::reserve_exact,
                    ) {
                        None => {
                            refused = true;
                            false
                        }
                        Some(false) => false,
                        Some(true) => {
                            n += 1;
                            true
                        }
                    });
                if refused {
                    return self.send(key, txid, Status::NoMemory.code(), 0, &[]);
                }
                self.send(key, txid, 0, n, &out);
            }
            op::CLONE => {
                let ep = endpoint.expect("CLONE carries one handle");
                if req.rights & !rights != 0 {
                    sys::handle_close(ep);
                    return self.send(key, txid, denied, 0, &[]);
                }
                match self.add(key, ep, view, req.rights) {
                    Ok(_) => self.send(key, txid, 0, 2, &[]),
                    Err(e) => {
                        sys::handle_close(ep);
                        let st = match e {
                            svc::Refuse::NoMemory => Status::NoMemory.code(),
                            _ => status::QUOTA,
                        };
                        self.send(key, txid, st, 0, &[]);
                    }
                }
            }
            op::VIEW => {
                let ep = endpoint.expect("VIEW carries one handle");
                if req.rights & !rights != 0 {
                    sys::handle_close(ep);
                    return self.send(key, txid, denied, 0, &[]);
                }
                // (the list of names is a pointer and a length each: built with `try_reserve`, and a heap that cannot hold it is NO_MEMORY)
                let mut names: Vec<&[u8]> = Vec::new();
                if !req.payload.is_empty() {
                    let count = req.payload.iter().filter(|&&b| b == 0).count() + 1;
                    if names.try_reserve_exact(count).is_err() {
                        sys::handle_close(ep);
                        return self.send(key, txid, Status::NoMemory.code(), 0, &[]);
                    }
                    names.extend(req.payload.split(|&b| b == 0));
                }
                let narrower = match view.restrict_in(&names, &mut service::HeapRoom) {
                    Ok(v) => Rc::new(v),
                    Err(e) => {
                        sys::handle_close(ep);
                        // a name that is not allowed (or not valid): a view cannot grant more than its parent
                        let st = if e == svc::Refuse::NoMemory {
                            Status::NoMemory.code()
                        } else {
                            status::BAD_REQUEST
                        };
                        return self.send(key, txid, st, 0, &[]);
                    }
                };
                match self.add(key, ep, narrower, req.rights) {
                    Ok(_) => self.send(key, txid, 0, 2, &[]),
                    Err(e) => {
                        sys::handle_close(ep);
                        let st = match e {
                            svc::Refuse::NoMemory => Status::NoMemory.code(),
                            _ => status::QUOTA,
                        };
                        self.send(key, txid, st, 0, &[]);
                    }
                }
            }
            op::PUBLISH => {
                let ep = endpoint.expect("PUBLISH carries one handle");
                if rights & pr::PUBLISH == 0 {
                    sys::handle_close(ep);
                    return self.send(key, txid, denied, 0, &[]);
                }
                if !svc::directory::valid_name(req.payload) {
                    sys::handle_close(ep);
                    return self.send(key, txid, status::BAD_REQUEST, 0, &[]);
                }
                // the listener must be something we can watch for closing (a channel end)
                let probe =
                    sys::channel_read(ep, core::ptr::null_mut(), 0, core::ptr::null_mut(), 0);
                if matches!(
                    probe.status(),
                    Some(Status::WrongType) | Some(Status::AccessDenied) | Some(Status::BadHandle)
                ) || sys::port_bind(
                    self.core.port(),
                    ep,
                    signals::PEER_CLOSED,
                    LISTENER_KEY | ep,
                )
                .status
                    != 0
                {
                    sys::handle_close(ep);
                    return self.send(key, txid, status::BAD_REQUEST, 0, &[]);
                }
                let payer = self
                    .core
                    .account_of(key)
                    .expect("a request came from a live connection");
                match self.dir.publish(
                    req.payload,
                    ep,
                    payer,
                    self.core.accounts(),
                    &mut service::HeapRoom,
                ) {
                    Ok(old) => {
                        if let Some(o) = old {
                            self.name_gone(o);
                        }
                        self.send(key, txid, 0, 0, &[]);
                    }
                    Err(e) => {
                        sys::port_unbind(self.core.port(), LISTENER_KEY | ep);
                        sys::handle_close(ep);
                        let st = match e {
                            svc::Refuse::Quota => status::QUOTA,
                            svc::Refuse::NoMemory => Status::NoMemory.code(),
                            _ => status::EXISTS,
                        };
                        self.send(key, txid, st, 0, &[]);
                    }
                }
            }
            op::UNPUBLISH => {
                if rights & pr::PUBLISH == 0 {
                    return self.send(key, txid, denied, 0, &[]);
                }
                match self.dir.unpublish(req.payload, self.core.accounts()) {
                    Some(g) => {
                        self.name_gone(g);
                        self.send(key, txid, 0, 0, &[]);
                    }
                    None => self.send(key, txid, status::NOT_FOUND, 0, &[]),
                }
            }
            _ => {
                close_all(hs);
                self.send(key, txid, status::BAD_REQUEST, 0, &[]);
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
        core: Core::new(p.a1 as u64, POOL, file::MAX_MESSAGE, 1, HOLD_TIMEOUT),
        dir: Directory::new(),
    };
    // the service channel is the full directory connection, with every right
    if reg
        .core
        .add_conn(
            root_ch,
            svc::ROOT,
            Conn {
                view: Rc::new(View::all()),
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
