//! The advisory lock table of a file server (STR13; S4-SPEC section 7, as amended 2026-12-20, item 6): the part of `LOCK`, `UNLOCK`, `TESTLOCK` and
//! `LOCK_CANCEL` that decides, with no I/O. One [`Locks`] is one kind of lock (a server keeps two, `fcntl`'s and `flock`'s, which do not see each other).
//!
//! **Owners and files.** An *owner* (a number the server makes: a connection) holds ranges of one file. Its own ranges never overlap each other and
//! split and merge as POSIX says: a range of the same kind that touches or overlaps a new one joins it, a range of the other kind is cut around it, and
//! unlocking cuts too. Ranges of different owners overlap only when both are shared.
//!
//! **Waiting.** A request that conflicts with a held range either fails ([`Reply::Busy`]) or is queued under a ticket. Nothing here blocks or sleeps: when a
//! release lets a queued request through, [`Sink::granted`] is called with the tag the request came with, and the server tells whoever waits. Requests
//! are granted in the order they were made among those that conflict: a request is granted only when no held range of another owner conflicts with it
//! and no earlier queued request that overlaps it does (another owner's that conflicts with it, or the same owner's of the other kind, which the later
//! request would override); one that is held up by a queued request only is queued too (or `Busy`, without `wait`). An owner's own requests never hold each
//! other up, and neither does a queued request that is itself held up by what the asker holds (it is behind the asker already: a downgrade, a lock again of
//! held bytes and an upgrade that waits for the other readers only are never refused for it). A release looks at the queued requests whose range overlaps what it released, through an interval index, and at no others; each such request
//! finds its earlier rivals through indexes that visit nothing but earlier ones (`Tree::overlapping_before`).
//!
//! **Deadlock.** With `detect` on, a request that would wait is refused ([`Reply::Deadlock`]) if the owners it waits for, and the processes they belong to (the
//! `token` an owner was opened with), wait in a circle. A process waits for the owners of the ranges that hold its request up, *and* for the owners of the earlier queued requests that do (a request waits
//! behind them too). The walk takes at most one step for each token, and at most a fixed budget of steps in all (past it the request is refused as `Refused::Limit`, a plain failure). Circles through another server are not seen. The token is what a client says it is
//! (no kernel object stands behind it on the wire today): a client that borrows another process's token can make a request of a third process that waits
//! on it be refused with `Deadlock` that is not one (it never grants a lock and never loses one); that is recorded as a weakness, not closed.
//!
//! **Memory.** Every allocation is `falloc`'s. A request that cannot get memory fails and changes nothing. What a queued request will need when it is
//! granted is made when it is queued, so a release never allocates. An owner holds at most `limit` records, counting a queued request as three (its grant
//! may split a range); an unlock that would split a range past the limit is refused as well.
#![no_std]
#![forbid(unsafe_code)]

mod tree;

use core::cell::Cell;
use falloc::{FMap, FSet, FVec, NoMemory, Reserved};
use tree::Tree;

pub type Owner = u64;
pub type Token = u64;
pub type FileId = u64;
pub type Ticket = u64;

/// The end of a range that runs to the end of the file, whatever its length.
pub const END: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Shared,
    Exclusive,
}

/// The bytes `start..end` (`end` exclusive, [`END`] for the file's end). Never empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub end: u64,
}

impl Range {
    pub fn new(start: u64, end: u64) -> Option<Range> {
        (start < end).then_some(Range { start, end })
    }
}

/// What a request came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Granted,
    /// Held by another owner, and the request does not wait.
    Busy,
    /// Queued: [`Sink::granted`] will be called with the request's tag, or [`Sink::dropped`] if it ends some other way.
    Queued(Ticket),
    /// Waiting would close a circle of owners.
    Deadlock,
}

/// Why a request was not taken in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    NoMemory,
    /// The owner holds, or waits for, as many ranges as it may.
    Limit,
    /// The owner was never opened.
    NoOwner,
}

impl From<NoMemory> for Refused {
    fn from(_: NoMemory) -> Refused {
        Refused::NoMemory
    }
}

/// What the table tells its server about queued requests.
pub trait Sink {
    /// The request that carried `tag` is to be granted: tell it. `false`: it cannot be told (its waiter has gone), it is not granted, and the sink has already
    /// released what the tag names (`dropped` is not called for it).
    fn granted(&mut self, tag: u64) -> bool;
    /// The request that carried `tag` ended without a grant (cancelled, its owner dropped, or not deliverable): release what the tag names.
    fn dropped(&mut self, tag: u64);
}

