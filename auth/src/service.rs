//! The request handling of `authd` (USER-VIEW-SPEC section 10.1 and its amendment of 2026-11-30, OD208), apart from the process: one
//! text request in, one text reply out, host-tested.
//!
//! * `check <name> <password>` -> `ok` or `no`.
//! * `set <id> <name> <password>` -> `ok` or `refused`: set a credential (allowed while the store is empty, and after that only when
//!   the physical console asked for recovery at this boot). **A request that changes state carries a client-chosen request id as its
//!   first argument**; the service remembers the replies to the client's last [`svc::ids::MAX_IDS`] ids and answers a repeated id
//!   with the first reply, without acting again (a client that stopped waiting and sent the `set` again could otherwise not tell its
//!   own success, which empties the "store is empty" allowance, from a refusal). A state-changing request without an id is refused.
//! * `reset-allowed` -> `ok` or `no`, `count` -> the number of credentials held: read-only, no id, always safe to repeat.
//!
//! The memory is `svc::Standalone` (the bound and the charge of `docs/reference/REQUEST-IDS.md`): a pool of its own, 16 entries.

use crate::{Params, Store, Verifier, SALT_LEN};
use alloc::format;
use alloc::string::String;
use svc::ids::{ENTRY_BYTES, MAX_IDS, RESERVE};
use svc::{Begin, Standalone};

/// `authd`'s state: the credentials, how they are made, and the replies it remembers.
pub struct Authd {
    store: Store,
    params: Params,
    recovery: bool,
    salts: u64,
    ids: Standalone,
}

impl Authd {
    pub fn new(store: Store, params: Params, recovery: bool) -> Authd {
        Authd {
            store,
            params,
            recovery,
            salts: 0,
            ids: Standalone::new((MAX_IDS as u32) * (ENTRY_BYTES + RESERVE)),
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    fn may_set(&self) -> bool {
        crate::boot::may_reset_credential(self.recovery) || self.store.is_empty()
    }

    /// A salt unique per credential: the clock (`now`), a counter and the name, mixed (not secret, not random).
    fn salt(&mut self, now: u64, name: &str) -> [u8; SALT_LEN] {
        self.salts += 1;
        let mut s = [0u8; SALT_LEN];
        s[..8].copy_from_slice(&now.to_le_bytes());
        s[8..].copy_from_slice(&self.salts.to_le_bytes());
        for (i, b) in name.bytes().enumerate() {
            s[i % SALT_LEN] = s[i % SALT_LEN].wrapping_mul(31).wrapping_add(b);
        }
        s
    }

    /// Answer one request (`now` is the clock, for salts).
    pub fn handle(&mut self, now: u64, req: &str) -> String {
        let (cmd, rest) = match req.split_once(' ') {
            Some((c, r)) => (c, Some(r)),
            None => (req, None),
        };
        match (cmd, rest) {
            ("check", Some(r)) => match r.split_once(' ') {
                Some((name, pw)) => {
                    if self.store.check(name, pw.as_bytes()) {
                        "ok".into()
                    } else {
                        "no".into()
                    }
                }
                None => "bad request".into(),
            },
            ("set", Some(r)) => {
                let mut it = r.splitn(3, ' ');
                match (it.next(), it.next(), it.next()) {
                    (Some(id), Some(name), Some(pw)) => match id.parse::<u32>() {
                        Ok(id) => self.set(now, id, name, pw),
                        // the first argument is not an id: a `set` as it was before ids, which changes state without one
                        Err(_) => "refused".into(),
                    },
                    _ => "refused".into(),
                }
            }
            ("set", None) => "refused".into(),
            ("reset-allowed", None) => {
                if self.may_set() {
                    "ok".into()
                } else {
                    "no".into()
                }
            }
            ("count", None) => format!("{}", self.store.names().count()),
            _ => "bad request".into(),
        }
    }

    fn set(&mut self, now: u64, id: u32, name: &str, pw: &str) -> String {
        // (the fingerprint is the arguments: an id reused with others is a new request, not a repeat)
        let fp = name
            .bytes()
            .chain(core::iter::once(0))
            .chain(pw.bytes())
            .fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
            });
        match self.ids.begin(id, fp, true) {
            Begin::Replay(bytes) => return String::from_utf8_lossy(&bytes).into_owned(),
            // (a request is served to the end before the next is read: nothing is in flight)
            Begin::InFlight => return "refused".into(),
            // no room for the entry, or an outcome the table could not keep: nothing was done
            Begin::Quota | Begin::NoMemory | Begin::Lost => return "refused".into(),
            Begin::New => {}
        }
        let out: String = if !self.may_set() {
            "refused".into()
        } else {
            let salt = self.salt(now, name);
            match Verifier::new(pw.as_bytes(), salt, self.params) {
                Ok(v) => {
                    self.store.set(name, v);
                    "ok".into()
                }
                Err(_) => "refused".into(),
            }
        };
        let _ = self.ids.record(id, out.as_bytes());
        out
    }
}
