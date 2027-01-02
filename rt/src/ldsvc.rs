//! The loader service (`proto::ldsvc`, DL1) in a program: asking one, and the one that serves the libraries of a **boot image**'s table (`lib/<name>`),
//! which `init` runs in early boot (DL8). `memfsd` serves its `/lib` with `fileserver`'s (`Server::add_loader`).
//!
//! Nothing here waits for a time: a service answers at once ([`proto::ldsvc::answer`] has no way to wait), so a request is a `channel_call` with no deadline,
//! which ends with the reply or with the service.

use crate::abi::rights::{Rights, VmoRights};
use crate::abi::status::Status;
use crate::service::{self, Core, Req, Service};
use crate::sys;
use falloc::{FMap, FVec, Reserved};
use proto::ldsvc::{self, Image, Libraries, Reply, Request};

/// Ask the service on `ch` for `request`, with the handles it carries (`send`, consumed): the reply, and the handle that came with it (0: none). `Err`: the
/// kernel's status, or BAD_STATE for a reply that is none.
pub fn ask(ch: u64, request: Request<'_>, send: &[u64]) -> Result<(Reply, u64), i32> {
    /// (a call's reply is matched by the kernel: the number is only echoed)
    const TXID: u32 = 1;
    let mut msg = FVec::new();
    if request.encode_into(&mut msg, TXID).is_err() {
        close_all(send);
        return Err(Status::NoMemory.code());
    }
    let mut rep = [0u8; ldsvc::REPLY_LEN];
    let mut got = [0u64; 1];
    let mut called = crate::rpc::call(ch, &msg, send, &mut rep, &mut got, u64::MAX);
    // (a kept call, an interrupted one or a reply that could not be copied out, sends nothing when waited for again)
    if let Err(crate::rpc::CallError::Interrupted(id) | crate::rpc::CallError::Kept(_, id)) = called
    {
        called = crate::rpc::resume(ch, id, &mut rep, &mut got, u64::MAX);
    }
    let (n, handles) = match called {
        Ok(r) => r,
        Err(e) => {
            // (still ours if the request did not go, and names nothing if it went: closing is right either way)
            close_all(send);
            return Err(e.status());
        }
    };
    let came = if handles == 0 { 0 } else { got[0] };
    let reply = rep
        .get(..n)
        .and_then(|b| ldsvc::decode_reply(b, TXID, request, handles));
    match reply {
        Some(r) => Ok((r, came)),
        None => {
            if came != 0 {
                sys::handle_close(came);
            }
            Err(Status::BadState.code())
        }
    }
}

fn close_all(handles: &[u64]) {
    for &h in handles {
        sys::handle_close(h);
    }
}

/// A new channel of the service on `ch`, for a program this process starts: made by the asker, charged to `job` (the program's; 0: this process's), so that
/// the service's table has nothing to give away (OD528).
pub fn clone_of(ch: u64, job: u64) -> Result<u64, i32> {
    let c = sys::channel_create_in(job);
    if c.status != 0 {
        return Err(c.status);
    }
    let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
    let refused = match ask(ch, Request::Clone, &[theirs]) {
        Ok((r, _)) if r.status == ldsvc::status::OK => return Ok(mine),
        Ok((r, _)) if r.status == ldsvc::status::NO_MEMORY => Status::NoMemory.code(),
        Ok(_) => Status::BadState.code(),
        Err(s) => s,
    };
    sys::handle_close(mine);
    Err(refused)
}

// ---- the service over a boot image ----

/// The rights of a library's handle: read it and its size, map it (to execute, if the image's handle may), and pass it on. Never a right that changes it.
fn library_rights() -> u32 {
    Rights::READ.0
        | VmoRights::MAP.bits()
        | VmoRights::EXECUTE.bits()
        | Rights::DUPLICATE.0
        | Rights::TRANSFER.0
        | Rights::INSPECT.0
}

/// A reply the client has no room for is kept this long (ticks) before the connection is dropped (the runtime's policy for every service).
const HOLD_TIMEOUT: u64 = 30_000;

/// The libraries of a boot image: a **read-only child of each library's extent**, made at its first `Load` and kept, so that a program is handed that library
/// and no more of the image (the pages are the image's own: nothing is copied).
struct BootImage {
    image: u64,
    /// By the entry's offset in the image.
    children: FMap<u64, u64>,
}

