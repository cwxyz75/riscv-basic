//! Reading the startup message (S4-SPEC section 5) from the bootstrap channel.

extern crate alloc;

use crate::{sys, BOOTSTRAP};
use abi::signals;
use abi::status::Status;
use alloc::vec::Vec;
use proto::startup::{Role, Startup, StartupError, MAX_BYTES, MAX_HANDLES};

/// What a program was started with.
#[derive(Debug)]
pub struct Env {
    pub startup: Startup,
    /// The handles that arrived with the message; the startup message's indices refer here.
    pub handles: Vec<u64>,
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

/// Block until the startup message arrives, read it, and validate it. Closes every handle
/// that came with a message it refuses, so a bad parent cannot leak handles into us.
pub fn read() -> Result<Env, EnvError> {
    loop {
        let mut bytes = alloc::vec![0u8; MAX_BYTES];
        let mut handles = [0u64; MAX_HANDLES];
        let r = sys::channel_read(
            BOOTSTRAP,
            bytes.as_mut_ptr(),
            bytes.len(),
            handles.as_mut_ptr(),
            handles.len(),
        );
        if r.status == 0 {
            let (nb, nh) = (r.a1, r.a2);
            let hs: Vec<u64> = handles[..nh].to_vec();
            return match Startup::decode(&bytes[..nb], nh) {
                Ok(startup) => {
                    let env = Env {
                        startup,
                        handles: hs,
                    };
                    // (HD4: a program started with a debug resource prints with it)
                    if let Some(h) = env.handle(Role::Debug) {
                        crate::debug::set(h);
                    }
                    Ok(env)
                }
                Err(e) => {
                    for h in hs {
                        sys::handle_close(h);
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
