//! Reading the startup message (S4-SPEC section 5) from the bootstrap channel.

extern crate alloc;

use crate::{sys, BOOTSTRAP};
use abi::limits::{MAX_MSG_BYTES, MAX_MSG_HANDLES};
use abi::rights::Rights;
use abi::signals;
use abi::status::Status;
use alloc::vec::Vec;
use proto::startup::{Encoded, Head, Role, Startup, StartupError};

/// What a program was started with.
#[derive(Debug)]
pub struct Env {
    pub startup: Startup,
    /// The handles that arrived with the message; the startup message's indices refer here.
    pub handles: Vec<u64>,
    /// The value the strings' VMO's handle had (LLIM3), closed once read: a test asks the kernel whether it still stands.
    pub strings_closed: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EnvError {
    /// The bootstrap channel closed before a message arrived.
    NoMessage,
    /// The message could not be read (too large for the buffers, or a syscall error).
    Read(i32),
    Bad(StartupError),
}

/// Exit code of a program whose startup message was malformed (S4-SPEC section 5).
pub const EXIT_BAD_STARTUP: i32 = -2001;
/// Exit code of a program that never got one.
pub const EXIT_NO_STARTUP: i32 = -2002;

impl Env {
    /// The handle with `role`.
    pub fn handle(&self, role: Role) -> Option<u64> {
        let i = self.startup.handle_of(role)?;
        self.handles.get(i as usize).copied()
    }

    /// The value of the environment entry `NAME=value` (the first match).
    pub fn var(&self, name: &[u8]) -> Option<&[u8]> {
        self.startup.env.iter().find_map(|e| {
            let rest = e.strip_prefix(name)?;
            rest.strip_prefix(b"=")
        })
    }

