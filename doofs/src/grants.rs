//! What `fsd` does with the requests for leave to dirty pages (STR10; `docs/reference/SYSCALLS.md` "Grants", `work/STR10.md`): the pure half, behind the kernel's calls (`cache::Pages`) and the file
//! system (`Fs`), so that a host test can drive it with a model of both.
//!
//! **The rules it keeps**
//!
//! * **Blocks are promised before a page can go dirty** (ST7: no page goes dirty without a grant, so every dirty page has a promise). A request names the first page that lacks leave and the bytes
//!   the write wants; the server grants `max(asked, 64 pages)` (at most [`MAX_GRANT_PAGES`]) in **records of at most 64 pages, one promise each** (`Fs::reserve_pages`; **one promise is spent by
//!   exactly one transaction**), or as many as fit. Short of blocks it takes back the **spare grants** first (never a fresh one, see `Rec::fresh`), oldest first (`pager_revoke`: the unspent pages come back, a record none of whose pages
//!   was spent gives its whole promise back and one with some spent is priced again for those), then commits once (what a transaction retired becomes free), and only then refuses with `NO_SPACE`
//!   (a full disk is a refusal at the write, never after it).
//! * **The dirty budget** (a tenth of RAM for the volume; the figure is the server's): at the budget the server is to write back at once ([`Grants::wants_writeback`]). At twice the budget, after
//!   the spare grants were taken back, a request with 0 (a stream write) is granted as far as the budget allows and the rest refused at once with `BUDGET` (the library asks the server to make
//!   room, 2b), except that **a request with 0 for a page a held fault waits on is granted its page** (the grant satisfies the fault, and spares the kernel a second request: a refusal with `BUDGET` ends only the calls that wait for a page, B3), and a fault's request (1) is **held**, in the one queue, while a writeback is under way, and granted when it ends: a request that says it is a fault is never refused for the budget. A
//!   fault that joins a key a call asked for first (or a call that joins one before its request was written) reaches the server as a call (0): the refusal of the call ends the call only, and the kernel asks again for the fault, as a fault (STR10, B3).
//! * **`MakeRoom`** ([`Grants::make_room`], OD451; S4-SPEC section 7 as amended 2026-12-21 (second)): a writer that was refused (`BUDGET`) or is at its job's limit (`QUOTA`) asks the server to write back.
//!   The request waits **in the one queue with the held faults**, served in the order it came (the reply is parked: `fsd` answers others between records). `BUDGET`: it writes back, a record
//!   at a time, what was dirty **when the request arrived** until some of the range fits the budget, **grants that part before it answers**, or until none of that is left (then it allows nothing). `QUOTA`: it writes
//!   back **all** that was dirty when it arrived and allows the range. **Why it cannot deadlock** (the writer waits in a `channel_call`, which lends its priority): the server never waits for a
//!   client (no request of a client is a precondition of a record's writeback), a record with a dirty page is written by the pass whatever any writer does with its own grants (spare grants are taken back first; the pages a stream write's or
//!   fault's request asked for are **fresh** (T394): nothing takes them back or writes them until a page is seen dirty in them, the kernel says the grant went unused (`unused`) or the file closes, and a request that finds the room held by one waits in `MakeRoom`. The grant a `MakeRoom` itself makes is never fresh: no notice follows it, so a client that asks and never writes pins nothing), each request writes only what was dirty at its arrival (so a steady writer cannot keep it waiting for ever), and a failing disk ends it
//!   with the error (host test `a_dead_disk_ends_make_room_with_its_error`, `doofs/tests/cache.rs`; the suite has no test of it: the rig's disk does not fail on demand). **Order is the guarantee a writer has of the room it was given**: the grant is made before the answer, but it is a spare until its writer stores a page, and a heavy writer's request that finds the budget full takes spares back (that writer is then refused and asks again, in its turn): `MakeRoom` promises first-come order and progress, not that the grant survives. The pages held by another file server are not written back for this one, and at a job's own limit a sibling can take the room first: both accepted.
//! * **Writeback is a record at a time** ([`Grants::step`]): the record's unspent pages are revoked, the dirty pages of its range written in one transaction (`Cache::write_back`) and the promise's
//!   rest given back. The server yields between steps. A step that fails (`NO_SPACE`, a device error) leaves the pages dirty (`pager_writeback_fail`), the promise whole and the record where it was: the
//!   file stays on the list, a later step and `sync` try again, and `sync` answers the error.
//! * **The list of files that have records is the list of files that may be dirty** (every dirty page has a grant): a whole-volume sync needs no scan of the VMOs.

use crate::cache::{Back, Cache, OpError, Pages, PAGE};
use crate::{Fs, NodeId, Reservation, MAX_RUN_PAGES};
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use fsfmt::Device;

/// The most records a `MakeRoom` looks at (one `dirty` query each) when it arrives.
pub const ARRIVAL_SCAN: usize = 256;

/// The records the promises of **one request** write on the request path in all (a transaction each, with no yield between; both rounds of `promise` share the count, a failed write is not counted but its file is not tried again in the request): the rest is the pass's, and the request is refused for the budget. `settle` writes a few more of the request's own file.
pub const PROMISE_WRITES: usize = 4;

/// The most pages one request is granted (a write wanting more asks again for the rest).
pub const MAX_GRANT_PAGES: u64 = 256;

/// The kernel statuses a refusal carries (`abi::status::Status`).
pub mod status {
    pub const QUOTA: i32 = -15;
    pub const NO_SPACE: i32 = -19;
    pub const BUDGET: i32 = -20;
}

/// What became of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// `pages` pages were granted from the first page the request named.
    Granted(u64),
    /// The writes waiting for the page were failed with the status.
    Refused(i32),
    /// A fault's request kept in the queue until the writeback under way ends.
    Held,
}

/// What a step of the writeback did.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// A record was written back (`Back`: the bytes, pages and the one transaction).
    Done(NodeId, Back),
    /// A record could not be written: its pages are dirty again and its promise whole.
    Failed(NodeId, OpError),
    /// Nothing is left to try in this pass.
    Idle,
}

/// One grant of at most 64 pages with its promise.
struct Rec {
    /// A number no other record has had (`MakeRoom` names the records that were dirty when it arrived).
    id: u64,
    first: u64,
    pages: u64,
    /// The pages of it that may be dirty (not taken back).
    counted: u64,
    revoked: bool,
    /// **Fresh** (T394): the number of its leading pages (the pages a request asked for) that a writer holds the grant of and has stored nothing under, 0 when none. No path takes those pages back or writes the
    /// record until a dirty page is seen in it, the kernel says the grant went unused (`unused`), or the file closes. The speculative tail of a grant (the pages past the ones asked for) is an ordinary spare: it is taken
    /// back when room is needed. A grant made for a `MakeRoom` is never fresh (no notice follows it: its writer may never write).
    fresh: u64,
    promise: Option<Reservation>,
}

/// A fault's request kept until the writeback ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FaultHeld {
    node: NodeId,
    offset: u64,
    length: u64,
}

/// Why a writer asks for room (`MakeRoom`'s `why`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The server's own dirty budget refused the write.
    Budget,
    /// The writer's job is at its limit.
    Quota,
}

