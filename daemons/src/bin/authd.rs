//! `authd` (UV5a, USER-VIEW-SPEC section 10.1): the one process that holds credential verifiers. It answers the session manager
//! on a private channel, in text, one request and one reply each:
//!
//! * `check <name> <password>` -> `ok` or `no`: may this password obtain a session for that profile?
//! * `set <id> <name> <password>` -> `ok` or `refused`: set a credential. Allowed while the store is empty (the setup session
//!   making the first profile's credential, which makes it non-empty: once) and, after that, only when the physical console asked for recovery at this boot.
//!   The request carries a client-chosen number first (OD208, USER-VIEW-SPEC's amendment of 2026-11-30), which is checked and nothing more:
//!   nothing sends a request again (OD421), so `authd` keeps no table of ids and every `set` acts as the store allows. A `set` without a
//!   number is refused. The logic is `auth::service`, host-tested; this file is the channel loop.
//! * `reset-allowed` -> `ok` or `no`: would a `set` be honoured now (the manager asks before prompting for a new password).
//! * `count` -> the number of credentials held.
//!
//! `check`, `reset-allowed` and `count` change nothing and carry no number. The session manager (`daemons/src/session.rs`) asks with a `channel_call` and no
//! timeout (a dead `authd` is the end of the channel), and this server replies to it by the call's reply id.
//!
//! The reply never carries a verifier, a hash or a salt. The seed credentials come from the boot image (`etc/credentials`,
//! read here, never by the manager) and the cost from the manifest (`etc/boot`, line `cost=test` for development images).
//! Salts are unique, not random, until the session stack has the random service (work item T130).
//!
//! Everything a request needs is reserved at startup, the hash's working memory included (`auth::service::Authd`): no memory there ends the
//! process with what it could not get, and a request allocates only to remember a new name (`no memory`).
//!
//! Handles: `ServiceAuth` (the channel), `BootImage`. Environment: `RECOVERY=1` when the console asked for recovery.
#![no_std]
#![no_main]

use auth::service::Authd;
use auth::{Error, Params, Store};
use falloc::{FVec, NoMemory, OrAbort};
use proto::startup::Role;
use rt::abi::signals;
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;

fn read_image(vmo: u64) -> Option<FVec<u8>> {
    let size = sys::vmo_size(vmo);
    if size.status != 0 {
        return None;
    }
    let mut img = FVec::try_with_capacity(size.a1).or_abort("the boot image's copy");
    img.try_resize(size.a1, 0).or_abort("the boot image's copy");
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

fn reply(ch: u64, rid: u64, text: &str) {
    // (the session manager calls: the reply goes to its call by the reply id the read gave)
    rt::service::answer(ch, rid, text.as_bytes(), &[]);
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
    let entries = match proto::bootimg::parse(&img) {
        Ok(e) => e,
        Err(proto::bootimg::BootImageError::NoMemory) => {
            Err(NoMemory).or_abort("the boot image's table")
        }
        Err(_) => return 5,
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
        Some(b) => match core::str::from_utf8(b).map(Store::parse) {
            Ok(Ok(s)) => s,
            Ok(Err(Error::NoMemory)) => Err(NoMemory).or_abort("the credential store"),
            _ => {
                sys::debug_write(b"authd: etc/credentials does not parse\n");
                return 6;
            }
        },
    };
    let mut st = Authd::new(store, params, env.var(b"RECOVERY") == Some(b"1"))
        .or_abort("the password hash's working memory");
    loop {
        let w = sys::object_wait(ch, signals::READABLE | signals::PEER_CLOSED, u64::MAX);
        if w.status != 0 {
            // (a wait that failed (WN7) is not the client leaving)
            rt::println!("authd: a wait failed: status {}", w.status);
            return 7;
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
        reply(ch, r.a3 as u64, out.as_str());
    }
}
