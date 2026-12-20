//! Accounts: limits and usage, nested (R-SPEC.md section 3, decided 2026-11-14; QDEF2, OD409, OD414).
//!
//! No count bounds the accounts. Every field of an account's limits may be **none of its own** (`u32::MAX`, `u64::MAX` for the stream
//! bytes): allowed under any parent, and held by the accounts above. Three rules bound what a client can make a server keep:
//! - an account record is paid for: `open` charges [`ACCOUNT_BYTES`] to the parent's chain as held bytes, and `close` credits them;
//! - `open` asks the server's heap whether it can grow first ([`Room`]), and a refusal changes nothing (`NoMemory`);
//! - a chain of accounts is at most [`MAX_ACCOUNT_DEPTH`] deep, the root being 1 (OD414), and every charge walks only the account
//!   itself and its **limiting** ancestors (those with a finite field), through the `up` link, so a walk is at most that deep and
//!   usually two accounts.

use crate::room::Room;
use crate::Refuse;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicU64, Ordering};

/// What an account may use. Each field is a ceiling; `u32::MAX` (`u64::MAX` for the stream bytes) is "none of its own": allowed under
/// any parent, and held only by the accounts above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Open connections.
    pub conns: u32,
    /// Bytes a server keeps for the account's clients: replies held for slow readers, cookie outcomes, sub-account records.
    pub held_bytes: u32,
    /// Requests being served at once.
    pub inflight: u32,
    /// Bytes of stream buffers reserved (S9; a server with no streams never charges it). `u64::MAX`: none of its own.
    pub stream_bytes: u64,
    /// Bytes of file data the account and every account below it may hold on a server that keeps files, counted as that server counts its
    /// own memory for them (OD197; the `c` of the Account request, where 0 is `u32::MAX`: no limit of its own, so held only by the
    /// accounts above). A server that holds no file data checks it against the parent's and otherwise ignores it.
    pub file_bytes: u32,
}

impl Limits {
    /// No limit of its own in any field: held by the accounts above.
    pub const NONE: Limits = Limits {
        conns: u32::MAX,
        held_bytes: u32::MAX,
        inflight: u32::MAX,
        stream_bytes: u64::MAX,
        file_bytes: u32::MAX,
    };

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

/// The limits of a program that does not ask for something else: none of its own in any field (OD409). A grouping under the account it
/// was made from, whose limits bind it.
pub const DEFAULT_LIMITS: Limits = Limits::NONE;

/// The deepest chain of accounts, the root being 1 (OD414, as jobs are): an `open` under an account of this depth is `Quota`.
pub const MAX_ACCOUNT_DEPTH: u8 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccountId(pub u32);

/// The root account: the server's whole pool. Connections made before any account exists belong to it.
pub const ROOT: AccountId = AccountId(0);

#[derive(Debug)]
struct Acct {
    parent: Option<AccountId>,
    /// The nearest limiting ancestor (the nearest with a finite field; the root always counts): where a charge goes after this account.
    up: Option<AccountId>,
    /// The children of this account, a doubly linked list through the children's records (a close unlinks in O(1)). A closed record's
    /// `next_sibling` links the free list.
    first_child: Option<AccountId>,
    next_sibling: Option<AccountId>,
    prev_sibling: Option<AccountId>,
    limits: Limits,
    /// What was charged to this account: its own, and (for a limiting account) every account whose walk passes through it.
    conns: u64,
    held: u64,
    inflight: u64,
    stream: u64,
    /// Protocol violations by connections of this account (a statistic, for the server's policy).
    violations: u32,
    /// Live child accounts (an account with children, or connections, cannot be closed).
    children: u32,
    /// The root is 1, a child its parent's plus one.
    depth: u8,
}

/// What an account record costs its parent's chain, as held bytes, and what the heap is asked for before one is made: the record
/// in an ordered map is in a node that is at least 5/11 full (a leaf is `16 + 11 * (key + record) + 12 * 8` bytes with the room for its
/// edges), so one record's share is that node over 5; the nodes above it add at most a fifth; rounded up to a multiple of 64.
/// `tests/conns.rs` holds a counting allocator to it.
pub const ACCOUNT_BYTES: u32 = {
    let node = crate::conns::node_bytes(4 + core::mem::size_of::<Acct>());
    let share = node / 5;
    ((share + share / 5).div_ceil(64) * 64) as u32
};

/// The resources an account counts.
#[derive(Clone, Copy)]
enum Res {
    Conns,
    Held,
    Inflight,
    Stream,
}

impl Res {
    fn used(self, a: &Acct) -> u64 {
        match self {
            Res::Conns => a.conns,
            Res::Held => a.held,
            Res::Inflight => a.inflight,
            Res::Stream => a.stream,
        }
    }
    fn used_mut(self, a: &mut Acct) -> &mut u64 {
        match self {
            Res::Conns => &mut a.conns,
            Res::Held => &mut a.held,
            Res::Inflight => &mut a.inflight,
            Res::Stream => &mut a.stream,
        }
    }
    /// The account's limit, `u64::MAX` for none of its own.
    fn limit(self, a: &Acct) -> u64 {
        let l32 = |v: u32| {
            if v == u32::MAX {
                u64::MAX
            } else {
                u64::from(v)
            }
        };
        match self {
            Res::Conns => l32(a.limits.conns),
            Res::Held => l32(a.limits.held_bytes),
            Res::Inflight => l32(a.limits.inflight),
            Res::Stream => a.limits.stream_bytes,
        }
    }
}

/// The accounts of one server.
#[derive(Debug)]
pub struct Accounts {
    /// The records by id. A record is freed by the heap when its account closes, so nothing outlives its account (SV1: no high-water mark);
    /// ids are taken from `next_id` and skip any that is alive, so a closed account's id is not used again until the counter wraps.
    v: BTreeMap<u32, Acct>,
    next_id: u32,
    /// Accounts alive, the root included (kept, not counted).
    live: usize,
    /// Accounts visited by every chain or subtree walk (for the step-count tests).
    steps: AtomicU64,
}

impl Accounts {
    /// A server whose total pool is `pool` (the root account's limits).
    pub fn new(pool: Limits) -> Accounts {
        Accounts {
            v: BTreeMap::from([(
                0,
                Acct {
                    parent: None,
                    up: None,
                    first_child: None,
                    next_sibling: None,
                    prev_sibling: None,
                    limits: pool,
                    conns: 0,
                    held: 0,
                    inflight: 0,
                    stream: 0,
                    violations: 0,
                    children: 0,
                    depth: 1,
                },
            )]),
            next_id: 1,
            live: 1,
            steps: AtomicU64::new(0),
        }
    }