/// What ended a `MakeRoom` badly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomError {
    /// A writeback failed (the disk, the file system) and nothing more can be tried.
    Op(OpError),
    /// A status of the kernel's or the server's own (`NO_SPACE` for a refused promise).
    Status(i32),
    /// The file went (unlinked and closed) while the request waited.
    Gone,
    /// The file's end, which an append asks for, could not be read from the kernel: nothing is granted at a guess.
    Query,
}

/// A finished `MakeRoom`: the caller's tag, and the bytes of the range from its start that are allowed (granted already) and the bytes written back while it waited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomDone {
    pub tag: u64,
    pub result: Result<(u64, u64), RoomError>,
}

/// A `MakeRoom` request waiting in the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RoomReq {
    tag: u64,
    node: NodeId,
    /// The range's first byte (`None`: the file's end as it is when the request is looked at) and its length.
    offset: Option<u64>,
    length: u64,
    why: Why,
    /// The records that were dirty when the request arrived (their ids): it waits until none of them is left.
    pending: BTreeSet<u64>,
    /// `written_bytes` when it arrived.
    written_from: u64,
}

/// What waits in the queue: a fault's request, held while a writeback is under way, or a writer's `MakeRoom`. One queue, served in the order they came.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Held {
    Fault(FaultHeld),
    Room(RoomReq),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GrantStats {
    pub requests: u64,
    pub granted_pages: u64,
    pub refused_budget: u64,
    pub refused_space: u64,
    pub held: u64,
    pub over_budget_for_a_fault: u64,
    pub revoked_files: u64,
    pub commits: u64,
    pub transactions: u64,
    pub steps_failed: u64,
}

pub struct Grants {
    /// The dirty budget, in pages: the most pages that may be dirty or granted (twice it is the limit).
    budget: u64,
    /// The pages that may be dirty now: the sum of the records' `counted`.
    total: u64,
    files: BTreeMap<NodeId, Vec<Rec>>,
    /// Files with records, oldest grant first (a stamp each).
    order: BTreeMap<u64, NodeId>,
    stamps: BTreeMap<NodeId, u64>,
    /// Files with a record not yet taken back, oldest grant first: the spare grants.
    spare: BTreeMap<u64, NodeId>,
    stamp: u64,
    held: VecDeque<Held>,
    /// A writeback pass is under way: a fault's request over the limit is held.
    writing: bool,
    /// `serve_held` is running a held request again: a request that finds the limit reached does not start a writeback of its own then (the pass it waited for has ended).
    serving: bool,
    /// The file a request is for while it is served: its own spare grants are not taken back to make room for it (a write larger than the room looks at the whole of itself before its first byte, so the grants of its
    /// first part are what it waits to use, and a server that took them back would be asked for them again, for ever).
    keep: Option<NodeId>,
    /// The request being served is a fault's (a stream write's request is refused with `BUDGET`, not `NO_SPACE`, while a shortage of blocks is a fresh record's: T394).
    by_fault: bool,
    /// The grant being made is a `MakeRoom`'s: its records are not fresh (T394, B1).
    plain: bool,
    /// The pages `[first, first + asked)` of the request being granted: a record of the writer's own file that meets them is not written for room (its writer is about to store there).
    window: (u64, u64),
    /// How many records the promises of one request write in all (`PROMISE_WRITES`; a test sets it lower).
    promise_writes: usize,
    /// The records written for room by the request being granted (a failed write does not count).
    req_writes: usize,
    /// A fault was held because the request stopped at its bound with a record to write: a pass is wanted at once, not when the commit tick comes (it is cleared by `begin_pass`).
    write_wanted: bool,
    /// The set a waiting `MakeRoom` is to name from now on (the fresh grants that hold the room now), left by `serve_room` for `serve_queue`, which puts it in the request at the front.
    renamed: Option<BTreeSet<u64>>,
    /// The last `promise` stopped at its bound with a record still to write: a refusal then is `BUDGET` (the pass writes it), never `NO_SPACE`.
    more_to_write: bool,

    /// Files `take_spares` took a record back from, in the call that is running.
    took: u32,
    /// A test setting: the budget alone starts no pass (a pass starts when a `MakeRoom` is waiting or the server is asked to sync), so that a writer meets the budget full at the start of a call, always.
    lazy: bool,
    /// The next record's id, and the bytes written back so far (`MakeRoom` says how many while it waited).
    next_id: u64,
    written_bytes: u64,
    /// The last writeback that failed in this pass (what a `MakeRoom` waiting for a record that cannot be written ends with).
    last_failure: Option<OpError>,
    /// `MakeRoom` requests that are finished and not yet taken ([`Grants::take_done`]).
    done: Vec<RoomDone>,
    /// Files a step failed on in this pass.
    failed: BTreeSet<NodeId>,
    stats: GrantStats,
}

impl Grants {
    /// A server with a dirty budget of `budget_pages` pages (at least one run).
    pub fn new(budget_pages: u64) -> Grants {
        Grants {
            budget: budget_pages.max(MAX_RUN_PAGES),
            total: 0,
            files: BTreeMap::new(),
            order: BTreeMap::new(),
            stamps: BTreeMap::new(),
            spare: BTreeMap::new(),
            stamp: 0,
            held: VecDeque::new(),
            writing: false,
            serving: false,
            keep: None,
            by_fault: false,
            plain: false,
            window: (0, 0),
            promise_writes: PROMISE_WRITES,
            req_writes: 0,
            write_wanted: false,
            renamed: None,
            more_to_write: false,
            took: 0,
            lazy: false,
            next_id: 0,
            written_bytes: 0,
            last_failure: None,
            done: Vec::new(),
            failed: BTreeSet::new(),
            stats: GrantStats::default(),
        }
    }

    pub fn stats(&self) -> GrantStats {
        self.stats
    }
    /// A test hook: how many records one request may write on its own path.
    pub fn set_promise_writes(&mut self, n: usize) {
        self.promise_writes = n;
    }
    pub fn budget(&self) -> u64 {
        self.budget
    }
    /// The pages that may be dirty now.
    pub fn dirty_pages(&self) -> u64 {
        self.total
    }
    /// The files with records: the ones that may have a dirty page.
    pub fn dirty_files(&self) -> usize {
        self.files.len()
    }
    pub fn is_dirty(&self, node: NodeId) -> bool {
        self.files.contains_key(&node)
    }
    /// The files a writeback is to visit, oldest grant first.
    pub fn files(&self) -> Vec<NodeId> {
        self.order.values().copied().collect()
    }
    /// The requests held.
    pub fn held(&self) -> usize {
        self.held
            .iter()
            .filter(|h| matches!(h, Held::Fault(_)))
            .count()
    }
    /// The `MakeRoom` requests waiting.
    pub fn rooms(&self) -> usize {
        self.held
            .iter()
            .filter(|h| matches!(h, Held::Room(_)))
            .count()
    }
    /// The first page of each fault's request held, with its file.
    pub fn held_pages(&self) -> Vec<(NodeId, u64)> {
        self.held
            .iter()
            .filter_map(|h| match h {
                Held::Fault(h) => Some((h.node, h.offset / PAGE)),
                Held::Room(_) => None,
            })
            .collect()
    }
    /// Is a writeback pass under way?
    pub fn writing(&self) -> bool {
        self.writing
    }
    /// Test setting (`fsd`'s `LAZY_WRITEBACK=1`): the budget alone starts no pass.
    pub fn set_lazy(&mut self, on: bool) {
        self.lazy = on;
    }

