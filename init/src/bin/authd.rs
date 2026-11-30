//! `authd` (UV5a, USER-VIEW-SPEC section 10.1): the one process that holds credential verifiers. It answers the session manager
//! on a private channel, in text, one request and one reply each:
//!
//! * `check <name> <password>` -> `ok` or `no`: may this password obtain a session for that profile?
//! * `set <id> <name> <password>` -> `ok` or `refused`: set a credential. Allowed while the store is empty (the setup session
//!   making the first profile's credential, which makes it non-empty: once) and, after that, only when the physical console asked for recovery at this boot.
//!   **A request that changes state carries a client-chosen request id first** (OD208, USER-VIEW-SPEC's amendment of 2026-11-30): the reply
//!   to each of the client's last 16 ids is remembered (`svc::Standalone`, the table of `docs/reference/REQUEST-IDS.md`), and a repeated id
//!   is answered with the first reply without acting again, so a client that stopped waiting and sent the `set` again does not mistake
//!   its own success for the refusal a second `set` would get. A `set` without an id is refused. The logic is `auth::service`, host-tested;
//!   this file is the channel loop.
//! * `reset-allowed` -> `ok` or `no`: would a `set` be honoured now (the manager asks before prompting for a new password).
//! * `count` -> the number of credentials held.
//!
//! `check`, `reset-allowed` and `count` change nothing and carry no id. The session manager (`init/src/session.rs`) waits for each reply
//! without a timeout (a dead `authd` is the end of the channel), so it never resends; it chooses a new id for each `set` all the same.
//!
//! The reply never carries a verifier, a hash or a salt. The seed credentials come from the boot image (`etc/credentials`,
//! read here, never by the manager) and the cost from the manifest (`etc/boot`, line `cost=test` for development images).
//! Salts are unique, not random, until the session stack has the random service (work item T130).
//!
//! Handles: `ServiceAuth` (the channel), `BootImage`. Environment: `RECOVERY=1` when the console asked for recovery.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use auth::service::Authd;
use auth::{Params, Store};
use proto::startup::Role;
use rt::abi::signals;
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;

fn read_image(vmo: u64) -> Option<Vec<u8>> {
    let size = sys::vmo_get_size(vmo);
    if size.status != 0 {
        return None;
    }
    let mut img = alloc::vec![0u8; size.a1];
    for (i, chunk) in img.chunks_mut(32 * 1024).enumerate() {
        if sys::vmo_read(vmo, (i * 32 * 1024) as u64, chunk.as_mut_ptr(), chunk.len()).status != 0 {
            return None;
        }
    }
    Some(img)
}

fn entry<'a>(img: &'a [u8], entries: &[proto::bootimg::Entry], name: &[u8]) -> Option<&'a [u8]> {
    let e = entries.iter().find(|e| e.name == name)?;
    img.get(e.offset as usize..(e.offset + e.size) as usize)
}

fn reply(ch: u64, text: &str) {
    sys::channel_write(ch, text.as_ptr(), text.len(), core::ptr::null(), 0);
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let (Some(ch), Some(image_vmo)) = (env.handle(Role::ServiceAuth), env.handle(Role::BootImage))
    else {
        return 3;
    };
    let Some(img) = read_image(image_vmo) else {
        return 4;
    };
    let Ok(entries) = proto::bootimg::parse(&img) else {
        return 5;
    };
    let manifest = entry(&img, &entries, b"etc/boot").unwrap_or(b"");
    let manifest = core::str::from_utf8(manifest).unwrap_or("");
    let params = if manifest.lines().any(|l| l.trim() == "cost=test") {
        Params::TEST
    } else {
        Params::STRONG
    };
    let store = match entry(&img, &entries, b"etc/credentials") {
        None => Store::default(),
        Some(b) => match core::str::from_utf8(b)
            .ok()
            .and_then(|t| Store::parse(t).ok())
        {
            Some(s) => s,
            None => {
                sys::debug_write(b"authd: etc/credentials does not parse\n");
                return 6;
            }
        },
    };
    let mut st = Authd::new(store, params, env.var(b"RECOVERY") == Some(b"1"));
    loop {
        let w = sys::object_wait(ch, signals::READABLE | signals::PEER_CLOSED, u64::MAX);
        if w.status != 0 {
            return 0;
        }
        let mut buf = [0u8; 512];
        let r = sys::channel_read(ch, buf.as_mut_ptr(), buf.len(), core::ptr::null_mut(), 0);
        if r.status != 0 {
            // empty (a spurious wakeup) or the peer is gone
            if sys::object_wait(ch, signals::READABLE, 0).status == 0 {
                continue;
            }
            return 0;
        }
        let req = core::str::from_utf8(&buf[..r.a1]).unwrap_or("");
        let out = st.handle(sys::clock_get(), req);
        reply(ch, &out);
    }
}