    fn rec(&self, id: AccountId) -> Result<&Acct, Refuse> {
        self.v.get(&id.0).ok_or(Refuse::NoSuchAccount)
    }

    /// The record of an account known to be alive.
    fn at(&self, id: AccountId) -> &Acct {
        self.v.get(&id.0).expect("a linked account is alive")
    }

    fn at_mut(&mut self, id: AccountId) -> &mut Acct {
        self.v.get_mut(&id.0).expect("a linked account is alive")
    }

    fn visit(&self, n: u64) {
        self.steps.fetch_add(n, Ordering::Relaxed);
    }

    /// Accounts visited by every chain or subtree walk so far (a count for the tests that bound a walk).
    pub fn steps(&self) -> u64 {
        self.steps.load(Ordering::Relaxed)
    }

    /// Accounts alive, the root included. Kept, not counted: nothing in `open` reads it.
    pub fn count(&self) -> usize {
        self.live
    }

    /// The accounts a charge to `id` touches: `id` itself, then its limiting ancestors (every one has a finite field, and the last is the
    /// root), at most [`MAX_ACCOUNT_DEPTH`].
    fn walk(&self, id: AccountId) -> Walk<'_> {
        Walk {
            acc: self,
            cur: Some(id),
        }
    }

    /// The least finite limit of `res` along the walk from `id` (`u64::MAX`: none anywhere).
    fn room_of(&self, id: AccountId, res: Res) -> u64 {
        let mut room = u64::MAX;
        for (_, a) in self.walk(id) {
            room = room.min(res.limit(a));
        }
        room
    }