/// A held range that blocks a request (`TESTLOCK`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub range: Range,
    pub kind: Kind,
    pub owner: Owner,
    pub pid: u64,
}

#[derive(Clone, Copy)]
struct OwnerInfo {
    file: FileId,
    token: Token,
    pid: u64,
    holds: usize,
    waits: usize,
}

#[derive(Clone, Copy)]
struct Waiter {
    owner: Owner,
    token: Token,
    kind: Kind,
    range: Range,
    tag: u64,
}

/// One of an owner's records an operation touches.
#[derive(Clone, Copy)]
struct Piece {
    start: u64,
    end: u64,
    kind: Kind,
    /// Joined into the new range (same kind), not cut around it.
    merged: bool,
}

struct File {
    /// Each owner's ranges, by `(owner, start)`: value `(end, kind)`. Disjoint within an owner, same-kind neighbours merged.
    mine: FMap<(Owner, u64), (u64, Kind)>,
    /// The same ranges by `(start, owner)`, for the conflicts between owners: one index of the shared ranges and one of the exclusive.
    sh: Tree,
    ex: Tree,
    waiting: FMap<Ticket, Waiter>,
    /// The queued ranges by `(start, ticket)`, and the exclusive ones alone (a shared request is held up by an earlier exclusive one only).
    wtree: Tree,
    wex: Tree,
}

impl File {
    fn new(seed: &mut u32) -> File {
        let mut next = || {
            // (xorshift: every tree of the table starts from its own place in one sequence)
            let mut x = *seed;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *seed = x;
            x
        };
        File {
            mine: FMap::new(),
            sh: Tree::with_seed(next()),
            ex: Tree::with_seed(next()),
            waiting: FMap::new(),
            wtree: Tree::with_seed(next()),
            wex: Tree::with_seed(next()),
        }
    }

    fn is_empty(&self) -> bool {
        self.mine.is_empty() && self.waiting.is_empty()
    }

    fn add(&mut self, owner: Owner, start: u64, end: u64, kind: Kind) {
        self.mine
            .insert_reserved((owner, start), (end, kind))
            .reserved();
        let tree = match kind {
            Kind::Shared => &mut self.sh,
            Kind::Exclusive => &mut self.ex,
        };
        tree.insert(start, owner, end).reserved();
    }

    fn del(&mut self, owner: Owner, start: u64) {
        if let Some((_, kind)) = self.mine.remove(&(owner, start)) {
            let tree = match kind {
                Kind::Shared => &mut self.sh,
                Kind::Exclusive => &mut self.ex,
            };
            tree.remove(start, owner);
        }
    }

    /// Call `f(start, owner, end, kind)` for the ranges of other owners that conflict with `kind` on `r`, until it says `false`.
    fn conflicts(
        &self,
        owner: Owner,
        kind: Kind,
        r: Range,
        f: &mut dyn FnMut(u64, Owner, u64, Kind) -> bool,
    ) {
        let go = self.ex.overlapping(r.start, r.end, &mut |s, o, e| {
            o == owner || f(s, o, e, Kind::Exclusive)
        });
        if go && kind == Kind::Exclusive {
            self.sh.overlapping(r.start, r.end, &mut |s, o, e| {
                o == owner || f(s, o, e, Kind::Shared)
            });
        }
    }

    /// The conflicting range of another owner that starts first.
    fn first_conflict(
        &self,
        owner: Owner,
        kind: Kind,
        r: Range,
    ) -> Option<(u64, Owner, u64, Kind)> {
        let mut best: Option<(u64, Owner, u64, Kind)> = None;
        // (each index answers in key order: its first conflict is its lowest)
        let one = |tree: &Tree, k: Kind, best: &mut Option<(u64, Owner, u64, Kind)>| {
            tree.overlapping(r.start, r.end, &mut |s, o, e| {
                if o == owner {
                    return true;
                }
                if best.is_none_or(|b| s < b.0) {
                    *best = Some((s, o, e, k));
                }
                false
            });
        };
        one(&self.ex, Kind::Exclusive, &mut best);
        if kind == Kind::Exclusive {
            one(&self.sh, Kind::Shared, &mut best);
        }
        best
    }

