//! Accounts: limits and usage, nested (R-SPEC.md section 3, decided 2026-11-14).

use crate::Refuse;
use alloc::vec::Vec;

/// What an account may use. Each field is a ceiling; `u32::MAX` is "no limit of its own" (an ancestor
/// still applies).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Open connections.
    pub conns: u32,
    /// Bytes of replies held for slow readers.
    pub held_bytes: u32,
    /// Requests being served at once.
    pub inflight: u32,
    /// Bytes of stream buffers reserved (S9; a server with no streams sets 0 and never charges it).
    pub stream_bytes: u32,
    /// Bytes of file data the account and every account below it may hold on a server that keeps files, counted as that server counts its
    /// own memory for them (OD197; the `c` of the Account request, where 0 is `u32::MAX`: no limit of its own, so held only by the
    /// accounts above). A server that holds no file data checks it against the parent's and otherwise ignores it.
    pub file_bytes: u32,
}

impl Limits {
    /// The file-bytes limit as the Account request carries it: `c`, with 0 for none of its own.
    pub const fn file_bytes_wire(&self) -> u64 {
        if self.file_bytes == u32::MAX {
            0
        } else {
            self.file_bytes as u64
        }
    }

    /// The limit a request's `c` names: 0 is none of its own, and a `c` no account could hold is `None` (the request is `BAD_REQUEST`).
    pub const fn file_bytes_from_wire(c: u64) -> Option<u32> {
        if c == 0 {
            Some(u32::MAX)
        } else if c >= u32::MAX as u64 {
            None
        } else {
            Some(c as u32)
        }
    }
}

/// The default for a program that does not ask for something else (R-SPEC.md section 4, question 1): 16
/// connections, 64 KiB held, 16 requests in flight. The launcher can override it per program; the parent's
/// limits are the outer cap.
pub const DEFAULT_LIMITS: Limits = Limits {
    conns: 16,
    held_bytes: 64 * 1024,
    inflight: 16,
    stream_bytes: 0,
    file_bytes: u32::MAX,
};

/// The most accounts a server keeps at once (accounts cost memory too).
pub const MAX_ACCOUNTS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccountId(pub u32);

/// The root account: the server's whole pool. Connections made before any account exists belong to it.
pub const ROOT: AccountId = AccountId(0);

#[derive(Debug)]
struct Acct {
    parent: Option<AccountId>,
    limits: Limits,
    conns: u32,
    held: u32,
    inflight: u32,
    stream: u32,
    /// Protocol violations by connections of this account (a statistic, for the server's policy).
    violations: u32,
    /// Live child accounts (an account with children, or connections, cannot be closed).
    children: u32,
    alive: bool,
}

/// The accounts of one server.
#[derive(Debug)]
pub struct Accounts {
    v: Vec<Acct>,
    free: Vec<u32>,
}

impl Accounts {
    /// A server whose total pool is `pool` (the root account's limits).
    pub fn new(pool: Limits) -> Accounts {
        Accounts {
            v: alloc::vec![Acct {
                parent: None,
                limits: pool,
                conns: 0,
                held: 0,
                inflight: 0,
                stream: 0,
                violations: 0,
                children: 0,
                alive: true,
            }],
            free: Vec::new(),
        }
    }

    fn rec(&self, id: AccountId) -> Result<&Acct, Refuse> {
        self.v
            .get(id.0 as usize)
            .filter(|a| a.alive)
            .ok_or(Refuse::NoSuchAccount)
    }

    /// Accounts alive, the root included.
    pub fn count(&self) -> usize {
        self.v.iter().filter(|a| a.alive).count()
    }

    /// A child account of `parent` with `limits`. Its limits may not exceed the parent's (a child can only
    /// be tighter: `Invalid` otherwise); the number of accounts is bounded (`Quota`).
    pub fn open(&mut self, parent: AccountId, limits: Limits) -> Result<AccountId, Refuse> {
        let p = self.rec(parent)?;
        if limits.conns > p.limits.conns
            || limits.held_bytes > p.limits.held_bytes
            || limits.inflight > p.limits.inflight
            || limits.stream_bytes > p.limits.stream_bytes
            // (none of its own is allowed under any parent: the accounts above hold it)
            || (limits.file_bytes != u32::MAX && limits.file_bytes > self.file_room(parent))
        {
            return Err(Refuse::Invalid);
        }
        if self.count() >= MAX_ACCOUNTS {
            return Err(Refuse::Quota);
        }
        let acct = Acct {
            parent: Some(parent),
            limits,
            conns: 0,
            held: 0,
            inflight: 0,
            stream: 0,
            violations: 0,
            children: 0,
            alive: true,
        };
        let id = match self.free.pop() {
            Some(i) => {
                self.v[i as usize] = acct;
                i
            }
            None => {
                self.v.try_reserve(1).map_err(|_| Refuse::Quota)?;
                self.v.push(acct);
                self.v.len() as u32 - 1
            }
        };
        self.v[parent.0 as usize].children += 1;
        Ok(AccountId(id))
    }

    /// The file bytes an account may hold at most: its own limit or the least of its ancestors' (a limit of none is `u32::MAX`).
    pub fn file_room(&self, id: AccountId) -> u32 {
        let mut room = u32::MAX;
        let mut cur = Some(id);
        while let Some(c) = cur {
            let Ok(a) = self.rec(c) else {
                return 0;
            };
            room = room.min(a.limits.file_bytes);
            cur = a.parent;
        }
        room
    }