    /// A child account of `parent` with `limits`. A finite field above the parent's room (the least finite limit along its chain) is
    /// `Invalid`; one equal to it is stored as none of its own (it could never bind). Under an account of the deepest level the answer
    /// is `Quota`, and so it is when the chain's held bytes cannot take [`ACCOUNT_BYTES`]; `NoMemory` if the server's heap cannot grow
    /// by it. A refusal changes nothing.
    pub fn open(
        &mut self,
        room: &mut dyn Room,
        parent: AccountId,
        limits: Limits,
    ) -> Result<AccountId, Refuse> {
        let p = self.rec(parent)?;
        if p.depth >= MAX_ACCOUNT_DEPTH {
            return Err(Refuse::Quota);
        }
        let depth = p.depth + 1;
        let mut l = limits;
        let norm32 = |me: &Accounts, v: &mut u32, res: Res| -> Result<(), Refuse> {
            if *v == u32::MAX {
                return Ok(());
            }
            let r = me.room_of(parent, res);
            match u64::from(*v).cmp(&r) {
                core::cmp::Ordering::Greater => return Err(Refuse::Invalid),
                core::cmp::Ordering::Equal => *v = u32::MAX,
                core::cmp::Ordering::Less => {}
            }
            Ok(())
        };
        norm32(self, &mut l.conns, Res::Conns)?;
        norm32(self, &mut l.held_bytes, Res::Held)?;
        norm32(self, &mut l.inflight, Res::Inflight)?;
        if l.stream_bytes != u64::MAX {
            match l.stream_bytes.cmp(&self.room_of(parent, Res::Stream)) {
                core::cmp::Ordering::Greater => return Err(Refuse::Invalid),
                core::cmp::Ordering::Equal => l.stream_bytes = u64::MAX,
                core::cmp::Ordering::Less => {}
            }
        }
        // (file bytes: the nearest limit above, as `file_room` says)
        if l.file_bytes != u32::MAX {
            let r = self.file_room(parent);
            if l.file_bytes > r {
                return Err(Refuse::Invalid);
            }
            if l.file_bytes == r {
                l.file_bytes = u32::MAX;
            }
        }
        self.can_charge(parent, u64::from(ACCOUNT_BYTES), Res::Held)?;
        // (the record and the nodes a tree insert may split: the same figure as a connection's, `node_bytes`)
        if self.v.len() >= u32::MAX as usize {
            return Err(Refuse::Quota);
        }
        if !(room.room(ACCOUNT_BYTES as usize)
            && crate::tree_ask(&mut *room, 4 + core::mem::size_of::<Acct>(), self.v.len()))
        {
            return Err(Refuse::NoMemory);
        }
        // The nearest limiting ancestor: the parent if it limits (the root always does), else the parent's own `up`.
        let parent_limiting = parent == ROOT || self.at(parent).limits != Limits::NONE;
        let up = if parent_limiting {
            Some(parent)
        } else {
            self.at(parent).up
        };
        let first = self.at(parent).first_child;
        let acct = Acct {
            parent: Some(parent),
            up,
            first_child: None,
            next_sibling: first,
            prev_sibling: None,
            limits: l,
            conns: 0,
            held: 0,
            inflight: 0,
            stream: 0,
            violations: 0,
            children: 0,
            depth,
        };
        let mut id = self.next_id;
        while id == 0 || self.v.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        self.next_id = id.wrapping_add(1);
        self.v.insert(id, acct);
        let id = AccountId(id);
        if let Some(f) = first {
            self.at_mut(f).prev_sibling = Some(id);
        }
        let pr = self.at_mut(parent);
        pr.first_child = Some(id);
        pr.children += 1;
        self.apply(parent, u64::from(ACCOUNT_BYTES), Res::Held);
        self.live += 1;
        Ok(id)
    }

    /// The file bytes an account may hold at most: its own limit or the least of its ancestors' (a limit of none is `u32::MAX`).
    pub fn file_room(&self, id: AccountId) -> u32 {
        if self.rec(id).is_err() {
            return 0;
        }
        let mut room = u32::MAX;
        for (_, a) in self.walk(id) {
            room = room.min(a.limits.file_bytes);
        }
        room
    }