    /// Call `f(owner)` for the owners of the queued requests, made before `before`, that hold up a request of `owner` for `kind` on `r`, until it says `false`:
    /// another owner's that conflicts with it, or one of the same owner of the other kind (which the later request would override). A shared request is held up
    /// by exclusive requests only; an exclusive one by all but its own owner's exclusive ones (an owner has few of those: its limit).
    fn rivals(
        &self,
        owner: Owner,
        kind: Kind,
        r: Range,
        before: Ticket,
        f: &mut dyn FnMut(Owner) -> bool,
    ) {
        let tree = match kind {
            Kind::Shared => &self.wex,
            Kind::Exclusive => &self.wtree,
        };
        tree.overlapping_before(r.start, r.end, before, &mut |_, id, _| {
            let Some(o) = self.waiting.get(&id) else {
                return true;
            };
            if kind == Kind::Exclusive && o.owner == owner && o.kind == Kind::Exclusive {
                return true;
            }
            // (a request that is itself held up by what the asker holds is behind the asker already: going first reorders nothing, and waiting for it would
            // make a circle of the asker's own making: a downgrade, a lock again of what it holds, an upgrade that waits for the other readers only)
            if o.owner != owner && self.holds_against(owner, o) {
                return true;
            }
            f(o.owner)
        });
    }

    /// Does `owner` hold a range that conflicts with the queued request `w` (so that `w` waits for `owner`)?
    fn holds_against(&self, owner: Owner, w: &Waiter) -> bool {
        let clash = |k: Kind| k == Kind::Exclusive || w.kind == Kind::Exclusive;
        if let Some((&(_, _), &(e, k))) = self
            .mine
            .range((owner, 0)..(owner, w.range.start))
            .next_back()
        {
            if e > w.range.start && clash(k) {
                return true;
            }
        }
        self.mine
            .range((owner, w.range.start)..(owner, w.range.end))
            .any(|(_, &(_, k))| clash(k))
    }

    /// Is a request of `owner` for `kind` on `r` (queued under `t`, or not yet: `t` is then `Ticket::MAX`) held up by a held range or by an earlier queued one?
    fn blocked(&self, owner: Owner, kind: Kind, r: Range, t: Ticket) -> bool {
        if self.first_conflict(owner, kind, r).is_some() {
            return true;
        }
        let mut b = false;
        self.rivals(owner, kind, r, t, &mut |_| {
            b = true;
            false
        });
        b
    }
}

/// The records of `owner` that an operation on `r` touches, into `out`; the hull the new range will have. `kind` is `None` for an unlock.
fn plan(
    file: &File,
    owner: Owner,
    kind: Option<Kind>,
    r: Range,
    out: &mut FVec<Piece>,
) -> (u64, u64) {
    out.clear();
    let (mut hs, mut he) = (r.start, r.end);
    let mut consider = |ls: u64, le: u64, lk: Kind, out: &mut FVec<Piece>| {
        let same = kind == Some(lk);
        let overlaps = ls < r.end && le > r.start;
        if same || overlaps {
            if same {
                hs = hs.min(ls);
                he = he.max(le);
            }
            // (the room is the owner's own count, which is at most the limit: the vector was made with it)
            out.try_push(Piece {
                start: ls,
                end: le,
                kind: lk,
                merged: same,
            })
            .reserved();
        }
    };
    // the last record that starts before `r`: the only one of those that can reach it
    if let Some((&(_, ls), &(le, lk))) = file.mine.range((owner, 0)..(owner, r.start)).next_back() {
        if le >= r.start {
            consider(ls, le, lk, out);
        }
    }
    for (&(_, ls), &(le, lk)) in file.mine.range((owner, r.start)..=(owner, r.end)) {
        consider(ls, le, lk, out);
    }
    (hs, he)
}

/// How many records the operation adds, and how many it takes away.
fn delta(pieces: &[Piece], kind: Option<Kind>, r: Range) -> (usize, usize) {
    let mut added = usize::from(kind.is_some());
    for p in pieces.iter().filter(|p| !p.merged) {
        added += usize::from(p.start < r.start) + usize::from(p.end > r.end);
    }
    (added, pieces.len())
}

/// Apply the plan. The room must have been made.
fn apply(
    file: &mut File,
    owner: Owner,
    kind: Option<Kind>,
    r: Range,
    hull: (u64, u64),
    pieces: &[Piece],
) {
    for p in pieces {
        file.del(owner, p.start);
    }
    for p in pieces.iter().filter(|p| !p.merged) {
        if p.start < r.start {
            file.add(owner, p.start, r.start, p.kind);
        }
        if p.end > r.end {
            file.add(owner, r.end, p.end, p.kind);
        }
    }
    if let Some(k) = kind {
        file.add(owner, hull.0, hull.1, k);
    }
}

