//! The request handling of `authd` (USER-VIEW-SPEC section 10.1 and its amendment of 2026-11-30, OD208), apart from the process: one
//! text request in, one text reply out, host-tested.
//!
//! * `check <name> <password>` -> `ok` or `no`.
//! * `set <id> <name> <password>` -> `ok` or `refused`: set a credential (allowed while the store is empty, and after that only when
//!   the physical console asked for recovery at this boot). The request carries a client-chosen number as its first argument, which
//!   USER-VIEW-SPEC's amendment of 2026-11-30 gave it so that the service could answer a repeat with the first reply. **Nothing sends a
//!   request again (OD421), so the service keeps no table of ids and the number is only checked**: a `set` without one is refused, and
//!   every `set` that has one acts. A client that stopped waiting does not repeat it: it asks `count` or `check` for the state.
//! * `reset-allowed` -> `ok` or `no`, `count` -> the number of credentials held: read-only.

use crate::{Params, Store, Verifier, SALT_LEN};
use alloc::format;
use alloc::string::String;

/// `authd`'s state: the credentials and how they are made.
pub struct Authd {
    store: Store,
    params: Params,
    recovery: bool,
    salts: u64,
}

impl Authd {
    pub fn new(store: Store, params: Params, recovery: bool) -> Authd {
        Authd {
            store,
            params,
            recovery,
            salts: 0,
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
                        Ok(_id) => self.set(now, name, pw),
                        // the first argument is not a number: a `set` as it was before ids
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

    fn set(&mut self, now: u64, name: &str, pw: &str) -> String {
        if !self.may_set() {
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
        }
    }
}