    /// Is the budget alone not to start a pass (the test setting)?
    pub fn lazy(&self) -> bool {
        self.lazy
    }

    /// At or over the budget: the server writes back at once.
    pub fn wants_writeback(&self) -> bool {
        (self.total >= self.budget && !self.lazy)
            || self.write_wanted
            || self
                .held
                .iter()
                .any(|h| matches!(h, Held::Room(r) if !r.pending.is_empty()))
    }

    fn touch(&mut self, node: NodeId) {
        if let Some(old) = self.stamps.remove(&node) {
            self.order.remove(&old);
            self.spare.remove(&old);
        }
        self.stamp += 1;
        self.stamps.insert(node, self.stamp);
        self.order.insert(self.stamp, node);
        if self
            .files
            .get(&node)
            .is_some_and(|r| r.iter().any(|r| !r.revoked))
        {
            self.spare.insert(self.stamp, node);
        }
    }

    fn untouch(&mut self, node: NodeId) {
        if let Some(old) = self.stamps.remove(&node) {
            self.order.remove(&old);
            self.spare.remove(&old);
        }
    }

    /// The ids of the fresh records (a grant its writer has not stored under) that hold room: any file's, the request's own too (a second writer of it). At most `ARRIVAL_SCAN` records that still hold are named, **and a record that
    /// turns out to have a dirty page loses its mark here (it does not count towards the bound, and is not queried again)**; a record whose query fails is counted as holding (what is not known is not a full volume).
    fn fresh_ids<P: Pages>(&mut self, p: &mut P) -> BTreeSet<u64> {
        let mut out = BTreeSet::new();
        let nodes: Vec<NodeId> = self.order.values().copied().collect();
        for n in nodes {
            let Some(recs) = self.files.get_mut(&n) else {
                continue;
            };
            for x in recs.iter_mut() {
                if x.fresh == 0 || x.revoked {
                    continue;
                }
                // (only the records that are still holding count towards the bound: a stored one loses its mark here, once, and is not looked at again)
                if out.len() >= ARRIVAL_SCAN {
                    return out;
                }
                match p.dirty(n, x.first, x.pages) {
                    Ok(l) if !l.runs.is_empty() => x.fresh = 0,
                    _ => {
                        out.insert(x.id);
                    }
                }
            }
        }
        out
    }

    /// The pager looks at the end of the file (a query whose window reaches it re-arms the kernel's notice of the next page to go dirty: a store into a fresh record of a file that is dirty already is then told).
    fn look<P: Pages>(p: &mut P, node: NodeId) {
        if let Ok(l) = p.dirty(node, 0, 1) {
            let pages = l.content_size.div_ceil(PAGE);
            if pages > 1 {
                let _ = p.dirty(node, pages - 1, 1);
            }
        }
    }

    /// The kernel says a grant of `length` bytes from `offset` of `node` went unused (`abi::pager::UNUSED`: the write that was woken by it ended without storing, or the pages named were not all stored into: the
    /// kernel's look says *dirty and not in transit*, not who stored): the records that meet the range are spares like any other from now on. **Nothing is dropped from the queue**: the notice names no
    /// waiter, and a waiter that is still waiting for a held request would wait for ever. A store by another writer into the range un-freshens a record that writer is waiting to use: liveness only (the record is
    /// taken back, and its writer asks again). The caller serves the queue again.
    pub fn unused(&mut self, node: NodeId, offset: u64, length: u64) {
        let (first, end) = (offset / PAGE, (offset + length).div_ceil(PAGE));
        if let Some(recs) = self.files.get_mut(&node) {
            for r in recs.iter_mut() {
                if r.first < end && first < r.first + r.pages {
                    r.fresh = 0;
                }
            }
        }
    }

    /// The kernel says the **last waiter of a key** (a fault's, or a kernel copy's into a mapped page) was abandoned (`abi::pager::UNUSED_FAULT`): as [`Grants::unused`], and the fault held for exactly that key
    /// (the page `offset` names) is dropped: nobody waits for it, and a grant made for it would be a fresh record for nobody. A fault held for another page is not touched (its thread is waiting).
    pub fn gone(&mut self, node: NodeId, offset: u64, length: u64) {
        self.unused(node, offset, length);
        let key = offset / PAGE;
        self.held.retain(|h| match h {
            Held::Fault(h) => h.node != node || h.offset / PAGE != key,
            Held::Room(_) => true,
        });
    }

    /// Begin a pass of the writeback: what failed in the last one is tried again.
    pub fn begin_pass(&mut self) {
        self.failed.clear();
        self.write_wanted = false;
        // (what failed in the last pass is not the reason of this one's)
        self.last_failure = None;
        self.writing = !self.files.is_empty();
    }