/// The lock table of one kind of lock.
pub struct Locks {
    limit: usize,
    detect: bool,
    files: FMap<FileId, File>,
    owners: FMap<Owner, OwnerInfo>,
    /// The queued requests of each owner and of each process (by token), for cancelling, dropping and the deadlock walk. Tokens only with `detect`.
    by_owner: FSet<(Owner, Ticket)>,
    by_token: FMap<(Token, Ticket), FileId>,
    next_ticket: u64,
    seed: u32,
    waiting_total: usize,
    /// Scratch, made once or with each queued request: nothing allocates on a release.
    pieces: FVec<Piece>,
    tickets: FVec<Ticket>,
    ranges: FVec<(u64, u64)>,
    /// Queued requests a release looked at to see whether they could go on (a test reads it).
    examined: Cell<u64>,
}

impl Locks {
    /// A table in which an owner may hold `limit` records (at least 4). `detect`: refuse a request whose wait would close a circle.
    pub const fn new(limit: usize, detect: bool) -> Locks {
        Locks {
            limit: if limit < 4 { 4 } else { limit },
            detect,
            files: FMap::new(),
            owners: FMap::new(),
            by_owner: FSet::new(),
            by_token: FMap::new(),
            next_ticket: 0,
            seed: 0x2545_f491,
            waiting_total: 0,
            pieces: FVec::new(),
            tickets: FVec::new(),
            ranges: FVec::new(),
            examined: Cell::new(0),
        }
    }

    /// Mix `s` (something a client cannot know) into where the trees' priorities start, so that no client can choose keys that shape one.
    pub fn seed(&mut self, s: u64) {
        let x = self.seed ^ (s as u32) ^ ((s >> 32) as u32).rotate_left(11);
        self.seed = if x == 0 { 0x2545_f491 } else { x };
    }

    /// The scratch every operation uses, made once (by the first owner): an owner holds at most `limit` records, so these are never too small.
    fn ensure_scratch(&mut self) -> Result<(), NoMemory> {
        if self.pieces.capacity() < self.limit + 4 {
            self.pieces.try_reserve_exact(self.limit + 4)?;
        }
        if self.ranges.capacity() < 2 * self.limit + 8 {
            self.ranges.try_reserve_exact(2 * self.limit + 8)?;
        }
        Ok(())
    }

    /// Queued requests the releases have looked at since the table was made.
    pub fn examined(&self) -> u64 {
        self.examined.get()
    }

    /// Queued requests, in all.
    pub fn waiting(&self) -> usize {
        self.waiting_total
    }

    /// Owners opened and not dropped.
    pub fn owners(&self) -> usize {
        self.owners.len()
    }

    /// Files with a range held or a request queued.
    pub fn files(&self) -> usize {
        self.files.len()
    }

    /// Make `owner` known: it will hold ranges of `file`. `token` names its process (owners of one process share it), `pid` is reported by `TESTLOCK`.
    pub fn open_owner(
        &mut self,
        owner: Owner,
        file: FileId,
        token: Token,
        pid: u64,
    ) -> Result<(), NoMemory> {
        self.ensure_scratch()?;
        self.owners.reserve(1)?;
        let info = OwnerInfo {
            file,
            token,
            pid,
            holds: 0,
            waits: 0,
        };
        self.owners.insert_reserved(owner, info)?;
        Ok(())
    }

    pub fn has_owner(&self, owner: Owner) -> bool {
        self.owners.contains_key(&owner)
    }

    /// The kind of the first record `owner` holds (a table of whole-file locks, `flock`'s, has one record at most).
    pub fn held_kind(&self, owner: Owner) -> Option<Kind> {
        let info = self.owners.get(&owner)?;
        let file = self.files.get(&info.file)?;
        file.mine
            .range((owner, 0)..=(owner, END))
            .next()
            .map(|(_, &(_, k))| k)
    }

    /// Call `f(range, kind)` for each record `owner` holds, in order (a test's view).
    pub fn held(&self, owner: Owner, f: &mut dyn FnMut(Range, Kind)) {
        let Some(file) = self
            .owners
            .get(&owner)
            .and_then(|i| self.files.get(&i.file))
        else {
            return;
        };
        for (&(_, s), &(e, k)) in file.mine.range((owner, 0)..=(owner, END)) {
            f(Range { start: s, end: e }, k);
        }
    }