    /// Close an account with no connections and no children, and give its record's bytes back to the parent's chain.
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
        let (prev, next) = (a.prev_sibling, a.next_sibling);
        match prev {
            Some(p) => self.at_mut(p).next_sibling = next,
            None => self.at_mut(parent).first_child = next,
        }
        if let Some(n) = next {
            self.at_mut(n).prev_sibling = prev;
        }
        self.at_mut(parent).children -= 1;
        self.credit(parent, u64::from(ACCOUNT_BYTES), Res::Held);
        self.v.remove(&id.0);
        self.live -= 1;
        Ok(())
    }

    /// Close `a` if it has nothing left (no connections, children, held bytes or requests), and its parents that become idle too: an account is only "the
    /// connections descended from one root", and with none left it is gone.
    pub fn reap(&mut self, mut a: AccountId) {
        while a != ROOT {
            let parent = self.parent(a);
            if self.close(a).is_err() {
                break;
            }
            match parent {
                Some(p) => a = p,
                None => break,
            }
        }
    }

    /// The account an account was opened under (`None` for the root).
    pub fn parent(&self, id: AccountId) -> Option<AccountId> {
        self.rec(id).ok().and_then(|a| a.parent)
    }

    /// The account's limits (a finite field equal to the least above it is stored as none of its own).
    pub fn limits(&self, id: AccountId) -> Result<Limits, Refuse> {
        Ok(self.rec(id)?.limits)
    }

    /// Its depth: the root is 1.
    pub fn depth(&self, id: AccountId) -> Result<u8, Refuse> {
        Ok(self.rec(id)?.depth)
    }

    /// Current usage `(conns, held bytes, in flight)` charged to the account. A limiting account's counts include every account whose
    /// walk passes through it, which is all its descendants; an account with no limit of its own counts only what was charged to it
    /// directly (its own connections, holds, requests and records). A count above `u32::MAX` reads as `u32::MAX`.
    pub fn usage(&self, id: AccountId) -> Result<(u32, u32, u32), Refuse> {
        let a = self.rec(id)?;
        let s = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
        Ok((s(a.conns), s(a.held), s(a.inflight)))
    }

    /// Violations counted against the account itself.
    pub fn violations(&self, id: AccountId) -> Result<u32, Refuse> {
        Ok(self.rec(id)?.violations)
    }

    /// Count a protocol violation against the account.
    pub fn note_violation(&mut self, id: AccountId) {
        if let Some(a) = self.v.get_mut(&id.0) {
            a.violations = a.violations.saturating_add(1);
        }
    }

    /// Would charging `n` of `res` to `id` be refused? (The walk's check, without the charge.)
    fn can_charge(&self, id: AccountId, n: u64, res: Res) -> Result<(), Refuse> {
        self.rec(id)?;
        for (_, a) in self.walk(id) {
            if res.used(a).checked_add(n).is_none_or(|u| u > res.limit(a)) {
                return Err(Refuse::Quota);
            }
        }
        Ok(())
    }

    /// Add `n` to every account of the walk (after a successful check).
    fn apply(&mut self, id: AccountId, n: u64, res: Res) {
        let mut cur = Some(id);
        while let Some(c) = cur {
            self.visit(1);
            let a = self.at_mut(c);
            let up = a.up;
            *res.used_mut(a) += n;
            cur = up;
        }
    }

    /// Charge `n` of one resource to the account and its limiting ancestors; all or nothing.
    fn charge(&mut self, id: AccountId, n: u64, res: Res) -> Result<(), Refuse> {
        self.can_charge(id, n, res)?;
        self.apply(id, n, res);
        Ok(())
    }

    fn credit(&mut self, id: AccountId, n: u64, res: Res) {
        let mut cur = Some(id);
        while let Some(c) = cur {
            let Some(a) = self.v.get_mut(&c.0) else {
                return;
            };
            self.steps.fetch_add(1, Ordering::Relaxed);
            let up = a.up;
            let used = res.used_mut(a);
            *used = used.saturating_sub(n);
            cur = up;
        }
    }

    /// Would one more connection be admitted to `id` right now (no limit along the walk is reached)?
    pub fn would_admit_conn(&self, id: AccountId) -> bool {
        self.can_charge(id, 1, Res::Conns).is_ok()
    }

    /// The highest account along the walk of `id` that is at its connection limit: the one whose connections, its own and
    /// those of the accounts below it, stand in the way of another. `None` if none is (or there is no such account).
    pub fn full_for_conn(&self, id: AccountId) -> Option<AccountId> {
        self.rec(id).ok()?;
        let mut full = None;
        for (c, a) in self.walk(id) {
            if a.conns >= Res::Conns.limit(a) {
                full = Some(c);
            }
        }
        full
    }

    /// Is `id` the account `top` or one below it? (At most [`MAX_ACCOUNT_DEPTH`] steps.)
    pub fn is_within(&self, id: AccountId, top: AccountId) -> bool {
        let mut cur = Some(id);
        while let Some(c) = cur {
            self.visit(1);
            if c == top {
                return true;
            }
            cur = self.v.get(&c.0).and_then(|a| a.parent);
        }
        false
    }

    /// `top` and every account below it, depth first (nothing if `top` is not an account).
    pub fn subtree(&self, top: AccountId) -> Subtree<'_> {
        Subtree {
            acc: self,
            top,
            next: self.rec(top).ok().map(|_| top),
        }
    }

    pub fn charge_conn(&mut self, id: AccountId) -> Result<(), Refuse> {
        self.charge(id, 1, Res::Conns)
    }
    pub fn release_conn(&mut self, id: AccountId) {
        self.credit(id, 1, Res::Conns);
    }
    /// Would charging `bytes` of held bytes be refused? (The check of `charge_held`, without the charge.)
    pub fn can_charge_held(&self, id: AccountId, bytes: u32) -> Result<(), Refuse> {
        self.can_charge(id, u64::from(bytes), Res::Held)
    }
    /// Would one more connection be refused? (The check of `charge_conn`, without the charge.)
    pub fn can_charge_conn(&self, id: AccountId) -> Result<(), Refuse> {
        self.can_charge(id, 1, Res::Conns)
    }
    pub fn charge_held(&mut self, id: AccountId, bytes: u32) -> Result<(), Refuse> {
        self.charge(id, u64::from(bytes), Res::Held)
    }
    pub fn release_held(&mut self, id: AccountId, bytes: u32) {
        self.credit(id, u64::from(bytes), Res::Held);
    }
    /// Reserve `bytes` of stream buffers (S9); all or nothing along the walk.
    pub fn charge_stream(&mut self, id: AccountId, bytes: u64) -> Result<(), Refuse> {
        self.charge(id, bytes, Res::Stream)
    }
    pub fn release_stream(&mut self, id: AccountId, bytes: u64) {
        self.credit(id, bytes, Res::Stream);
    }
    /// Stream bytes reserved by the account (as `usage` says for the other counts).
    pub fn stream_usage(&self, id: AccountId) -> Result<u64, Refuse> {
        Ok(self.rec(id)?.stream)
    }
    /// How many stream bytes could be reserved for `id` now: the least `limit - usage` along the walk (`u64::MAX`: no limit anywhere).
    pub fn stream_left(&self, id: AccountId) -> u64 {
        let mut left = u64::MAX;
        if self.rec(id).is_err() {
            return 0;
        }
        for (_, a) in self.walk(id) {
            let lim = Res::Stream.limit(a);
            if lim != u64::MAX {
                left = left.min(lim.saturating_sub(a.stream));
            }
        }
        left
    }
    pub fn charge_inflight(&mut self, id: AccountId) -> Result<(), Refuse> {
        self.charge(id, 1, Res::Inflight)
    }
    pub fn release_inflight(&mut self, id: AccountId) {
        self.credit(id, 1, Res::Inflight);
    }
}