impl BootImage {
    fn child(&mut self, offset: u64, len: u64) -> Result<u64, i32> {
        if let Some(&c) = self.children.get(&offset) {
            return Ok(c);
        }
        let no_memory = ldsvc::status::NO_MEMORY;
        self.children.reserve(1).map_err(|_| no_memory)?;
        let made =
            sys::vmo_create_child(self.image, offset, len, 0, crate::abi::child_flags::PRIVATE);
        if made.status != 0 {
            return Err(no_memory);
        }
        let child = made.a1 as u64;
        let had = sys::handle_basic(child).map_or(0, |b| b.rights as u32);
        let r = sys::handle_replace(child, had & library_rights());
        if r.status != 0 {
            sys::handle_close(child);
            return Err(no_memory);
        }
        let child = r.a1 as u64;
        // (room was made above: this cannot refuse)
        self.children
            .insert_reserved(offset, child)
            .map(drop)
            .reserved();
        Ok(child)
    }
}

struct BootService {
    core: Core<()>,
    libraries: BootImage,
}

/// One request's view of the service.
struct Asked<'a> {
    service: &'a mut BootService,
    key: u64,
}

impl Libraries for Asked<'_> {
    fn load(&mut self, name: &[u8]) -> Result<Image, i32> {
        let libraries = &mut self.service.libraries;
        let no_memory = ldsvc::status::NO_MEMORY;
        // (the table is read for each request: a library is loaded a few times in a boot, and nothing of it is kept between them)
        let table = crate::spawn::boot_entries(libraries.image).ok_or(no_memory)?;
        let entries = table.entries().ok_or(no_memory)?;
        let e = entries
            .iter()
            .find(|e| e.name.strip_prefix(b"lib/") == Some(name))
            .filter(|e| e.size != 0)
            .ok_or(ldsvc::status::NOT_FOUND)?;
        let (offset, len) = (u64::from(e.offset), u64::from(e.size));
        let child = libraries.child(offset, len)?;
        let d = sys::handle_duplicate(child, Rights::SAME.0);
        if d.status != 0 {
            return Err(no_memory);
        }
        Ok(Image {
            handle: d.a1 as u64,
            offset: 0,
            len,
        })
    }

    fn connect(&mut self, end: u64) -> Result<(), i32> {
        let core = &mut self.service.core;
        let added = core
            .account_of(self.key)
            .filter(|&a| core.admit(a).is_ok())
            .map(|a| core.try_add_conn(end, a, ()));
        match added {
            Some(Ok(_)) => Ok(()),
            refused => {
                sys::handle_close(end);
                Err(match refused {
                    Some(Err(svc::Refuse::Invalid)) => ldsvc::status::BAD_REQUEST,
                    _ => ldsvc::status::NO_MEMORY,
                })
            }
        }
    }

    fn close(&mut self, handle: u64) {
        sys::handle_close(handle);
    }
}

impl Service for BootService {
    type Conn = ();

    fn core(&mut self) -> &mut Core<()> {
        &mut self.core
    }

    fn request(&mut self, rq: Req, msg: &[u8], handles: &[u64]) {
        let mut asked = Asked {
            service: self,
            key: rq.key,
        };
        match ldsvc::answer(&mut asked, msg, handles.first().copied()) {
            Some(a) => {
                let _ = self.core.reply_copy(rq, &a.bytes, a.handle);
            }
            None => self.core.close_conn(rq.key),
        }
    }

    fn closed(&mut self, _conn: ()) {}
}

/// Serve the libraries of the boot image in `image` (a VMO handle, READ and DUPLICATE at least, EXECUTE for a library to be mapped as code) on the channel `ch`
/// and every channel cloned from it, until the last of them is closed. Both handles are the service's from here. The exit code of the service loop, or
/// the status that kept it from starting.
pub fn serve_boot_image(image: u64, ch: u64) -> i32 {
    let p = sys::port_create();
    if p.status != 0 {
        close_all(&[image, ch]);
        return p.status;
    }
    let mut service = BootService {
        core: Core::new(
            p.a1 as u64,
            svc::Limits::NONE,
            ldsvc::MAX_REQUEST,
            1,
            HOLD_TIMEOUT,
            service::Frame::File,
        ),
        libraries: BootImage {
            image,
            children: FMap::new(),
        },
    };
    if service.core.add_conn(ch, svc::ROOT, ()).is_none() {
        close_all(&[image, ch, p.a1 as u64]);
        return Status::InvalidArgs.code();
    }
    let code = service::run(&mut service);
    for &child in service.libraries.children.values() {
        sys::handle_close(child);
    }
    sys::handle_close(image);
    sys::handle_close(p.a1 as u64);
    code
}