    fn file_mut_or_make(&mut self, fid: FileId) -> Result<(), NoMemory> {
        if !self.files.contains_key(&fid) {
            self.files.reserve(1)?;
            let f = File::new(&mut self.seed);
            self.files.insert_reserved(fid, f)?;
        }
        Ok(())
    }

    /// Drop the file's record if nothing is held or queued on it.
    fn reap(&mut self, fid: FileId) {
        if self.files.get(&fid).is_some_and(File::is_empty) {
            self.files.remove(&fid);
        }
    }

    /// Ask for `r` of `owner`'s file. With `wait` (a tag the sink gets back) a request that conflicts is queued; without it, it is `Busy`.
    pub fn request(
        &mut self,
        owner: Owner,
        kind: Kind,
        r: Range,
        wait: Option<u64>,
        sink: &mut dyn Sink,
    ) -> Result<Reply, Refused> {
        let info = *self.owners.get(&owner).ok_or(Refused::NoOwner)?;
        let blocked = self
            .files
            .get(&info.file)
            .is_some_and(|f| f.blocked(owner, kind, r, Ticket::MAX));
        if !blocked {
            self.hold(owner, kind, r, sink)?;
            return Ok(Reply::Granted);
        }
        let Some(tag) = wait else {
            return Ok(Reply::Busy);
        };
        if info.holds + 3 * (info.waits + 1) > self.limit {
            return Err(Refused::Limit);
        }
        if self.detect && self.would_deadlock(info.token, info.file, owner, kind, r)? {
            return Ok(Reply::Deadlock);
        }
        match self.enqueue(info, owner, kind, r, tag) {
            Ok(t) => Ok(Reply::Queued(t)),
            Err(e) => {
                self.reap(info.file);
                Err(e.into())
            }
        }
    }

    /// Queue a request, with everything its later grant will need made first: on a refusal nothing has changed.
    fn enqueue(
        &mut self,
        info: OwnerInfo,
        owner: Owner,
        kind: Kind,
        r: Range,
        tag: u64,
    ) -> Result<Ticket, NoMemory> {
        self.file_mut_or_make(info.file)?;
        let waits_after = self.waiting_total + 1;
        self.by_owner.reserve(1)?;
        if self.detect {
            self.by_token.reserve(1)?;
        }
        self.tickets.try_reserve(waits_after)?;
        let file = self.files.get_mut(&info.file).ok_or(NoMemory)?;
        let w = file.waiting.len() + 1;
        file.waiting.reserve(1)?;
        file.wtree.fit(w)?;
        file.wex.fit(w)?;
        let promise = file.mine.len() + 3 + 3 * w;
        file.mine.fit_for(promise)?;
        file.sh.fit(promise)?;
        file.ex.fit(promise)?;
        self.next_ticket += 1;
        let t = self.next_ticket;
        file.waiting
            .insert_reserved(
                t,
                Waiter {
                    owner,
                    token: info.token,
                    kind,
                    range: r,
                    tag,
                },
            )
            .reserved();
        file.wtree.insert(r.start, t, r.end).reserved();
        if kind == Kind::Exclusive {
            file.wex.insert(r.start, t, r.end).reserved();
        }
        self.by_owner.insert_reserved((owner, t)).reserved();
        if self.detect {
            self.by_token
                .insert_reserved((info.token, t), info.file)
                .reserved();
        }
        self.waiting_total += 1;
        if let Some(i) = self.owners.get_mut(&owner) {
            i.waits += 1;
        }
        Ok(t)
    }