    /// The handle of the namespace entry with this prefix (`b"."`, `b"/"`, or an absolute path such as `b"/svc"`).
    pub fn namespace(&self, prefix: &[u8]) -> Option<u64> {
        let (_, i) = self.startup.namespace.iter().find(|(p, _)| p == prefix)?;
        self.handles.get(*i as usize).copied()
    }
}

/// Is `h` a VMO a read of `len` bytes cannot wait on (LLIM3): an INSPECT handle of a VMO of at least `len` bytes whose own pages are all
/// committed (a frame each now), so `vmo_read` finds every page and asks no pager. A pager's VMO that nobody has supplied, a RESERVE one nothing was
/// committed in, and a child (its pages are its ancestor's) are refused: a refusal is a plain failure, a server never waits on its client (the shell
/// reads a request's strings with its own thread). A pager that supplies the pages first and takes them back is the one case left, a drop the
/// reclaimer makes of a clean page (a page of the sender's own VMO that went out on swap is not counted either, and its sender is refused: the record
/// has no swapped count to tell it from one never committed): the read then waits for the pager as any read of a pager's VMO does, and ends when the pager answers or dies.
pub fn plain_committed_vmo(h: u64, len: usize) -> bool {
    let Ok(b) = sys::handle_basic(h) else {
        return false;
    };
    if b.kind != abi::info::kind::VMO
        || !Rights(b.rights as u32).contains(Rights::INSPECT.union(Rights::READ))
    {
        return false;
    }
    let Ok(v) = sys::vmo_record(h) else {
        return false;
    };
    // (every page of the VMO, not only the first `len` bytes: `committed_pages` counts the whole VMO, so a pager's VMO with its far pages supplied would pass
    // a count against `len`; and a VMO of exactly the pages `len` needs, as every sender makes it)
    let pages = v.size.div_ceil(4096);
    v.size >= len as u64 && pages == (len as u64).div_ceil(4096) && v.committed_pages >= pages
}

/// Read the strings of a split startup message from the VMO at handle `at` (LLIM3): check it is a VMO, copy exactly `len` bytes (one copy: a sender that
/// keeps a writable handle can change only what its own child reads, and the child validates its copy), close the handle and put 0 in its slot.
fn take_block(handles: &mut [u64], at: usize, len: usize) -> Result<Vec<u8>, StartupError> {
    let h = handles[at];
    let is_vmo = plain_committed_vmo(h, len);
    let mut block: Vec<u8> = Vec::new();
    if !is_vmo || block.try_reserve_exact(len).is_err() {
        return Err(StartupError::BadIndex);
    }
    block.resize(len, 0);
    let r = sys::vmo_read_all(h, 0, &mut block);
    sys::handle_close(h);
    handles[at] = 0;
    if r != 0 {
        return Err(StartupError::Truncated);
    }
    Ok(block)
}

/// Block until the startup message arrives, read it, and validate it. Closes every handle
/// that came with a message it refuses, so a bad parent cannot leak handles into us. A message whose strings are in a VMO is read in full and its handle
/// closed (its slot in [`Env::handles`] is 0: the indices stay stable).
pub fn read() -> Result<Env, EnvError> {
    loop {
        let mut bytes = alloc::vec![0u8; MAX_MSG_BYTES];
        let mut handles = [0u64; MAX_MSG_HANDLES];
        let r = sys::channel_read(
            BOOTSTRAP,
            bytes.as_mut_ptr(),
            bytes.len(),
            handles.as_mut_ptr(),
            handles.len(),
        );
        if r.status == 0 {
            let (nb, nh) = (r.a1, r.a2);
            let mut hs: Vec<u64> = handles[..nh].to_vec();
            let mut strings_closed = None;
            let decoded = Startup::decode_head(&bytes[..nb], nh).and_then(|head: Head| match head
                .strings_handle
            {
                None => head.with_strings(&bytes[head.head_len..nb]),
                Some(at) => {
                    strings_closed = hs.get(at as usize).copied();
                    let block = take_block(&mut hs, at as usize, head.strings_len)?;
                    head.with_strings(&block)
                }
            });
            return match decoded {
                Ok(startup) => {
                    let env = Env {
                        startup,
                        handles: hs,
                        strings_closed,
                    };
                    // (HD4: a program started with a debug resource prints with it)
                    if let Some(h) = env.handle(Role::Debug) {
                        crate::debug::set(h);
                    }
                    Ok(env)
                }
                Err(e) => {
                    for h in hs {
                        if h != 0 {
                            sys::handle_close(h);
                        }
                    }
                    Err(EnvError::Bad(e))
                }
            };
        }
        match r.status() {
            // (AC6: nothing was taken: read again)
            Some(Status::Retry) => {}
            Some(Status::ShouldWait) => {
                let w = sys::object_wait(
                    BOOTSTRAP,
                    signals::READABLE | signals::PEER_CLOSED,
                    u64::MAX,
                );
                if w.status != 0 {
                    // e.g. no WAIT right: fail instead of spinning
                    return Err(EnvError::Read(w.status));
                }
                let seen = w.a1 as u32;
                if seen & signals::READABLE == 0 && seen & signals::PEER_CLOSED != 0 {
                    return Err(EnvError::NoMessage);
                }
            }
            Some(Status::PeerClosed) => return Err(EnvError::NoMessage),
            _ => return Err(EnvError::Read(r.status as i32)),
        }
    }
}

/// Build the message and handles that start a program with `startup` (LLIM3): `handles` are the handles the message's namespace entries and roles name,
/// in index order. Strings over [`proto::startup::INLINE_STRINGS`] go in a VMO (read and transfer only), made here and appended as the last handle; it is
/// charged to `job` (0: the caller's own job; a handle with MANAGE: the new program's), so a program's arguments are charged to the program that has them.
/// Every builder of a message that carries a program's arguments calls this. On error `handles` are not touched (the caller still owns them) and nothing
/// is left behind; the error is a status (a `proto::startup` refusal is `INVALID_ARGS`, `-4`).
pub fn pack(startup: &Startup, handles: Vec<u64>, job: u64) -> Result<(Vec<u8>, Vec<u64>), i32> {
    let enc = startup
        .encode_with_handles(handles.len())
        .map_err(|_| Status::InvalidArgs.code())?;
    match enc {
        Encoded::Inline(bytes) => Ok((bytes, handles)),
        Encoded::Split { head, strings } => {
            let v = sys::vmo_create_bytes(strings.len() as u64, job, 0);
            if v.status != 0 {
                return Err(v.status);
            }
            let vmo = v.a1 as u64;
            let w = sys::vmo_write_all(vmo, 0, &strings);
            if w != 0 {
                sys::handle_close(vmo);
                return Err(w);
            }
            let d =
                sys::handle_duplicate(vmo, Rights::READ.0 | Rights::TRANSFER.0 | Rights::INSPECT.0);
            sys::handle_close(vmo);
            if d.status != 0 {
                return Err(d.status);
            }
            let mut hs = handles;
            hs.push(d.a1 as u64);
            Ok((head, hs))
        }
    }
}