/// The walk of a charge: the account, then its limiting ancestors.
struct Walk<'a> {
    acc: &'a Accounts,
    cur: Option<AccountId>,
}

impl<'a> Iterator for Walk<'a> {
    type Item = (AccountId, &'a Acct);
    fn next(&mut self) -> Option<Self::Item> {
        let c = self.cur?;
        let a = self.acc.v.get(&c.0)?;
        self.acc.visit(1);
        self.cur = a.up;
        Some((c, a))
    }
}

/// An account and every account below it, depth first: the next is the first child, else the next sibling, else the next sibling of the
/// nearest ancestor that has one (never above `top`). No stack: the links and the parents are the state.
pub struct Subtree<'a> {
    acc: &'a Accounts,
    top: AccountId,
    next: Option<AccountId>,
}

impl Iterator for Subtree<'_> {
    type Item = AccountId;
    fn next(&mut self) -> Option<AccountId> {
        let cur = self.next?;
        self.acc.visit(1);
        let a = &self.acc.v[&cur.0];
        self.next = match a.first_child {
            Some(c) => Some(c),
            None => {
                let mut x = cur;
                loop {
                    if x == self.top {
                        break None;
                    }
                    let r = &self.acc.v[&x.0];
                    if let Some(s) = r.next_sibling {
                        break Some(s);
                    }
                    match r.parent {
                        Some(p) => x = p,
                        None => break None,
                    }
                }
            }
        };
        Some(cur)
    }
}