    /// Give `owner` `kind` over `r`, merging and cutting its own records; then let go of what that lets queued requests have.
    fn hold(
        &mut self,
        owner: Owner,
        kind: Kind,
        r: Range,
        sink: &mut dyn Sink,
    ) -> Result<(), Refused> {
        let info = *self.owners.get(&owner).ok_or(Refused::NoOwner)?;
        self.file_mut_or_make(info.file)?;
        let Some(file) = self.files.get_mut(&info.file) else {
            return Err(Refused::NoMemory);
        };
        let hull = plan(file, owner, Some(kind), r, &mut self.pieces);
        let (added, removed) = delta(&self.pieces, Some(kind), r);
        let holds = info.holds + added - removed;
        if holds + 3 * info.waits > self.limit {
            self.reap(info.file);
            return Err(Refused::Limit);
        }
        let Some(file) = self.files.get_mut(&info.file) else {
            return Err(Refused::NoMemory);
        };
        let promise = file.mine.len() + 3 + 3 * file.waiting.len();
        let fitted = file
            .mine
            .fit_for(promise)
            .and_then(|()| file.sh.fit(promise))
            .and_then(|()| file.ex.fit(promise));
        if fitted.is_err() {
            self.reap(info.file);
            return Err(Refused::NoMemory);
        }
        // (only a downgrade lets others in: the bytes of an exclusive range of the owner's that became shared)
        self.ranges.clear();
        if kind == Kind::Shared {
            for p in self.pieces.iter().filter(|p| p.kind == Kind::Exclusive) {
                self.ranges
                    .try_push((p.start.max(r.start), p.end.min(r.end)))
                    .reserved();
            }
        }
        apply(file, owner, Some(kind), r, hull, &self.pieces);
        if let Some(i) = self.owners.get_mut(&owner) {
            i.holds = holds;
        }
        for i in 0..self.ranges.len() {
            let (a, b) = self.ranges[i];
            self.regrant(info.file, a, b, sink);
        }
        Ok(())
    }

    /// Let `owner` go of what it holds in `r`. `Err` only when cutting a range in two finds no memory.
    pub fn unlock(&mut self, owner: Owner, r: Range, sink: &mut dyn Sink) -> Result<(), Refused> {
        let info = *self.owners.get(&owner).ok_or(Refused::NoOwner)?;
        let Some(file) = self.files.get_mut(&info.file) else {
            return Ok(());
        };
        plan(file, owner, None, r, &mut self.pieces);
        let (added, removed) = delta(&self.pieces, None, r);
        if added > removed {
            // (cutting a range in two makes a record: the owner's limit holds for that too)
            if info.holds + added - removed + 3 * info.waits > self.limit {
                self.reap(info.file);
                return Err(Refused::Limit);
            }
            let promise = file.mine.len() + 3 + 3 * file.waiting.len();
            file.mine.fit_for(promise)?;
            file.sh.fit(promise)?;
            file.ex.fit(promise)?;
        }
        // (what is let go of is the pieces of the owner's own ranges inside `r`, not all of `r`: only queued requests that overlap those can go on)
        self.ranges.clear();
        for p in self.pieces.iter() {
            self.ranges
                .try_push((p.start.max(r.start), p.end.min(r.end)))
                .reserved();
        }
        apply(file, owner, None, r, (r.start, r.end), &self.pieces);
        let holds = info.holds + added - removed;
        if let Some(i) = self.owners.get_mut(&owner) {
            i.holds = holds;
        }
        for i in 0..self.ranges.len() {
            let (a, b) = self.ranges[i];
            self.regrant(info.file, a, b, sink);
        }
        self.reap(info.file);
        Ok(())
    }

    /// The range of another owner that would stop `owner` from taking `r` as `kind`, if any, the first by start.
    pub fn test(&self, owner: Owner, kind: Kind, r: Range) -> Option<Conflict> {
        let info = self.owners.get(&owner)?;
        let file = self.files.get(&info.file)?;
        let (s, o, e, k) = file.first_conflict(owner, kind, r)?;
        Some(Conflict {
            range: Range { start: s, end: e },
            kind: k,
            owner: o,
            pid: self.owners.get(&o).map_or(0, |i| i.pid),
        })
    }

    /// End the queued request `ticket` of `owner`: whether it was still queued (if not, it was granted, or was never `owner`'s).
    pub fn cancel(&mut self, owner: Owner, ticket: Ticket, sink: &mut dyn Sink) -> bool {
        if !self.by_owner.contains(&(owner, ticket)) {
            return false;
        }
        let Some(fid) = self.owners.get(&owner).map(|i| i.file) else {
            return false;
        };
        let Some(w) = self
            .files
            .get(&fid)
            .and_then(|f| f.waiting.get(&ticket))
            .copied()
        else {
            return false;
        };
        self.dequeue(fid, ticket, &w);
        sink.dropped(w.tag);
        self.regrant(fid, w.range.start, w.range.end, sink);
        self.reap(fid);
        true
    }

