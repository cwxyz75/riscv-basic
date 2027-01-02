//! Reading the startup message (S4-SPEC section 5) from the bootstrap channel.

use crate::sys;
#[cfg(not(feature = "system"))]
use crate::BOOTSTRAP;
#[cfg(not(feature = "system"))]
use abi::limits::{MAX_MSG_BYTES, MAX_MSG_HANDLES};
use abi::rights::Rights;
#[cfg(not(feature = "system"))]
use abi::signals;
use abi::status::Status;
use falloc::FVec;
#[cfg(not(feature = "system"))]
use proto::startup::Head;
use proto::startup::{Encoded, Role, Startup, StartupError};

/// What a program was started with.
/// (`repr(C)`: a dynamic program of the system set is handed the library's own value, DL8.)
#[repr(C)]
#[derive(Debug)]
pub struct Env {
    pub startup: Startup,
    /// The handles that arrived with the message; the startup message's indices refer here.
    pub handles: FVec<u64>,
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

    /// The handle of the namespace entry with this prefix (`b"/"`, or an absolute path such as `b"/svc"`).
    pub fn namespace(&self, prefix: &[u8]) -> Option<u64> {
        let (_, i) = self.startup.namespace.iter().find(|(p, _)| p == prefix)?;
        self.handles.get(*i as usize).copied()
    }
}

/// Read the strings of a split startup message from the VMO at handle `at` (LLIM3): check it is a VMO, copy exactly `len` bytes (one copy: a sender that
/// keeps a writable handle can change only what its own child reads, and the child validates its copy), close the handle and put 0 in its slot.
#[cfg(not(feature = "system"))]
fn take_block(handles: &mut [u64], at: usize, len: usize) -> Result<FVec<u8>, StartupError> {
    let h = handles[at];
    // (T377: a VMO is legal tender, whatever backs it: a page that was swapped out comes back, a pager's page is waited for. The wait is this program's alone:
    // its parent's pager can hold up nobody but the child that was given the VMO, and the parent's death ends it)
    let mut block: FVec<u8> = FVec::new();
    if block.try_resize(len, 0).is_err() {
        return Err(StartupError::BadIndex);
    }
    let r = sys::vmo_read_all(h, 0, &mut block);
    sys::handle_close(h);
    handles[at] = 0;
    if r != 0 {
        return Err(StartupError::Truncated);
    }
    Ok(block)
}

/// The first act of a program an `exec` started (SGN9): `HELLO`, held by `pidd` until the exec is committed. One whose caller ends
/// or gives the exec up before that ends here, having done nothing.
#[cfg(not(feature = "system"))]
fn greet_exec(startup: &mut Startup, handles: &[u64]) {
    for r in startup.roles.iter_mut() {
        if r.0 == Role::ProcessExec {
            if !handles
                .get(r.1 as usize)
                .is_some_and(|&h| crate::pid::hello(h).is_ok())
            {
                sys::exit(EXIT_NO_STARTUP);
            }
            r.0 = Role::Process;
        }
    }
}

/// The message, read already and left for the program's start ([`hold`]). Taken at a program's start alone (by `hold` and by `read`), never across the wait
/// for the message; only the heap's lock is taken under it (a replaced message is freed).
#[cfg(not(feature = "system"))]
static HELD: crate::sync::Mutex<Option<Env>> = crate::sync::Mutex::new(None);

/// Leave `env` for the next [`read`]: the message arrives once, and what runs before a program's start and has to read it (DL1: the loader, in a dynamic
/// program) gives it back.
#[cfg(not(feature = "system"))]
pub fn hold(env: Env) {
    *HELD.lock() = Some(env);
}

/// The message [`hold`] left, if one is there: what `libos.so` hands a dynamic program of the system set (`rtcore`).
#[cfg(not(feature = "system"))]
pub fn take_held() -> Option<Env> {
    HELD.lock().take()
}

/// The handle of the namespace entry `prefix` of the message [`hold`] left, which stays held (`rtcore`: a program of the system set that starts as a C
/// program asks before the start takes the message).
#[cfg(not(feature = "system"))]
pub fn held_namespace(prefix: &[u8]) -> Option<u64> {
    HELD.lock().as_ref().and_then(|env| env.namespace(prefix))
}

/// [`held_namespace`], asked of the library: for a program of the system set that starts as a C program.
#[cfg(feature = "system")]
pub fn namespace(prefix: &[u8]) -> Option<u64> {
    crate::system::namespace(prefix)
}

/// The startup message of a dynamic program of the system set, which the library's loader read: it is there once.
#[cfg(feature = "system")]
pub fn read() -> Result<Env, EnvError> {
    let env = crate::system::startup()?;
    // (HD4: a program started with a debug resource prints with it)
    if let Some(h) = env.handle(Role::Debug) {
        crate::debug::set(h);
    }
    Ok(env)
}

/// Block until the startup message arrives, read it, and validate it. Closes every handle
/// that came with a message it refuses, so a bad parent cannot leak handles into us. A message whose strings are in a VMO is read in full and its handle
/// closed (its slot in [`Env::handles`] is 0: the indices stay stable).
#[cfg(not(feature = "system"))]
pub fn read() -> Result<Env, EnvError> {
    if let Some(env) = take_held() {
        return Ok(env);
    }
    // (one buffer for the wait loop: a program that cannot have it never got its startup message, and says so)
    let mut bytes: FVec<u8> = FVec::new();
    if bytes.try_resize(MAX_MSG_BYTES, 0).is_err() {
        return Err(EnvError::Read(Status::NoMemory.code()));
    }
    loop {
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
            let Ok(mut hs) = FVec::try_from_slice(&handles[..nh]) else {
                for &h in &handles[..nh] {
                    sys::handle_close(h);
                }
                return Err(EnvError::Read(Status::NoMemory.code()));
            };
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
                Ok(mut startup) => {
                    greet_exec(&mut startup, &hs);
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
                    for &h in hs.iter() {
                        if h != 0 {
                            sys::handle_close(h);
                        }
                    }
                    Err(EnvError::Bad(e))
                }
            };
        }
        match r.status() {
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
            _ => return Err(EnvError::Read(r.status)),
        }
    }
}

/// Build the message and handles that start a program with `startup` (LLIM3): `handles` are the handles the message's namespace entries and roles name,
/// in index order. Strings over [`proto::startup::INLINE_STRINGS`] go in a VMO (read and transfer only), made here and appended as the last handle; it is
/// charged to `job` (0: the caller's own job; a handle with MANAGE: the new program's), so a program's arguments are charged to the program that has them.
/// Every builder of a message that carries a program's arguments calls this. On error `handles` are not touched (the caller still owns them) and nothing
/// is left behind; the error is a status (a `proto::startup` refusal is `INVALID_ARGS`, `-4`).
pub fn pack(startup: &Startup, handles: FVec<u64>, job: u64) -> Result<(FVec<u8>, FVec<u64>), i32> {
    let enc = startup.encode_with_handles(handles.len()).map_err(|e| {
        if e == StartupError::NoMemory {
            Status::NoMemory.code()
        } else {
            Status::InvalidArgs.code()
        }
    })?;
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
            if hs.try_push(d.a1 as u64).is_err() {
                sys::handle_close(d.a1 as u64);
                return Err(Status::NoMemory.code());
            }
            Ok((head, hs))
        }
    }
}