    /// Close an account with no connections and no children.
    pub fn close(&mut self, id: AccountId) -> Result<(), Refuse> {
        let a = self.rec(id)?;
        if id == ROOT
            || a.conns != 0
            || a.children != 0
            || a.held != 0
            || a.inflight != 0
            || a.stream != 0
        {
            return Err(Refuse::Invalid);
        }
        let parent = a.parent.expect("only the root has no parent");
        self.v[id.0 as usize].alive = false;
        self.v[parent.0 as usize].children -= 1;
        self.free.push(id.0);
        Ok(())
    }

    /// The account an account was opened under (`None` for the root).
    pub fn parent(&self, id: AccountId) -> Option<AccountId> {
        self.rec(id).ok().and_then(|a| a.parent)
    }

    /// The account's limits.
    pub fn limits(&self, id: AccountId) -> Result<Limits, Refuse> {
        Ok(self.rec(id)?.limits)
    }

    /// Current usage `(conns, held bytes, in flight)` of the account, descendants included.
    pub fn usage(&self, id: AccountId) -> Result<(u32, u32, u32), Refuse> {
        let a = self.rec(id)?;
        Ok((a.conns, a.held, a.inflight))
    }

    /// Violations counted against the account itself.
    pub fn violations(&self, id: AccountId) -> Result<u32, Refuse> {
        Ok(self.rec(id)?.violations)
    }

    /// Count a protocol violation against the account.
    pub fn note_violation(&mut self, id: AccountId) {
        if let Some(a) = self.v.get_mut(id.0 as usize).filter(|a| a.alive) {
            a.violations = a.violations.saturating_add(1);
        }
    }

    /// Charge `n` of one resource to the account and every ancestor; all or nothing.
    fn charge(
        &mut self,
        id: AccountId,
        n: u32,
        pick: fn(&mut Acct) -> (&mut u32, u32),
    ) -> Result<(), Refuse> {
        self.rec(id)?;
        let mut cur = Some(id);
        while let Some(c) = cur {
            let a = &mut self.v[c.0 as usize];
            let parent = a.parent;
            let (used, limit) = pick(a);
            if used.checked_add(n).is_none_or(|u| u > limit) {
                return Err(Refuse::Quota);
            }
            cur = parent;
        }
        let mut cur = Some(id);
        while let Some(c) = cur {
            let a = &mut self.v[c.0 as usize];
            let parent = a.parent;
            *pick(a).0 += n;
            cur = parent;
        }
        Ok(())
    }

    fn credit(&mut self, id: AccountId, n: u32, pick: fn(&mut Acct) -> (&mut u32, u32)) {
        let mut cur = Some(id);
        while let Some(c) = cur {
            let Some(a) = self.v.get_mut(c.0 as usize) else {
                return;
            };
            let parent = a.parent;
            let used = pick(a).0;
            *used = used.saturating_sub(n);
            cur = parent;
        }
    }

    /// Would one more connection be admitted to `id` right now (no limit along the chain is reached)?
    pub fn would_admit_conn(&self, id: AccountId) -> bool {
        let mut cur = Some(id);
        while let Some(c) = cur {
            let Ok(a) = self.rec(c) else {
                return false;
            };
            if a.conns >= a.limits.conns {
                return false;
            }
            cur = a.parent;
        }
        true
    }

    /// The highest account along the chain of `id` that is at its connection limit: the one whose connections, its own and
    /// those of the accounts below it, stand in the way of another. `None` if none is (or there is no such account).
    pub fn full_for_conn(&self, id: AccountId) -> Option<AccountId> {
        let (mut cur, mut full) = (Some(id), None);
        while let Some(c) = cur {
            let a = self.rec(c).ok()?;
            if a.conns >= a.limits.conns {
                full = Some(c);
            }
            cur = a.parent;
        }
        full
    }

    /// Is `id` the account `top` or one below it?
    pub fn is_within(&self, id: AccountId, top: AccountId) -> bool {
        let mut cur = Some(id);
        while let Some(c) = cur {
            if c == top {
                return true;
            }
            cur = self.parent(c);
        }
        false
    }

    pub fn charge_conn(&mut self, id: AccountId) -> Result<(), Refuse> {
        self.charge(id, 1, |a| (&mut a.conns, a.limits.conns))
    }
    pub fn release_conn(&mut self, id: AccountId) {
        self.credit(id, 1, |a| (&mut a.conns, a.limits.conns));
    }
    pub fn charge_held(&mut self, id: AccountId, bytes: u32) -> Result<(), Refuse> {
        self.charge(id, bytes, |a| (&mut a.held, a.limits.held_bytes))
    }
    pub fn release_held(&mut self, id: AccountId, bytes: u32) {
        self.credit(id, bytes, |a| (&mut a.held, a.limits.held_bytes));
    }
    /// Reserve `bytes` of stream buffers (S9); all or nothing down the chain.
    pub fn charge_stream(&mut self, id: AccountId, bytes: u32) -> Result<(), Refuse> {
        self.charge(id, bytes, |a| (&mut a.stream, a.limits.stream_bytes))
    }
    pub fn release_stream(&mut self, id: AccountId, bytes: u32) {
        self.credit(id, bytes, |a| (&mut a.stream, a.limits.stream_bytes));
    }
    /// Stream bytes reserved by the account, descendants included.
    pub fn stream_usage(&self, id: AccountId) -> Result<u32, Refuse> {
        Ok(self.rec(id)?.stream)
    }
    pub fn charge_inflight(&mut self, id: AccountId) -> Result<(), Refuse> {
        self.charge(id, 1, |a| (&mut a.inflight, a.limits.inflight))
    }
    pub fn release_inflight(&mut self, id: AccountId) {
        self.credit(id, 1, |a| (&mut a.inflight, a.limits.inflight));
    }
}