    /// The owner is gone (its connection ended): its ranges are released and its queued requests dropped, and what that lets others have is granted.
    pub fn drop_owner(&mut self, owner: Owner, sink: &mut dyn Sink) {
        let Some(info) = self.owners.remove(&owner) else {
            return;
        };
        let fid = info.file;
        self.ranges.clear();
        // its queued requests
        self.drop_waits(owner, fid, sink);
        // its ranges
        if let Some(file) = self.files.get_mut(&fid) {
            plan(
                file,
                owner,
                None,
                Range { start: 0, end: END },
                &mut self.pieces,
            );
            for p in self.pieces.iter() {
                file.del(owner, p.start);
                self.ranges.try_push((p.start, p.end)).reserved();
            }
        }
        for i in 0..self.ranges.len() {
            let (a, b) = self.ranges[i];
            self.regrant(fid, a, b, sink);
        }
        self.reap(fid);
    }

    /// End every queued request of `owner`, telling the sink; the ranges they asked for are left in `self.ranges` (which the caller cleared) to be regranted.
    fn drop_waits(&mut self, owner: Owner, fid: FileId, sink: &mut dyn Sink) {
        self.tickets.clear();
        for &(_, t) in self.by_owner.range((owner, 0)..=(owner, END)) {
            self.tickets.try_push(t).reserved();
        }
        for i in 0..self.tickets.len() {
            let t = self.tickets[i];
            if let Some(w) = self
                .files
                .get(&fid)
                .and_then(|f| f.waiting.get(&t))
                .copied()
            {
                self.dequeue_of(fid, t, &w);
                sink.dropped(w.tag);
                self.ranges
                    .try_push((w.range.start, w.range.end))
                    .reserved();
            }
        }
    }

    /// End every queued request of `owner` (its ranges stay): what they held back is granted.
    pub fn cancel_all(&mut self, owner: Owner, sink: &mut dyn Sink) {
        let Some(fid) = self.owners.get(&owner).map(|i| i.file) else {
            return;
        };
        self.ranges.clear();
        self.drop_waits(owner, fid, sink);
        for i in 0..self.ranges.len() {
            let (a, b) = self.ranges[i];
            self.regrant(fid, a, b, sink);
        }
        self.reap(fid);
    }

    /// Take a queued request out of every index.
    fn dequeue(&mut self, fid: FileId, t: Ticket, w: &Waiter) {
        self.dequeue_of(fid, t, w);
    }

    fn dequeue_of(&mut self, fid: FileId, t: Ticket, w: &Waiter) {
        if let Some(file) = self.files.get_mut(&fid) {
            file.waiting.remove(&t);
            file.wtree.remove(w.range.start, t);
            if w.kind == Kind::Exclusive {
                file.wex.remove(w.range.start, t);
            }
        }
        self.by_owner.remove(&(w.owner, t));
        if self.detect {
            self.by_token.remove(&(w.token, t));
        }
        self.waiting_total = self.waiting_total.saturating_sub(1);
        if let Some(i) = self.owners.get_mut(&w.owner) {
            i.waits = i.waits.saturating_sub(1);
        }
    }

    /// Grant what a release of `lo..hi` lets through: the queued requests that overlap it, in the order they were made, and (when one cannot be told)
    /// what its removal lets through in turn.
    fn regrant(&mut self, fid: FileId, mut lo: u64, mut hi: u64, sink: &mut dyn Sink) {
        loop {
            let Some(file) = self.files.get(&fid) else {
                return;
            };
            if file.waiting.is_empty() {
                return;
            }
            self.tickets.clear();
            {
                let tickets = &mut self.tickets;
                // (the room for every queued request was made when it was queued)
                file.wtree.overlapping(lo, hi, &mut |_, id, _| {
                    tickets.try_push(id).reserved();
                    true
                });
            }
            self.tickets.sort_unstable();
            // (another pass over what a grant or a dropped request freed)
            let mut dead = false;
            for i in 0..self.tickets.len() {
                let t = self.tickets[i];
                let Some(file) = self.files.get(&fid) else {
                    return;
                };
                let Some(w) = file.waiting.get(&t).copied() else {
                    continue;
                };
                self.examined.set(self.examined.get() + 1);
                if file.blocked(w.owner, w.kind, w.range, t) {
                    continue;
                }
                self.dequeue_of(fid, t, &w);
                // (a waiter that cannot be told is not granted: the sink has let go of its tag)
                if sink.granted(w.tag) {
                    self.grant(fid, &w);
                }
                // (what this request held back is free to go on: a later request that waited behind it, or a shared range that took the place of an exclusive one)
                lo = lo.min(w.range.start);
                hi = hi.max(w.range.end);
                // (a grant gives its owner a range: the owner's other requests are no longer held up by queued ones that wait for that range, wherever they are)
                if let Some(file) = self.files.get(&fid) {
                    for &(_, t2) in self.by_owner.range((w.owner, 0)..=(w.owner, END)) {
                        if let Some(o) = file.waiting.get(&t2) {
                            lo = lo.min(o.range.start);
                            hi = hi.max(o.range.end);
                        }
                    }
                }
                dead = true;
            }
            if !dead {
                return;
            }
        }
    }