    /// Take the spare grants back, oldest first, until `done` says enough (it is looked at after each file). Each record is revoked (`pager_revoke`: the unspent pages), a record with nothing spent
    /// gives its promise back whole, one with some spent is priced again for those. Returns the files visited.
    fn take_spares<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        fs: &mut Fs<D>,
        mut done: impl FnMut(&Grants, &Fs<D>) -> bool,
    ) -> u32 {
        self.took = 0;
        // (the files that keep a fresh record stay in the list of spares and are not looked at again by this call)
        let mut kept: BTreeSet<u64> = BTreeSet::new();
        while !done(self, fs) {
            let keep = self.keep;
            let Some((&st, &node)) = self
                .spare
                .iter()
                .find(|(st, n)| Some(**n) != keep && !kept.contains(*st))
            else {
                break;
            };
            let Some(recs) = self.files.get_mut(&node) else {
                self.spare.remove(&st);
                continue;
            };
            let mut i = 0;
            let mut fresh_left = false;
            let mut took_here = false;
            while i < recs.len() {
                if recs[i].revoked {
                    i += 1;
                    continue;
                }
                if recs[i].fresh > 0 {
                    // (a dirty page in it makes it an ordinary record: its writer has stored; a query that fails leaves it alone)
                    let untouched = match p.dirty(node, recs[i].first, recs[i].pages) {
                        Ok(l) if l.runs.is_empty() => true,
                        Ok(_) => {
                            recs[i].fresh = 0;
                            false
                        }
                        // (a query that fails says nothing: the record is left as it is, nothing is taken back from it)
                        Err(_) => {
                            fresh_left = true;
                            i += 1;
                            continue;
                        }
                    };
                    if untouched {
                        // (the pages asked for stay with their writer; the speculative tail past them is a spare, taken back now: the record shrinks to the fresh pages and is priced again for them)
                        let (first, pages, f) = (recs[i].first, recs[i].pages, recs[i].fresh);
                        if f < pages {
                            if let Ok(b) = p.revoke(node, first + f, pages - f) {
                                let back = (b / PAGE).min(recs[i].counted);
                                recs[i].pages -= (b / PAGE).min(pages - f);
                                recs[i].counted -= back;
                                self.total -= back;
                                let kept = recs[i].counted.max(1);
                                if let Some(pr) = recs[i].promise.as_mut() {
                                    let _ = fs.shrink_promise(pr, kept);
                                }
                                took_here |= back > 0;
                            }
                        }
                        fresh_left = true;
                        i += 1;
                        continue;
                    }
                }
                let (first, pages) = (recs[i].first, recs[i].pages);
                took_here = true;
                let back = match p.revoke(node, first, pages) {
                    Ok(b) => b / PAGE,
                    Err(_) => {
                        // (a file whose VMO cannot be reached has nothing to take back: it is left as it is, and counted whole)
                        recs[i].revoked = true;
                        i += 1;
                        continue;
                    }
                };
                recs[i].revoked = true;
                if back >= pages {
                    // (nothing of it was spent: the record and its promise go)
                    let r = recs.remove(i);
                    self.total -= r.counted;
                    if let Some(pr) = r.promise {
                        let _ = fs.release_promise(pr);
                    }
                    continue;
                }
                self.total -= back.min(recs[i].counted);
                recs[i].counted -= back.min(recs[i].counted);
                // (priced again for the pages that were spent)
                let spent = recs[i].counted;
                if let Some(pr) = recs[i].promise.as_mut() {
                    let _ = fs.shrink_promise(pr, spent.max(1));
                }
                i += 1;
            }
            if took_here {
                self.took += 1;
                self.stats.revoked_files += 1;
            }
            if recs.is_empty() {
                self.files.remove(&node);
                self.untouch(node);
            } else if fresh_left {
                kept.insert(st);
            } else {
                self.spare.remove(&st);
            }
        }
        self.took
    }

    /// Promise blocks for `pages` pages (at most 64), taking spare grants back and committing once if short. `commit` says whether a commit was made already for this request.
    #[allow(clippy::too_many_arguments)]
    fn promise<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        pages: u64,
        committed: &mut bool,
        own_only: bool,
    ) -> Option<Reservation> {
        loop {
            if let Ok(r) = fs.reserve_pages(pages) {
                return Some(r);
            }
            if own_only || !self.spare.values().any(|n| Some(*n) != self.keep) {
                break;
            }
            // one spare file at a time, until a promise fits or none is left (a spare file with nothing but fresh records gives nothing: the loop ends)
            if self.take_spares(p, fs, |g, _| g.took > 0) == 0 {
                break;
            }
        }
        // (the blocks promised to what is dirty are the volume's room too: write the oldest records back, one at a time, until a promise fits. What a transaction spends it takes from its own promise, and
        // the rest of it is free at once)
        // (two rounds: first the records that do not meet the pages the request is for; then, as the last resort before `NO_SPACE`, the requesting file's own records that do too, since the rest of what they
        // hold is a grant the writer can ask for again: a shortage is `NO_SPACE` only when it would remain with every promise given back. **A file whose write failed is not tried again in the request**, in
        // either round, and a failed write does not count against the bound: a failing disk is the pass's to report, and ends a `MakeRoom` with its error)
        let mut failed_here: BTreeSet<NodeId> = BTreeSet::new();
        for last_resort in [false, true] {
            let mut tried = BTreeSet::new();
            while let Some(node) = self.order.values().copied().find(|n| {
                !tried.contains(n)
                    && !failed_here.contains(n)
                    && (!own_only || Some(*n) == self.keep)
            }) {
                // (a file is looked at again after a record of it was written: its other records are the room too, and a request on a nearly full volume is met by records of a few pages each, which cost the volume
                // nearly what a run does; the file is tried for good when it has no record to write, or the write failed)
                tried.insert(node);
                // (T394: only a record with a dirty page is written, never one a writer was granted and has stored nothing under (fresh), nor a spare: the first record of the file is not taken as it comes)
                let own = Some(node) == self.keep;
                let window = self.window;
                let at = self.files.get(&node).and_then(|recs| {
                    recs.iter().position(|r| {
                        // (the requesting file's own record is written too, if it has a dirty page and does not meet the pages the request is for: its writer is about to store there, and the
                        // record's writeback would take the unstored rest of it back; a record of the pages it has passed, or of the speculation beyond, is room)
                        let meets = !last_resort
                            && own
                            && r.first < window.1
                            && window.0 < r.first + r.pages;
                        // (a record every page of which is dirty meets nothing a writer waits to use: writeback takes back no grant)
                        p.dirty(node, r.first, r.pages).is_ok_and(|l| {
                            !l.runs.is_empty()
                                && (!meets
                                    || l.runs.iter().map(|&(_, n)| n).sum::<u64>() >= r.pages)
                        })
                    })
                });
                let Some(i) = at else { continue };
                if self.req_writes >= self.promise_writes {
                    // (the bound, of the whole request: the rest is written by the pass, which yields between records; the request is refused for the budget, and asks `MakeRoom`)
                    self.more_to_write = true;
                    break;
                }
                if let Some(recs) = self.files.get_mut(&node) {
                    recs.swap(0, i);
                }
                if let Step::Done(..) = self.write_record(p, cache, fs, node, wall) {
                    self.req_writes += 1;
                    if let Ok(r) = fs.reserve_pages(pages) {
                        return Some(r);
                    }
                    tried.remove(&node);
                } else {
                    failed_here.insert(node);
                }
            }
        }
        if !own_only && !*committed {
            *committed = true;
            self.stats.commits += 1;
            if fs.commit().is_ok() {
                if let Ok(r) = fs.reserve_pages(pages) {
                    return Some(r);
                }
            }
        }
        None
    }

    /// A request for leave: `length` bytes from `offset` (a page) of file `node`; `fault` says whether a mapped store made it (the fifth word is 1). Answers the kernel (`pager_grant` or
    /// `pager_fail_grant`) unless the request is held.
    #[allow(clippy::too_many_arguments)]
    pub fn request<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        node: NodeId,
        offset: u64,
        length: u64,
        fault: bool,
    ) -> Answer {
        self.stats.requests += 1;
        self.keep = Some(node);
        self.by_fault = fault;
        let answer = self.request_for(p, cache, fs, wall, node, offset, length, fault);
        self.by_fault = false;
        self.keep = None;
        answer
    }

    #[allow(clippy::too_many_arguments)]
    fn request_for<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        node: NodeId,
        offset: u64,
        length: u64,
        fault: bool,
    ) -> Answer {
        let (first, asked) = (offset / PAGE, length.div_ceil(PAGE).max(1));
        if self.total >= self.budget && !self.writing && !self.serving && !self.lazy {
            self.writing = true;
        }
        let limit = self.budget.saturating_mul(2);
        if self.total >= limit {
            self.take_spares(p, fs, |g, _| g.total < limit);
        }
        let held_here = self
            .held
            .iter()
            .any(|h| matches!(h, Held::Fault(h) if h.node == node && h.offset / PAGE == first));
        let mut room = limit.saturating_sub(self.total);
        if room == 0 {
            if fault {
                if self.writing && !held_here {
                    self.held.push_back(Held::Fault(FaultHeld {
                        node,
                        offset,
                        length,
                    }));
                    self.stats.held += 1;
                    return Answer::Held;
                }
                if held_here {
                    return Answer::Held;
                }
                // (no writeback is under way to wait for: a fault is never refused for the budget)
                room = 1;
                self.stats.over_budget_for_a_fault += 1;
            } else {
                return self.refuse_for_budget(p, cache, fs, wall, node, first, asked);
            }
        }
        let want = asked.clamp(MAX_RUN_PAGES, MAX_GRANT_PAGES).min(room.max(1));
        self.grant(p, cache, fs, wall, node, first, asked, want)
    }

    /// The pages of `first..first + asked` that a held fault waits on, as `(start, end)` ranges in order (a refusal of them would end the fault, which is never refused for the budget).
    fn held_ranges(&self, node: NodeId, first: u64, asked: u64) -> Vec<(u64, u64)> {
        let end = first + asked;
        let mut out: Vec<(u64, u64)> = self
            .held
            .iter()
            .filter_map(|h| match h {
                Held::Fault(h) => Some(h),
                Held::Room(_) => None,
            })
            .filter(|h| h.node == node)
            .map(|h| {
                (
                    h.offset / PAGE,
                    (h.offset + h.length)
                        .div_ceil(PAGE)
                        .max(h.offset / PAGE + 1),
                )
            })
            .filter(|&(a, b)| a < end && b > first)
            .map(|(a, b)| (a.max(first), b.min(end)))
            .collect();
        out.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (a, b) in out {
            match merged.last_mut() {
                Some(l) if a <= l.1 => l.1 = l.1.max(b),
                _ => merged.push((a, b)),
            }
        }
        merged
    }

    /// A call over the limit is refused at once with `BUDGET`, except for the pages a held fault waits on: those are granted (the grant satisfies the fault, and a refusal of the range would end it
    /// too) and the fault's request is dropped from the queue.
    #[allow(clippy::too_many_arguments)]
    fn refuse_for_budget<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        node: NodeId,
        first: u64,
        asked: u64,
    ) -> Answer {
        let asked = asked.min(MAX_GRANT_PAGES);
        let end = first + asked;
        let mut at = first;
        let mut refused = false;
        let mut last = status::BUDGET;
        let mut granted = 0;
        for (a, b) in self.held_ranges(node, first, asked) {
            if at < a {
                self.stats.refused_budget += 1;
                refused = true;
                p.fail_grant(node, at, a - at, status::BUDGET);
            }
            self.stats.over_budget_for_a_fault += 1;
            match self.grant(p, cache, fs, wall, node, a, b - a, b - a) {
                // (`grant` drops the held requests of the pages it granted; the rest of the range, if the volume had room for part of it, stays held: a fault is not refused, and it is served
                // when the writeback ends)
                Answer::Granted(n) => granted += n,
                Answer::Refused(st) => {
                    // (refused for space: `grant` failed the range, the faults in it with it, and their requests are no longer wanted)
                    self.held.retain(|h| match h {
                        Held::Fault(h) => {
                            h.node != node || h.offset / PAGE >= b || h.offset / PAGE < a
                        }
                        Held::Room(_) => true,
                    });
                    refused = true;
                    last = st;
                }
                Answer::Held => {}
            }
            at = b;
        }
        if at < end {
            self.stats.refused_budget += 1;
            refused = true;
            p.fail_grant(node, at, end - at, status::BUDGET);
        }
        if refused {
            Answer::Refused(last)
        } else {
            Answer::Granted(granted)
        }
    }

    /// Write back the taken-back records of `node` whose window meets `first..first + count`, before a grant is made there: a record's writeback writes the whole of its window, and the pages of
    /// the new grant would be dirty in it beyond its (smaller) promise. **Its bound:** a grant is at most 256 pages, so it meets at most five records of 64 (and a few of smaller ones), and each is one
    /// transaction: up to about five transactions are made before the request is answered. It is done for correctness, not for room, and only for the file the request is for.
    #[allow(clippy::too_many_arguments)]
    fn settle<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        node: NodeId,
        first: u64,
        count: u64,
    ) -> Result<(), i32> {
        loop {
            let Some(i) = self.files.get(&node).and_then(|recs| {
                recs.iter()
                    .position(|r| r.revoked && r.first < first + count && first < r.first + r.pages)
            }) else {
                return Ok(());
            };
            if let Step::Failed(_, e) = self.write_record_at(p, cache, fs, node, i, wall) {
                // (the kernel's own refusal passes through; the file system's, a full volume or a device that failed, is NO_SPACE: the kernel has no status for the device, and the writer is refused its grant either way)
                return Err(match e {
                    OpError::Pager(error) => error.0,
                    OpError::Fs(_) => status::NO_SPACE,
                });
            }
        }
    }

    /// A promise for up to `c` pages of which `need` are asked for (**own-only room**, for the pages beyond `need`: at most the writer's own full records, one transaction each, the records of one file, which
    /// the loop in `promise` walks once; no other file is touched): the largest that a plain reservation gives (`c`, `c / 2`, ... one page); if that is fewer than `need`, room is made once for `need` (spares
    /// taken back, the oldest records written, one commit) and, if even that fails, what a plain reservation gives is all there is (`heavy_failed` is then set, and the rest of the grant makes no more room).
    #[allow(clippy::too_many_arguments)]
    fn reserve_for<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        c: u64,
        need: u64,
        committed: &mut bool,
        heavy_failed: &mut bool,
    ) -> Option<Reservation> {
        fn largest<D: Device>(fs: &mut Fs<D>, c: u64) -> Option<Reservation> {
            let mut n = c;
            while n >= 1 {
                if let Ok(r) = fs.reserve_pages(n) {
                    return Some(r);
                }
                n /= 2;
            }
            None
        }
        let best = largest(fs, c);
        if best.as_ref().is_some_and(|r| r.pages() >= c) || *heavy_failed {
            return best;
        }
        let short = best.as_ref().map_or(0, |r| r.pages());
        if short >= need {
            // (the pages asked for are there; the rest of the run is speculation, made room for only out of the writer's own records (no other file's grant is taken back, no other file is
            // written, no commit): a record of a few pages costs the volume nearly what a run does, so a writer on a nearly full volume would be given records of a page for ever)
            if let Some(r) = best {
                let _ = fs.release_promise(r);
            }
            if let Some(r) = self.promise(p, cache, fs, wall, c, committed, true) {
                return Some(r);
            }
            return largest(fs, c);
        }
        if let Some(r) = best {
            let _ = fs.release_promise(r);
        }
        if let Some(r) = self.promise(p, cache, fs, wall, need, committed, false) {
            return Some(r);
        }
        *heavy_failed = true;
        largest(fs, c)
    }

    /// Promise blocks for `want` pages from `first` in records of at most 64, and grant them.
    #[allow(clippy::too_many_arguments)]
    fn grant<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        node: NodeId,
        first: u64,
        asked: u64,
        want: u64,
    ) -> Answer {
        self.window = (first, first.saturating_add(asked));
        self.more_to_write = false;
        self.req_writes = 0;
        // (a taken-back record of the file whose window the grant meets is written first)
        if let Err(st) = self.settle(p, cache, fs, wall, node, first, want) {
            self.stats.refused_space += 1;
            p.fail_grant(node, first, asked.min(MAX_GRANT_PAGES), st);
            return Answer::Refused(st);
        }
        let mut committed = false;
        let mut heavy_failed = false;
        let mut made: Vec<(u64, u64, Reservation)> = Vec::new();
        let mut got = 0;
        while got < want {
            let c = (want - got).min(MAX_RUN_PAGES);
            // (the pages asked for are made room for, by taking spares back and writing back; the pages beyond them are speculation and are granted only if a plain promise fits)
            let need = asked.saturating_sub(got).min(c);
            let r = if need == 0 {
                fs.reserve_pages(c).ok()
            } else {
                self.reserve_for(
                    p,
                    cache,
                    fs,
                    wall,
                    c,
                    need,
                    &mut committed,
                    &mut heavy_failed,
                )
            };
            let Some(r) = r else { break };
            let n = r.pages();
            made.push((first + got, n, r));
            got += n;
        }
        if made.is_empty() {
            // (the shortage is another writer's fresh grant, which no path takes back: not a full volume. A stream write is refused for the budget and asks `MakeRoom`, which waits for it; a fault, which
            // cannot wait here, is refused as it was)
            if !self.fresh_ids(p).is_empty() || self.more_to_write {
                if self.by_fault {
                    // (a fault is held, never refused: it is served again when the writer stores, the kernel says the grant went unused, or the file closes)
                    let held_here = self.held.iter().any(
                        |h| matches!(h, Held::Fault(h) if h.node == node && h.offset / PAGE == first),
                    );
                    if self.more_to_write {
                        // (held for a record the request had no more writes for: a pass is wanted now, not when the commit tick comes, which under `LAZY_WRITEBACK` is never)
                        self.write_wanted = true;
                    }
                    if !held_here {
                        self.held.push_back(Held::Fault(FaultHeld {
                            node,
                            offset: first * PAGE,
                            length: asked.min(MAX_GRANT_PAGES) * PAGE,
                        }));
                        self.stats.held += 1;
                    }

                    return Answer::Held;
                }
                self.stats.refused_budget += 1;
                p.fail_grant(node, first, asked.min(MAX_GRANT_PAGES), status::BUDGET);
                return Answer::Refused(status::BUDGET);
            }
            self.stats.refused_space += 1;
            p.fail_grant(node, first, asked.min(MAX_GRANT_PAGES), status::NO_SPACE);
            return Answer::Refused(status::NO_SPACE);
        }
        let bytes = match p.grant(node, first, got) {
            Ok(b) => b,
            Err(e) => {
                for (_, _, r) in made {
                    let _ = fs.release_promise(r);
                }
                let st = if e.0 == status::QUOTA || e.0 == -5 {
                    e.0
                } else {
                    status::NO_SPACE
                };
                p.fail_grant(node, first, asked.min(MAX_GRANT_PAGES), st);
                return Answer::Refused(st);
            }
        };
        let granted = (bytes / PAGE).min(got);
        if granted == 0 {
            for (_, _, r) in made {
                let _ = fs.release_promise(r);
            }
            self.stats.refused_space += 1;
            p.fail_grant(node, first, asked.min(MAX_GRANT_PAGES), status::NO_SPACE);
            return Answer::Refused(status::NO_SPACE);
        }
        let mut left = granted;
        let recs = self.files.entry(node).or_default();
        for (at, n, r) in made {
            if left == 0 {
                let _ = fs.release_promise(r);
                continue;
            }
            let used = n.min(left);
            left -= used;
            self.total += used;
            self.next_id += 1;
            recs.push(Rec {
                id: self.next_id,
                first: at,
                pages: used,
                counted: used,
                revoked: false,
                fresh: if self.plain {
                    0
                } else {
                    (first + asked).saturating_sub(at).min(used)
                },
                promise: Some(r),
            });
        }
        self.stats.granted_pages += granted;
        if !self.plain {
            // (a record in the middle of a file that is dirty already: the kernel tells the pager of the next store only after the pager has looked at the end of the file)
            Self::look(p, node);
        }
        // (a fault that waited on a page the grant covers is satisfied by it)
        self.held.retain(|h| match h {
            Held::Fault(h) => {
                h.node != node || h.offset / PAGE < first || h.offset / PAGE >= first + granted
            }
            Held::Room(_) => true,
        });
        self.touch(node);
        Answer::Granted(granted)
    }

    /// Serve the queue again in the order it came, after a step (the room a writeback made) or at the end of a pass (when nothing is waited for any more). Stops at the first still waiting.
    pub fn serve_held<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
    ) {
        self.serve_queue(p, cache, fs, wall, false);
    }

    /// [`Grants::serve_held`]; `idle`: the pass has nothing left to try, so a request that waits for a record that cannot be written ends with the error.
    fn serve_queue<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        idle: bool,
    ) {
        while let Some(h) = self.held.front().cloned() {
            match h {
                Held::Fault(h) => {
                    let limit = self.budget.saturating_mul(2);
                    if self.total >= limit && self.writing {
                        break;
                    }
                    self.held.pop_front();
                    let kept = self.held.len();
                    self.serving = true;
                    let a = self.request(p, cache, fs, wall, h.node, h.offset, h.length, true);
                    self.serving = false;
                    // (held again, for a fresh grant of another writer: it goes back to the front as it was, whatever the request pushed, and the queue waits for what frees it)
                    if a == Answer::Held {
                        self.held.truncate(kept);
                        self.held.push_front(Held::Fault(h));
                        break;
                    }
                }
                Held::Room(r) => match self.serve_room(p, cache, fs, wall, &r, idle) {
                    Some(result) => {
                        self.held.pop_front();
                        let written = self.written_bytes.saturating_sub(r.written_from);
                        self.done.push(RoomDone {
                            tag: r.tag,
                            result: result.map(|allowed| (allowed, written)),
                        });
                    }
                    None => {
                        // (a room that named the fresh grants that hold the room now, in place: it keeps its place in the queue and its arrival's count of bytes written)
                        if let Some(set) = self.renamed.take() {
                            if let Some(Held::Room(front)) = self.held.front_mut() {
                                front.pending = set;
                            }
                        }
                        break;
                    }
                },
            }
        }
    }

    /// `MakeRoom` (OD451): the writer of `length` bytes from `offset` (`None`: the file's end) of `node`, refused for `why`, asks the server to make room. It is queued behind what came before it and
    /// answered (see [`Grants::take_done`]) when the room is made, which may be at once. `BUDGET`: what was dirty when it arrived is written back, a record at a time by the pass, until some of the
    /// range fits the budget (that part is **granted before the answer**) or none of it is left; `QUOTA`: all that was dirty when it arrived. **Its bound:** one scan of the records at arrival (one
    /// `dirty` query each), then at most the records it named are written, and no record made after it arrived is waited for.
    #[allow(clippy::too_many_arguments)]
    pub fn make_room<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        tag: u64,
        node: NodeId,
        (offset, length): (Option<u64>, u64),
        why: Why,
    ) {
        let mut pending = BTreeSet::new();
        // (**bounded**: at most `ARRIVAL_SCAN` records are looked at, the oldest files' first, the order the pass writes them in; a record beyond them is not waited for: its room is made by the pass in due
        // course, and the answer stays right, for it says only what was allowed)
        let mut looked = 0usize;
        'scan: for n in self.order.values() {
            let Some(recs) = self.files.get(n) else {
                continue;
            };
            for r in recs {
                if looked >= ARRIVAL_SCAN {
                    break 'scan;
                }
                looked += 1;
                // (a record whose state is not known is neither waited for nor written: as the pass treats it. A fresh record of another file is waited for too: nothing takes it back, and it is what the room
                // is short of, T394)
                if p.dirty(*n, r.first, r.pages)
                    .is_ok_and(|l| !l.runs.is_empty())
                    || (why == Why::Budget && r.fresh > 0 && !r.revoked)
                {
                    pending.insert(r.id);
                }
            }
        }
        self.held.push_back(Held::Room(RoomReq {
            tag,
            node,
            offset,
            length,
            why,
            pending,
            written_from: self.written_bytes,
        }));
        self.serve_queue(p, cache, fs, wall, false);
    }

    /// The error of the last writeback step that failed in this pass, if any.
    pub fn last_failure(&self) -> Option<OpError> {
        self.last_failure
    }

    /// The `MakeRoom` requests that are finished, in the order they finished.
    pub fn take_done(&mut self) -> Vec<RoomDone> {
        core::mem::take(&mut self.done)
    }

    /// Is a record of `r.pending` still there (not written back, not given up)? With `dirty_only`, one that has no dirty page any more (it was cleaned some other way) does not count.
    fn pending_left<P: Pages>(&self, p: &mut P, r: &RoomReq, dirty_only: bool) -> bool {
        if r.pending.is_empty() {
            return false;
        }
        for (n, recs) in &self.files {
            for x in recs {
                if r.pending.contains(&x.id)
                    && (!dirty_only
                        || p.dirty(*n, x.first, x.pages)
                            .map_or(true, |l| !l.runs.is_empty()))
                {
                    return true;
                }
            }
        }
        false
    }

    /// Is a fresh record of `r.pending` still fresh? Such a request waits for its writer (it stores: the record is dirty and written; the kernel says it went unused: it is a spare and is taken back; the file closes),
    /// and a pass that has nothing to try does not end it (T394). A record with a dirty page is not fresh any more (the flag is cleared here, where it is looked at again after the kernel's notice of a store); one
    /// still fresh is looked at (the end of its file) so that the next store is told.
    fn fresh_left<P: Pages>(&mut self, p: &mut P, r: &RoomReq) -> bool {
        let mut cands: Vec<(NodeId, u64, u64, u64)> = Vec::new();
        for (n, recs) in &self.files {
            for x in recs {
                if x.fresh > 0 && !x.revoked && r.pending.contains(&x.id) {
                    cands.push((*n, x.id, x.first, x.pages));
                }
            }
        }
        let mut left = false;
        let mut looked: BTreeSet<NodeId> = BTreeSet::new();
        for (n, id, first, pages) in cands {
            let stored = p.dirty(n, first, pages).is_ok_and(|l| !l.runs.is_empty());
            if stored {
                if let Some(x) = self
                    .files
                    .get_mut(&n)
                    .and_then(|v| v.iter_mut().find(|x| x.id == id))
                {
                    x.fresh = 0;
                }
            } else {
                left = true;
                // (one look at the end of a file, however many of its records wait: two queries, not two for each)
                if looked.insert(n) {
                    Self::look(p, n);
                }
            }
        }
        left
    }

    /// Look at the request at the front of the queue: `Some(allowed bytes)` or the error that ends it, `None` while it waits for the pass.
    fn serve_room<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        r: &RoomReq,
        idle: bool,
    ) -> Option<Result<u64, RoomError>> {
        let dirty_left = self.pending_left(p, r, idle);
        let left = dirty_left || self.fresh_left(p, r);
        let (start, length) = match r.offset {
            Some(o) => (o, r.length),
            // (the end as it is now; a kernel that cannot say refuses the request, and nothing is granted at page 0)
            None => match p.dirty(r.node, 0, 1) {
                Ok(l) => (l.content_size, r.length),
                Err(_) => return Some(Err(RoomError::Query)),
            },
        };
        if r.why == Why::Quota {
            if !left {
                return Some(Ok(length));
            }
            return idle.then(|| Err(self.failure()));
        }
        // BUDGET: some of the range fits, or nothing of the dirty data of the arrival is left to write back, or the pass has nothing more to try
        let (first, in_page) = (start / PAGE, start % PAGE);
        let asked = (in_page + length).div_ceil(PAGE).clamp(1, MAX_GRANT_PAGES);
        let limit = self.budget.saturating_mul(2);
        self.keep = Some(r.node);
        if self.total >= limit {
            self.take_spares(p, fs, |g, _| g.total < limit);
        }
        let room = limit.saturating_sub(self.total);
        let out = if room > 0 {
            // (one record at most: the writer asks again for the rest, in its turn)
            let want = asked
                .clamp(MAX_RUN_PAGES, MAX_GRANT_PAGES)
                .min(room)
                .min(MAX_RUN_PAGES);
            self.serving = true;
            self.plain = true;
            let a = self.grant(p, cache, fs, wall, r.node, first, asked, want);
            self.plain = false;
            self.serving = false;
            match a {
                Answer::Granted(n) => Some(Ok((n * PAGE).saturating_sub(in_page).min(length))),
                // (refused for space while records it named are still to be written: what they free is waited for, the pass is running; at its end the refusal stands)
                Answer::Refused(st) if st == status::NO_SPACE && left && !idle => None,
                // (the room is short of a fresh grant of another writer, which nothing takes back: it waits for that writer, and is looked at again when the writer stores, or the kernel says the grant went unused, or the file closes)
                Answer::Refused(st)
                    if st == status::BUDGET && (left || (self.more_to_write && !idle)) =>
                {
                    None
                }
                // (the records it named are gone and what holds the room now is a fresh grant made after it arrived, or one the arrival's scan did not reach: **the room names them now, in place, and waits
                // for them** (never an answer of nothing allowed: the writer that was told so would fail, `Room::after`), as it did at its arrival. With no fresh grant to name and a record the bound of the request
                // left unwritten at the end of the pass, the pass's own error ends it)
                Answer::Refused(st) if st == status::BUDGET => {
                    let holders = self.fresh_ids(p);
                    if holders.is_empty() {
                        Some(Err(self.failure()))
                    } else {
                        self.renamed = Some(holders);
                        None
                    }
                }
                Answer::Refused(st) => Some(Err(RoomError::Status(st))),
                Answer::Held => None,
            }
        } else if !left {
            // (the limit is reached and no record it named is left: a fresh grant that holds the limit is waited for, named now; with none the writer is told nothing was allowed)
            let holders = self.fresh_ids(p);
            if holders.is_empty() {
                Some(Ok(0))
            } else {
                self.renamed = Some(holders);
                None
            }
        } else if idle && dirty_left {
            Some(Err(self.failure()))
        } else {
            None
        };
        self.keep = None;
        out
    }

    /// What a request ends with when the pass is over and a record it waited for is still there: the last writeback's error.
    fn failure(&self) -> RoomError {
        self.last_failure
            .map_or(RoomError::Status(status::NO_SPACE), RoomError::Op)
    }

    /// One step of the writeback: the oldest grant's record of the oldest file not failed in this pass. The server yields between steps.
    pub fn step<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
    ) -> Step {
        // (only a record with a dirty page is written by a pass: a grant nothing has been stored under is a spare, which is taken back when room is needed (`take_spares`), and writing it
        // would take the grant away from the writer that has just been given it, before it has stored a page: it would ask again, be granted again, and the two would go on for ever)
        let mut pick = None;
        let mut reap: Vec<(NodeId, usize)> = Vec::new();
        for node in self.order.values().copied() {
            if self.failed.contains(&node) {
                continue;
            }
            let Some(recs) = self.files.get(&node) else {
                continue;
            };
            let mut at = None;
            for (i, r) in recs.iter().enumerate() {
                // (an error is not a clean record: the kernel call can fail for more than a VMO that is gone (a refused query), and a record whose state is not known is neither written nor dropped)
                let Ok(l) = p.dirty(node, r.first, r.pages) else {
                    continue;
                };
                if !l.runs.is_empty() {
                    at = Some(i);
                    break;
                }
                if r.revoked {
                    // (taken back and nothing of it dirty, however it came to be clean: nothing is left to write, and its promise and its count are given back)
                    reap.push((node, i));
                }
            }
            if let Some(i) = at {
                pick = Some((node, i));
                break;
            }
        }
        // (from the back, so that the indexes hold)
        for (node, i) in reap.into_iter().rev() {
            let Some(recs) = self.files.get_mut(&node) else {
                continue;
            };
            if i >= recs.len() {
                continue;
            }
            let r = recs.remove(i);
            debug_assert!(
                r.counted <= self.total,
                "a record counts more than the total"
            );
            self.total -= r.counted.min(self.total);
            if let Some(pr) = r.promise {
                let _ = fs.release_promise(pr);
            }
            if recs.is_empty() {
                self.files.remove(&node);
                self.untouch(node);
            }
        }
        // (a picked record's index is its place before the reaping: look it up again)
        let pick = pick.and_then(|(node, _)| {
            let recs = self.files.get(&node)?;
            let i = recs.iter().position(|r| {
                p.dirty(node, r.first, r.pages)
                    .is_ok_and(|l| !l.runs.is_empty())
            })?;
            Some((node, i))
        });
        let Some((node, i)) = pick else {
            self.writing = false;
            // (nothing is left to try in this pass: a `MakeRoom` that still waits for a record waits for one that cannot be written, and ends with the error)
            self.serve_queue(p, cache, fs, wall, true);
            return Step::Idle;
        };
        if let Some(recs) = self.files.get_mut(&node) {
            recs.swap(0, i);
        }
        let r = self.write_record(p, cache, fs, node, wall);
        if let Step::Failed(..) = r {
            self.failed.insert(node);
            self.stats.steps_failed += 1;
        }
        self.serve_held(p, cache, fs, wall);
        r
    }

    /// The first record of `node`, written back.
    fn write_record<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        node: NodeId,
        wall: u64,
    ) -> Step {
        self.write_record_at(p, cache, fs, node, 0, wall)
    }

    /// The `i`th record of `node`, written back.
    fn write_record_at<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        node: NodeId,
        i: usize,
        wall: u64,
    ) -> Step {
        let Some(recs) = self.files.get_mut(&node) else {
            self.untouch(node);
            return Step::Idle;
        };
        let Some(rec) = recs.get_mut(i) else {
            if recs.is_empty() {
                self.files.remove(&node);
                self.untouch(node);
            }
            return Step::Idle;
        };
        let (first, pages) = (rec.first, rec.pages);
        if !rec.revoked {
            if let Ok(b) = p.revoke(node, first, pages) {
                let back = (b / PAGE).min(rec.counted);
                rec.counted -= back;
                self.total -= back;
            }
            rec.revoked = true;
        }
        let Some(promise) = rec.promise.take() else {
            let r = recs.remove(i);
            debug_assert!(
                r.counted <= self.total,
                "a record counts more than the total"
            );
            self.total -= r.counted.min(self.total);
            if recs.is_empty() {
                self.files.remove(&node);
                self.untouch(node);
            }
            return Step::Idle;
        };
        match cache.write_back(p, fs, node, (first, pages), promise, wall) {
            Ok((back, left)) => {
                let _ = fs.release_promise(left);
                let recs = self.files.get_mut(&node);
                if let Some(recs) = recs {
                    if i < recs.len() {
                        let r = recs.remove(i);
                        debug_assert!(
                            r.counted <= self.total,
                            "a record counts more than the total"
                        );
                        self.total -= r.counted.min(self.total);
                    }
                    if recs.is_empty() {
                        self.files.remove(&node);
                        self.untouch(node);
                    }
                }
                self.stats.transactions += back.transactions;
                self.written_bytes += back.bytes;
                Step::Done(node, back)
            }
            Err((e, promise)) => {
                if let Some(rec) = self.files.get_mut(&node).and_then(|r| r.get_mut(i)) {
                    rec.promise = Some(promise);
                }
                // (the file goes to the back of the line: the others are written first)
                self.touch(node);
                self.last_failure = Some(e);
                Step::Failed(node, e)
            }
        }
    }

    /// Write back every record of `node` (`sync` of one file, the let-go of the last holder, the cut). The first error, after the others were tried. `serve`: the held faults are served after it.
    pub fn flush_file<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        node: NodeId,
        wall: u64,
        serve: bool,
    ) -> Result<(), OpError> {
        let mut err = None;
        let n = self.files.get(&node).map_or(0, |r| r.len());
        for _ in 0..n {
            match self.write_record(p, cache, fs, node, wall) {
                Step::Failed(_, e) => {
                    err.get_or_insert(e);
                    // (the failed record is first still: the next is tried by turning it to the back)
                    if let Some(recs) = self.files.get_mut(&node) {
                        let r = recs.remove(0);
                        recs.push(r);
                    }
                }
                Step::Done(..) => {}
                Step::Idle => break,
            }
        }
        if serve {
            self.serve_held(p, cache, fs, wall);
        }
        match err {
            None => Ok(()),
            Some(e) => Err(e),
        }
    }

    /// Write back everything (the commit interval, `sync`, the end): a whole pass. The first error.
    pub fn flush_all<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
    ) -> Result<(), OpError> {
        self.begin_pass();
        let mut err = None;
        loop {
            match self.step(p, cache, fs, wall) {
                Step::Idle => break,
                Step::Failed(_, e) => {
                    err.get_or_insert(e);
                }
                Step::Done(..) => {}
            }
        }
        self.writing = false;
        self.serve_queue(p, cache, fs, wall, true);
        match err {
            None => Ok(()),
            Some(e) => Err(e),
        }
    }

    /// The file is gone (unlinked and closed): its records go, with their promises. The pages it holds are dropped with the VMO.
    pub fn forget<D: Device>(&mut self, fs: &mut Fs<D>, node: NodeId) {
        if let Some(recs) = self.files.remove(&node) {
            for r in recs {
                debug_assert!(
                    r.counted <= self.total,
                    "a record counts more than the total"
                );
                self.total -= r.counted.min(self.total);
                if let Some(pr) = r.promise {
                    let _ = fs.release_promise(pr);
                }
            }
        }
        self.untouch(node);
        let mut gone = Vec::new();
        self.held.retain(|h| match h {
            Held::Fault(h) => h.node != node,
            Held::Room(r) => {
                if r.node == node {
                    gone.push(r.tag);
                }
                r.node != node
            }
        });
        // (a request that waited for this file is answered, or the server's record of it and the client's call would wait for ever)
        for tag in gone {
            self.done.push(RoomDone {
                tag,
                result: Err(RoomError::Gone),
            });
        }
    }
}
