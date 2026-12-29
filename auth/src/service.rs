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
//!
//! A reply is built in a fixed array ([`Reply`]) and the hash's working memory is reserved when the state is made, so a check allocates nothing: with no
//! memory left it gives the right result. The one request that asks for memory is a `set` of a name the store does not hold: `no memory`, and nothing is
//! changed.

use crate::{Params, Store, Verifier, SALT_LEN};
use core::fmt::Write;
use falloc::{FVec, NoMemory};

/// One reply: a short text held in place.
#[derive(Clone, Copy, Debug)]
pub struct Reply {
    bytes: [u8; 20],
    len: usize,
}

impl Reply {
    fn new(args: core::fmt::Arguments<'_>) -> Reply {
        let mut r = Reply {
            bytes: [0; 20],
            len: 0,
        };
        // (every reply is shorter than the array: the longest is a count of twenty digits)
        let _ = r.write_fmt(args);
        r
    }

    fn text(s: &str) -> Reply {
        Reply::new(format_args!("{s}"))
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

impl Write for Reply {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.len + s.len();
        let to = self.bytes.get_mut(self.len..end).ok_or(core::fmt::Error)?;
        to.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

impl PartialEq<&str> for Reply {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// `authd`'s state: the credentials and how they are made.
pub struct Authd {
    store: Store,
    params: Params,
    recovery: bool,
    salts: u64,
    /// The hash's working memory, for the costliest parameters a request can meet: used by one request at a time (`authd` is one thread).
    work: FVec<u8>,
}

impl Authd {
    /// The state, with its working memory: the most that `params` (what a `set` uses) or any record of `store` needs. Records only come from `store`
    /// and from `set`, so no request needs more.
    pub fn new(store: Store, params: Params, recovery: bool) -> Result<Authd, NoMemory> {
        let need = store
            .params()
            .chain([params, Params::TEST])
            .filter_map(Params::work_bytes)
            .max()
            .unwrap_or(0);
        let mut work = FVec::try_with_capacity(need)?;
        work.try_resize(need, 0)?;
        Ok(Authd {
            store,
            params,
            recovery,
            salts: 0,
            work,
        })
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
    pub fn handle(&mut self, now: u64, req: &str) -> Reply {
        let (cmd, rest) = match req.split_once(' ') {
            Some((c, r)) => (c, Some(r)),
            None => (req, None),
        };
        match (cmd, rest) {
            ("check", Some(r)) => match r.split_once(' ') {
                Some((name, pw)) => {
                    if self.store.check(name, pw.as_bytes(), &mut self.work) {
                        Reply::text("ok")
                    } else {
                        Reply::text("no")
                    }
                }
                None => Reply::text("bad request"),
            },
            ("set", Some(r)) => {
                let mut it = r.splitn(3, ' ');
                match (it.next(), it.next(), it.next()) {
                    (Some(id), Some(name), Some(pw)) => match id.parse::<u32>() {
                        Ok(_id) => self.set(now, name, pw),
                        // the first argument is not a number: a `set` as it was before ids
                        Err(_) => Reply::text("refused"),
                    },
                    _ => Reply::text("refused"),
                }
            }
            ("set", None) => Reply::text("refused"),
            ("reset-allowed", None) => {
                if self.may_set() {
                    Reply::text("ok")
                } else {
                    Reply::text("no")
                }
            }
            ("count", None) => Reply::new(format_args!("{}", self.store.names().count())),
            _ => Reply::text("bad request"),
        }
    }

    fn set(&mut self, now: u64, name: &str, pw: &str) -> Reply {
        if !self.may_set() {
            return Reply::text("refused");
        }
        let salt = self.salt(now, name);
        match Verifier::new(pw.as_bytes(), salt, self.params, &mut self.work) {
            Ok(v) => match self.store.set(name, v) {
                Ok(()) => Reply::text("ok"),
                Err(NoMemory) => Reply::text("no memory"),
            },
            Err(_) => Reply::text("refused"),
        }
    }
}