    /// Make a queued request's range its owner's (the room was made when it was queued).
    fn grant(&mut self, fid: FileId, w: &Waiter) {
        let Some(file) = self.files.get_mut(&fid) else {
            return;
        };
        let hull = plan(file, w.owner, Some(w.kind), w.range, &mut self.pieces);
        let (added, removed) = delta(&self.pieces, Some(w.kind), w.range);
        apply(file, w.owner, Some(w.kind), w.range, hull, &self.pieces);
        if let Some(i) = self.owners.get_mut(&w.owner) {
            i.holds = i.holds + added - removed;
        }
    }

    /// Would `owner` (of the process `t0`) waiting for `r` close a circle? Each token is taken once.
    fn would_deadlock(
        &self,
        t0: Token,
        fid: FileId,
        owner: Owner,
        kind: Kind,
        r: Range,
    ) -> Result<bool, Refused> {
        let mut walk = Walk {
            t0,
            stack: FVec::new(),
            seen: FSet::new(),
            fail: false,
            cycle: false,
            steps: 0,
            over: false,
        };
        if let Some(file) = self.files.get(&fid) {
            self.push_holders(file, owner, kind, r, Ticket::MAX, &mut walk);
        }
        while !walk.fail && !walk.cycle {
            let Some(tok) = walk.stack.pop() else {
                break;
            };
            for (&(_, t), &fid2) in self.by_token.range((tok, 0)..=(tok, END)) {
                let Some(file) = self.files.get(&fid2) else {
                    continue;
                };
                let Some(w) = file.waiting.get(&t) else {
                    continue;
                };
                self.push_holders(file, w.owner, w.kind, w.range, t, &mut walk);
                if walk.fail || walk.cycle {
                    break;
                }
            }
        }
        if walk.over {
            return Err(Refused::Limit);
        }
        if walk.fail {
            return Err(Refused::NoMemory);
        }
        Ok(walk.cycle)
    }

    /// Note that the process of owner `o` is waited for: a cycle if it is the walk's own, else to be walked once. `false`: stop.
    fn note(&self, o: Owner, walk: &mut Walk) -> bool {
        walk.steps += 1;
        if walk.steps > WALK_BUDGET {
            walk.over = true;
            walk.fail = true;
            return false;
        }
        let Some(tok) = self.owners.get(&o).map(|i| i.token) else {
            return true;
        };
        if tok == walk.t0 {
            walk.cycle = true;
            return false;
        }
        match walk.seen.try_insert(tok) {
            Ok(true) => {
                if walk.stack.try_push(tok).is_err() {
                    walk.fail = true;
                    return false;
                }
            }
            Ok(false) => {}
            Err(_) => {
                walk.fail = true;
                return false;
            }
        }
        true
    }

    /// The processes that a request of `skip` for `kind` on `r` of `file` (queued under `before`, or not yet) waits for: the holders of what it runs into,
    /// and the owners of the earlier queued requests that hold it up. Its own owner's are not waited for. Each process is taken once.
    fn push_holders(
        &self,
        file: &File,
        skip: Owner,
        kind: Kind,
        r: Range,
        before: Ticket,
        walk: &mut Walk,
    ) {
        file.conflicts(skip, kind, r, &mut |_, o, _, _| self.note(o, walk));
        if walk.fail || walk.cycle {
            return;
        }
        file.rivals(skip, kind, r, before, &mut |o| {
            if o == skip {
                walk.steps += 1;
                return walk.steps <= WALK_BUDGET || {
                    walk.over = true;
                    walk.fail = true;
                    false
                };
            }
            self.note(o, walk)
        });
    }
}

/// The state of a deadlock walk.
struct Walk {
    t0: Token,
    stack: FVec<Token>,
    seen: FSet<Token>,
    fail: bool,
    cycle: bool,
    /// Steps taken (processes and queued requests looked at), against [`WALK_BUDGET`].
    steps: usize,
    over: bool,
}

/// The most steps a deadlock check takes: past it the request is refused as `Limit` (a plain failure) rather than the check being left to grow with other clients' queues.
const WALK_BUDGET: usize = 20_000;
