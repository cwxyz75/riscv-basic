//! What `fsd` does with the requests for leave to dirty pages (STR10; `docs/reference/SYSCALLS.md` "Grants", `work/STR10.md`): the pure half, behind the kernel's calls (`cache::Pages`) and the file
//! system (`Fs`), so that a host test can drive it with a model of both.
//!
//! **The rules it keeps**
//!
//! * **Blocks are promised before a page can go dirty** (ST7: no page goes dirty without a grant, so every dirty page has a promise). A request names the first page that lacks leave and the bytes
//!   the write wants; the server grants `max(asked, 64 pages)` (at most [`MAX_GRANT_PAGES`]) in **records of at most 64 pages, one promise each** (`Fs::reserve_pages`; **one promise is spent by
//!   exactly one transaction**), or as many as fit. **A page is in one live record at most** (one not taken back): what a record holds already is granted again with no new promise, so a request asked again (a write that a signal interrupted and the library retried posts its request anew, and the first may still be queued or granted) or one that overlaps an earlier grant holds nothing twice; and since a grant over a dirty page sets a bit that `pager_revoke` counts, what a revoke takes back is never taken to say that a dirty page needs no promise (`still_held`). Short of blocks it takes back the **spare grants** first (oldest first, by an **idle-only** `pager_revoke` (T394, the pull rule): a file with a stream-write call that has asked for leave and not returned answers busy and gives nothing; `pager_revoke`: the unspent pages come back, a record none of whose pages
//!   was spent gives its whole promise back and one with some spent is priced again for those), then commits once (what a transaction retired becomes free), and only then refuses with `NO_SPACE`, or with `BUDGET` if the file itself holds promises for ranges the asking call is not writing (`has_other_ranges`: a write interrupted and not made again), so that the writer asks `MakeRoom`, which, the call having returned, takes the file's own spares too, idle-only (as a fault's request does)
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
//!   fault's request asked for are not taken back from a **busy** file (T394): a revoke that finds a stream-write call of the file between its first request and its return takes nothing, and the kernel tells the server ("look again") when the call returns, so a request that finds the room held by a busy file waits in `MakeRoom`. The grant a `MakeRoom` itself makes is an ordinary spare), each request writes only what was dirty at its arrival (so a steady writer cannot keep it waiting for ever), and a failing disk ends it
//!   with the error (host test `a_dead_disk_ends_make_room_with_its_error`, `doofs/tests/cache.rs`; the suite has no test of it: the rig's disk does not fail on demand). **Order is the guarantee a writer has of the room it was given**: the grant is made before the answer, but it is a spare until its writer stores a page, and a heavy writer's request that finds the budget full takes spares back (that writer is then refused and asks again, in its turn): `MakeRoom` promises first-come order and progress, not that the grant survives. The pages held by another file server are not written back for this one, and at a job's own limit a sibling can take the room first: both accepted.
//! * **Writeback is a record at a time** ([`Grants::step`]): the record's unspent pages are revoked, the dirty pages of its range written in one transaction (`Cache::write_back`) and the promise's
//!   rest given back. The server yields between steps. A step that fails (`NO_SPACE`, a device error) leaves the pages dirty (`pager_writeback_fail`), the promise whole and the record where it was: the
//!   file stays on the list, a later step and `sync` try again, and `sync` answers the error.
//! * **The list of files that have records is the list of files that may be dirty** (every dirty page has a grant): a whole-volume sync needs no scan of the VMOs.
//! * **Memory (FA7).** A grant's records have their room before the kernel is told of the grant. A `MakeRoom` has its place in the queue, the names of the
//!   records it waits for and the place of its answer before it is queued: with no room for them it is refused `NO_MEMORY` at once. Room for [`HELD_FLOOR`]
//!   held requests is kept from the start, so that a fault's request has its place without asking; past that, one that finds no place is granted its page over
//!   the budget, or, when there are no blocks to grant it, refused `NO_MEMORY`. Writing back, taking grants back and letting a file go allocate nothing of this module's.

use crate::cache::{Back, Cache, OpError, Pages, PAGE};
use crate::{Error, Fs, FsError, NodeId, Reservation, MAX_RUN_PAGES};
use core::ops::Bound;
use falloc::{FDeque, FMap, FVec, NoMemory};
use fsfmt::Device;

/// The held requests whose room is kept from the start.
pub const HELD_FLOOR: usize = 256;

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
    pub const NO_MEMORY: i32 = -5;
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

/// Add `x` in the room made for it; it comes back if there is none.
fn push<T>(v: &mut FVec<T>, x: T) -> Result<(), T> {
    if v.len() == v.capacity() {
        return Err(x);
    }
    // (into reserved room: it cannot be refused)
    let _ = v.try_push(x);
    Ok(())
}

/// The pages of a record (`window`, counted as `counted`) that may still be dirty after `pager_revoke` took `back` grants of it back. Not `counted - back` alone: a grant over a page that is dirty
/// already (a request asked again after its writer stored) sets a bit that the revoke counts, so no fewer than the dirty pages (all of them if the kernel cannot say).
fn still_held<P: Pages>(
    p: &mut P,
    node: NodeId,
    window: (u64, u64),
    counted: u64,
    back: u64,
) -> u64 {
    let dirty = p
        .dirty(node, window.0, window.1)
        .map_or(counted, |l| l.runs.iter().map(|&(_, n)| n).sum());
    counted.saturating_sub(back).max(dirty.min(counted))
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
    promise: Option<Reservation>,
}

/// A file with records.
#[derive(Default)]
struct File {
    recs: FVec<Rec>,
    /// Its place in `order` (and in `spare`, if a record of it is not taken back).
    stamp: u64,
    /// The pass in which a step failed on it.
    failed: u64,
    /// The look (a request, or a look at a room) in which the idle-only revoke found it busy.
    busy: u64,
    /// The round of `promise` that looked at it, and the call of `promise` in which its write failed.
    tried: u64,
    failed_here: u64,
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
#[derive(Debug, PartialEq, Eq)]
struct RoomReq {
    tag: u64,
    node: NodeId,
    /// The range's first byte (`None`: the file's end as it is when the request is looked at) and its length.
    offset: Option<u64>,
    length: u64,
    why: Why,
    /// The records that were dirty when the request arrived (their ids, in order): it waits until none of them is left.
    pending: FVec<u64>,
    /// `written_bytes` when it arrived.
    written_from: u64,
    /// It parked because a busy file held the room (T394, the pull rule): when it is looked at again its `pending` is recomputed (the dirty records **then**: the busy call has stored under its grant since).
    rescan: bool,
}

/// What waits in the queue: a fault's request, held while a writeback is under way, or a writer's `MakeRoom`. One queue, served in the order they came.
#[derive(Debug, PartialEq, Eq)]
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
    files: FMap<NodeId, File>,
    /// Files with records, oldest grant first (a stamp each). Its room, and `spare`'s, is for every file in `files`.
    order: FMap<u64, NodeId>,
    /// Files with a record not yet taken back, oldest grant first: the spare grants.
    spare: FMap<u64, NodeId>,
    stamp: u64,
    held: FDeque<Held>,
    /// A writeback pass is under way: a fault's request over the limit is held.
    writing: bool,
    /// `serve_held` is running a held request again: a request that finds the limit reached does not start a writeback of its own then (the pass it waited for has ended).
    serving: bool,
    /// The file a request is for while it is served: its own spare grants are not taken back to make room for it (a write larger than the room looks at the whole of itself before its first byte, so the grants of its
    /// first part are what it waits to use, and a server that took them back would be asked for them again, for ever).
    keep: Option<NodeId>,
    /// No call of `keep`'s file is waiting to use the leave it was granted (a `MakeRoom` with nothing left to wait for: the call has returned; a fault: it takes no claim), so its own spare grants are room too, taken **idle-only** like any
    /// other file's (another thread's call makes it busy).
    own_spare: bool,
    /// The request being served is a fault's (a stream write's request is refused with `BUDGET`, not `NO_SPACE`, while a shortage of blocks is a busy file's: T394).
    by_fault: bool,
    /// **Busy** (T394, the pull rule): an idle-only revoke of a spare record answered busy in the request being served (a stream-write call of that file has asked for leave and not returned: its grants are not taken back from
    /// under it). A shortage that is left is then the budget's, not a full volume: a call is refused `BUDGET`, a fault is held, a `MakeRoom` waits for the kernel's "look again" notice.
    busy: bool,
    /// The count of looks (requests, looks at a room), of passes, of rounds of `promise` and of its calls: what the marks of [`File`] are compared with.
    look: u64,
    pass: u64,
    round: u64,
    call: u64,
    /// An allocation was refused in the request being served: what it is refused with, and nothing more is tried for it.
    short: bool,
    /// The pages `[first, first + asked)` of the request being granted: a record of the writer's own file that meets them is not written for room (its writer is about to store there).
    window: (u64, u64),
    /// How many records the promises of one request write in all (`PROMISE_WRITES`; a test sets it lower).
    promise_writes: usize,
    /// The records written for room by the request being granted (a failed write does not count).
    req_writes: usize,
    /// A fault was held because the request stopped at its bound with a record to write: a pass is wanted at once, not when the commit tick comes (it is cleared by `begin_pass`).
    write_wanted: bool,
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
    /// `MakeRoom` requests that are finished and not yet taken ([`Grants::next_done`]). It has room for every one waiting.
    done: FDeque<RoomDone>,
    stats: GrantStats,
}

impl Grants {
    /// A server with a dirty budget of `budget_pages` pages (at least one run).
    pub fn new(budget_pages: u64) -> Grants {
        let mut held = FDeque::new();
        // (with no memory now, a fault that needs a place asks for it then)
        let _ = held.try_reserve(HELD_FLOOR);
        Grants {
            budget: budget_pages.max(MAX_RUN_PAGES),
            total: 0,
            files: FMap::new(),
            order: FMap::new(),
            spare: FMap::new(),
            stamp: 0,
            held,
            writing: false,
            serving: false,
            keep: None,
            own_spare: false,
            by_fault: false,
            busy: false,
            look: 1,
            pass: 1,
            round: 0,
            call: 0,
            short: false,
            window: (0, 0),
            promise_writes: PROMISE_WRITES,
            req_writes: 0,
            write_wanted: false,
            more_to_write: false,
            took: 0,
            lazy: false,
            next_id: 0,
            written_bytes: 0,
            last_failure: None,
            done: FDeque::new(),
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
    /// The files a writeback is to visit, oldest grant first: the one after `after` (a stamp this answered before), with its stamp.
    pub fn next_file(&self, after: u64) -> Option<(u64, NodeId)> {
        self.order
            .range_from(Bound::Excluded(&after))
            .next()
            .map(|(&st, &n)| (st, n))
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
    pub fn held_pages(&self) -> impl Iterator<Item = (NodeId, u64)> + '_ {
        self.held.iter().filter_map(|h| match h {
            Held::Fault(h) => Some((h.node, h.offset / PAGE)),
            Held::Room(_) => None,
        })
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

    /// Move `node` to the newest end of the line (into the room its old place left: nothing is asked for).
    fn touch(&mut self, node: NodeId) {
        let Some(f) = self.files.get_mut(&node) else {
            return;
        };
        self.order.remove(&f.stamp);
        self.spare.remove(&f.stamp);
        self.stamp += 1;
        f.stamp = self.stamp;
        let _ = self.order.insert_reserved(f.stamp, node);
        if f.recs.iter().any(|r| !r.revoked) {
            let _ = self.spare.insert_reserved(f.stamp, node);
        }
    }

    /// `node` has no records any more, or none to be kept: it leaves the lists.
    fn drop_file(&mut self, node: NodeId) -> Option<File> {
        let f = self.files.remove(&node)?;
        self.order.remove(&f.stamp);
        self.spare.remove(&f.stamp);
        Some(f)
    }

    fn drop_if_empty(&mut self, node: NodeId) {
        if self.files.get(&node).is_some_and(|f| f.recs.is_empty()) {
            self.drop_file(node);
        }
    }

    /// Begin a pass of the writeback: what failed in the last one is tried again.
    pub fn begin_pass(&mut self) {
        self.pass += 1;
        self.write_wanted = false;
        // (what failed in the last pass is not the reason of this one's)
        self.last_failure = None;
        self.writing = !self.files.is_empty();
    }

    /// The file whose spare grants are not to be taken back.
    fn keep_spares(&self) -> Option<NodeId> {
        self.keep.filter(|_| !self.own_spare)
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
        // (the files that were busy stay in the list of spares, marked, and are not looked at again by this request)
        while !done(self, fs) {
            let (keep, look, files) = (self.keep_spares(), self.look, &self.files);
            let Some((&st, &node)) = self
                .spare
                .iter()
                .find(|(_, n)| Some(**n) != keep && files.get(n).is_none_or(|f| f.busy != look))
            else {
                break;
            };
            let Some(file) = self.files.get_mut(&node) else {
                self.spare.remove(&st);
                continue;
            };
            let recs = &mut file.recs;
            let mut i = 0;
            let mut busy_here = false;
            let mut took_here = false;
            while i < recs.len() {
                if recs[i].revoked {
                    i += 1;
                    continue;
                }
                let (first, pages) = (recs[i].first, recs[i].pages);
                // (the pull rule, T394: the revoke is idle-only. A file with a stream-write call that has asked for leave and not returned answers busy and gives nothing: its grants are what the call waits to use. The
                // kernel owes one "look again" notice when the call returns)
                let back = match p.revoke_idle(node, first, pages) {
                    Ok(Some(b)) => b / PAGE,
                    Ok(None) => {
                        busy_here = true;
                        break;
                    }
                    Err(_) => {
                        // (a file whose VMO cannot be reached has nothing to take back: it is left as it is, and counted whole)
                        recs[i].revoked = true;
                        i += 1;
                        continue;
                    }
                };
                took_here = true;
                recs[i].revoked = true;
                let kept = still_held(p, node, (first, pages), recs[i].counted, back);
                if kept == 0 {
                    // (nothing of it was spent: the record and its promise go)
                    if let Some(r) = recs.remove(i) {
                        self.total -= r.counted;
                        if let Some(pr) = r.promise {
                            let _ = fs.release_promise(pr);
                        }
                    }
                    continue;
                }
                self.total -= recs[i].counted - kept;
                recs[i].counted = kept;
                // (priced again for the pages that were spent)
                if let Some(pr) = recs[i].promise.as_mut() {
                    let _ = fs.shrink_promise(pr, kept);
                }
                i += 1;
            }
            if took_here {
                self.took += 1;
                self.stats.revoked_files += 1;
            }
            if busy_here {
                self.busy = true;
                // (found busy once in this request: not asked again by a later round of it; an economy, not pinned by a test)
                file.busy = self.look;
            }
            if file.recs.is_empty() {
                self.drop_file(node);
            } else if !busy_here {
                self.spare.remove(&st);
            }
        }
        self.took
    }

    /// The requesting file's own records with nothing dirty under them **that start in the pages the request asks for** (`self.window`) are taken back (`pager_revoke`), as the last room before the writes of
    /// `promise`. `take_spares` leaves a writer's own grants (it is about to store under them), but the request's grant starts at the first page the writer has no leave for and covers the asked pages itself, so
    /// an own record inside them is granted again by it, and a record nothing is stored under holds blocks the request needs (on a volume of a few hundred blocks one such record of a page is priced above what
    /// the volume has to give: a database file updated in place with its journal). The revoke is **not** idle-only: the file's own stream call is the one asking (`revoke_idle` would answer busy for it, and a
    /// refusal that is a busy answer is BUDGET, never NO_SPACE), and what is taken starts where the same grant starts or after it, so it is granted again (what lies beyond the asked pages was speculation) or the request is refused whole. Records that start below the window
    /// (the call's earlier pages, whose leave it is waiting to use) or beyond it are not touched. A record that has a dirty page is not touched (writing it is the next step). One that is partly spent and clean is dropped
    /// whole; one that turns out dirty is kept, revoked and priced for what was spent, and written by `settle`, which the caller runs again. Returns whether a record was taken back.
    fn take_own_idle<P: Pages, D: Device>(&mut self, p: &mut P, fs: &mut Fs<D>) -> bool {
        let Some(node) = self.keep else {
            return false;
        };
        let window = self.window;
        let Some(recs) = self.files.get_mut(&node).map(|f| &mut f.recs) else {
            return false;
        };
        let mut took = false;
        let mut i = 0;
        while i < recs.len() {
            let (first, pages) = (recs[i].first, recs[i].pages);
            let inside = first >= window.0 && first < window.1;
            let idle = inside
                && !recs[i].revoked
                && p.dirty(node, first, pages).is_ok_and(|l| l.runs.is_empty());
            if !idle {
                i += 1;
                continue;
            }
            let back = match p.revoke(node, first, pages) {
                Ok(b) => b / PAGE,
                Err(_) => {
                    i += 1;
                    continue;
                }
            };
            took = true;
            recs[i].revoked = true;
            // (clean, whatever was spent: nothing is left to write)
            let clean = p.dirty(node, first, pages).is_ok_and(|l| l.runs.is_empty());
            if clean {
                if let Some(r) = recs.remove(i) {
                    self.total -= r.counted.min(self.total);
                    if let Some(pr) = r.promise {
                        let _ = fs.release_promise(pr);
                    }
                }
                continue;
            }
            let kept = still_held(p, node, (first, pages), recs[i].counted, back);
            self.total -= recs[i].counted - kept;
            recs[i].counted = kept;
            if let Some(pr) = recs[i].promise.as_mut() {
                let _ = fs.shrink_promise(pr, kept.max(1));
            }
            i += 1;
        }
        if took {
            self.stats.revoked_files += 1;
        }
        self.drop_if_empty(node);
        took
    }

    /// `Fs::reserve_pages`, noting a refusal for memory: it is not a full volume, and no room is to be made for it.
    fn reserve<D: Device>(&mut self, fs: &mut Fs<D>, pages: u64) -> Option<Reservation> {
        match fs.reserve_pages(pages) {
            Ok(r) => Some(r),
            Err(e) => {
                self.short |= e == FsError::Fs(Error::NoMemory);
                None
            }
        }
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
            if let Some(r) = self.reserve(fs, pages) {
                return Some(r);
            }
            if self.short {
                return None;
            }
            if own_only || !self.spare.values().any(|n| Some(*n) != self.keep_spares()) {
                break;
            }
            // one spare file at a time, until a promise fits or none is left (a busy file gives nothing: the loop ends)
            if self.take_spares(p, fs, |g, _| g.took > 0) == 0 {
                break;
            }
        }
        // (the requesting file's own idle records are room too, before any write: see `take_own_idle`; not for the speculation beyond the pages asked for, which would take back its own earlier speculation for more)
        if !own_only && self.take_own_idle(p, fs) {
            // (a record that was dirty after all is revoked and meets the window: written before a grant is made over it, as `grant` does first)
            let (first, end) = self.window;
            if let Some(node) = self.keep {
                if self
                    .settle(p, cache, fs, wall, node, first, end - first)
                    .is_err()
                {
                    return None;
                }
            }
            if let Some(r) = self.reserve(fs, pages) {
                return Some(r);
            }
        }
        // (the blocks promised to what is dirty are the volume's room too: write the oldest records back, one at a time, until a promise fits. What a transaction spends it takes from its own promise, and
        // the rest of it is free at once)
        // (two rounds: first the records that do not meet the pages the request is for; then, as the last resort before `NO_SPACE`, the requesting file's own records that do too, since the rest of what they
        // hold is a grant the writer can ask for again: a shortage is `NO_SPACE` only when it would remain with every promise given back. **A file whose write failed is not tried again in the request**, in
        // either round, and a failed write does not count against the bound: a failing disk is the pass's to report, and ends a `MakeRoom` with its error)
        let call = self.call;
        for last_resort in [false, true] {
            self.round += 1;
            let round = self.round;
            loop {
                let (keep, files) = (self.keep, &self.files);
                let Some(node) = self.order.values().copied().find(|n| {
                    files
                        .get(n)
                        .is_some_and(|f| f.tried != round && f.failed_here != call)
                        && (!own_only || Some(*n) == keep)
                }) else {
                    break;
                };
                // (a file is looked at again after a record of it was written: its other records are the room too, and a request on a nearly full volume is met by records of a few pages each, which cost the volume
                // nearly what a run does; the file is tried for good when it has no record to write, or the write failed)
                if let Some(f) = self.files.get_mut(&node) {
                    f.tried = round;
                }
                // (T394: only a record with a dirty page is written, never a spare or one a writer was granted and has stored nothing under: the first record of the file is not taken as it comes)
                let own = Some(node) == self.keep;
                let window = self.window;
                let at = self.files.get(&node).and_then(|f| {
                    f.recs.iter().position(|r| {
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
                if let Some(f) = self.files.get_mut(&node) {
                    f.recs.swap(0, i);
                }
                if let Step::Done(..) = self.write_record(p, cache, fs, node, wall) {
                    self.req_writes += 1;
                    if let Some(r) = self.reserve(fs, pages) {
                        return Some(r);
                    }
                    if let Some(f) = self.files.get_mut(&node) {
                        f.tried = 0;
                    }
                } else if let Some(f) = self.files.get_mut(&node) {
                    f.failed_here = call;
                }
                if self.short {
                    return None;
                }
            }
        }
        if !own_only && !*committed {
            *committed = true;
            self.stats.commits += 1;
            if fs.commit().is_ok() {
                if let Some(r) = self.reserve(fs, pages) {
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
        self.busy = false;
        self.look += 1;
        self.short = false;
        self.keep = Some(node);
        self.by_fault = fault;
        self.own_spare = fault;
        let answer = self.request_for(p, cache, fs, wall, node, offset, length, fault);
        self.by_fault = false;
        self.own_spare = false;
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
        // (asked again, by a retried or a stale request: what a record of the file holds already costs no block and no room)
        let most = asked.min(MAX_GRANT_PAGES);
        let have = self.covered_to(node, first, &[], first.saturating_add(MAX_GRANT_PAGES)) - first;
        let limit = self.budget.saturating_mul(2);
        if self.total >= limit && have < most {
            self.take_spares(p, fs, |g, _| g.total < limit);
        }
        let held_here = self
            .held
            .iter()
            .any(|h| matches!(h, Held::Fault(h) if h.node == node && h.offset / PAGE == first));
        let mut room = limit.saturating_sub(self.total);
        if room == 0 && have == 0 {
            if fault {
                if self.writing
                    && !held_here
                    && self.hold(FaultHeld {
                        node,
                        offset,
                        length,
                    })
                {
                    return Answer::Held;
                }
                if held_here {
                    return Answer::Held;
                }
                // (no writeback is under way to wait for, or no place to wait in: a fault is never refused for the budget)
                room = 1;
                self.stats.over_budget_for_a_fault += 1;
            } else {
                return self.refuse_for_budget(p, cache, fs, wall, node, first, asked);
            }
        }
        let want = if have >= most {
            have.min(MAX_GRANT_PAGES)
        } else {
            asked
                .clamp(MAX_RUN_PAGES, MAX_GRANT_PAGES)
                .min(room.saturating_add(have))
        };
        self.grant(p, cache, fs, wall, node, first, asked, want)
    }

    /// Keep a fault's request. `false`: there is no place for it.
    fn hold(&mut self, h: FaultHeld) -> bool {
        let kept = self.held.try_push_back(Held::Fault(h)).is_ok();
        self.stats.held += u64::from(kept);
        kept
    }

    /// The first run of pages at or after `from`, below `end`, that held faults of `node` wait on (a refusal of them would end the fault, which is
    /// never refused for the budget). Found by looking again, so that nothing is collected.
    fn next_held_range(&self, node: NodeId, from: u64, end: u64) -> Option<(u64, u64)> {
        let ranges = || {
            self.held.iter().filter_map(move |h| match h {
                Held::Fault(h) if h.node == node => {
                    let a = (h.offset / PAGE).max(from);
                    let b = (h.offset + h.length)
                        .div_ceil(PAGE)
                        .max(h.offset / PAGE + 1)
                        .min(end);
                    (a < b).then_some((a, b))
                }
                _ => None,
            })
        };
        let (start, mut stop) = ranges().min()?;
        // (each turn takes in at least one more range, or ends)
        while let Some(b) = ranges()
            .filter(|&(a, b)| a <= stop && b > stop)
            .map(|(_, b)| b)
            .max()
        {
            stop = b;
        }
        Some((start, stop))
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
        while let Some((a, b)) = self.next_held_range(node, at, end) {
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
                    // (refused for space: `grant` failed the range, the faults in it with it, and their requests are no longer wanted. **A refusal for the budget (a busy file, a record left to write) drops
                    // nothing**: the kernel's `BUDGET` never ends a fault and asks again for it only if the key's last request said call, so a fault the server forgot would wait for ever; it stays held and is
                    // served when the writeback ends or the file is idle)
                    if st != status::BUDGET {
                        self.held.retain(|h| match h {
                            Held::Fault(h) => {
                                h.node != node || h.offset / PAGE >= b || h.offset / PAGE < a
                            }
                            Held::Room(_) => true,
                        });
                    }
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
    /// transaction: up to about five transactions are made before the request is answered (`grant` calls it again after each promise, since making room may take a record back; a record is written once). It is done for correctness, not for room, and only for the file the request is for.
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
            let Some(i) = self.files.get(&node).and_then(|f| {
                f.recs
                    .iter()
                    .position(|r| r.revoked && r.first < first + count && first < r.first + r.pages)
            }) else {
                return Ok(());
            };
            if let Step::Failed(_, e) = self.write_record_at(p, cache, fs, node, i, wall) {
                // (the kernel's own refusal passes through; the file system's, a full volume or a device that failed, is NO_SPACE: the kernel has no status for the device, and the writer is refused its grant either way)
                return Err(match e {
                    OpError::Pager(error) => error.0,
                    OpError::Fs(FsError::Fs(Error::NoMemory)) => status::NO_MEMORY,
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
        fn largest<D: Device>(g: &mut Grants, fs: &mut Fs<D>, c: u64) -> Option<Reservation> {
            let mut n = c;
            while n >= 1 && !g.short {
                if let Some(r) = g.reserve(fs, n) {
                    return Some(r);
                }
                n /= 2;
            }
            None
        }
        let best = largest(self, fs, c);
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
            return largest(self, fs, c);
        }
        if let Some(r) = best {
            let _ = fs.release_promise(r);
        }
        if let Some(r) = self.promise(p, cache, fs, wall, need, committed, false) {
            return Some(r);
        }
        *heavy_failed = true;
        largest(self, fs, c)
    }

    /// The first page at or after `from` of `node` that no live record (one not taken back) and no piece of `made` covers; the walk stops once at or past `end` (a file may have thousands of records in a row).
    fn covered_to(
        &self,
        node: NodeId,
        from: u64,
        made: &[(u64, u64, Reservation)],
        end: u64,
    ) -> u64 {
        let recs = self.files.get(&node).map(|f| &f.recs);
        let mut at = from;
        // (each turn moves past at least one more piece, or ends)
        while at < end {
            let holds = |first: u64, pages: u64| first <= at && at < first + pages;
            let next = recs
                .into_iter()
                .flatten()
                .filter(|r| !r.revoked && holds(r.first, r.pages))
                .map(|r| r.first + r.pages)
                .chain(
                    made.iter()
                        .filter(|(first, n, _)| holds(*first, *n))
                        .map(|(first, n, _)| first + n),
                )
                .next();
            match next {
                Some(end) => at = end,
                None => break,
            }
        }
        at
    }

    /// Where the next such record or piece after page `at` starts, no further than `end`.
    fn gap_end(&self, node: NodeId, at: u64, end: u64, made: &[(u64, u64, Reservation)]) -> u64 {
        self.files
            .get(&node)
            .into_iter()
            .flat_map(|f| &f.recs)
            .filter(|r| !r.revoked)
            .map(|r| r.first)
            .chain(made.iter().map(|m| m.0))
            .filter(|&first| first > at)
            .fold(end, u64::min)
    }

    /// Has `node` a live record with nothing dirty that a call asking for `[first, first + asked)` cannot be waiting to use: one past what it asks for, or one before it with a page between that has no leave
    /// (the call has leave for every page from its start to `first`)?
    fn has_other_ranges<P: Pages>(&self, p: &mut P, node: NodeId, first: u64, asked: u64) -> bool {
        let Some(recs) = self.files.get(&node).map(|f| &f.recs) else {
            return false;
        };
        let mut low = first;
        while let Some(r) = recs
            .iter()
            .find(|r| !r.revoked && r.first < low && low <= r.first + r.pages)
        {
            low = r.first;
        }
        recs.iter().any(|r| {
            !r.revoked
                && (r.first + r.pages < low || r.first >= first.saturating_add(asked))
                && p.dirty(node, r.first, r.pages)
                    .is_ok_and(|l| l.runs.is_empty())
        })
    }

    /// Grant `want` pages from `first`: promise blocks, in records of at most 64 pages, for those of them that no record of the file holds already (**a page is in one live record at most**: a request
    /// asked again, by a write that a signal interrupted and the library retried, or one that overlaps an earlier one, holds no second promise).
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
        // (one number for the whole grant: a file whose write failed is not tried again in it)
        self.call += 1;
        // (a taken-back record of the file whose window the grant meets is written first)
        if let Err(st) = self.settle(p, cache, fs, wall, node, first, want) {
            return self.refuse_for_settle(p, node, first, asked, st);
        }
        let mut committed = false;
        let mut heavy_failed = false;
        let mut made: FVec<(u64, u64, Reservation)> = FVec::new();
        let end = first.saturating_add(want);
        // (looked at afresh each turn: making room may write or drop a record that was counted, and its pages are then promised again)
        loop {
            let at = self.covered_to(node, first, &made, end);
            if at >= end {
                break;
            }
            // (the place of the promise in the list first: a promise made has somewhere to be)
            if made.try_reserve(1).is_err() {
                self.short = true;
                break;
            }
            let stop = self.gap_end(node, at, end, &made);
            let c = (stop - at).min(MAX_RUN_PAGES);
            let need = first.saturating_add(asked).saturating_sub(at).min(c);
            let r = if need == 0 {
                self.reserve(fs, c)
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
            // (`promise` may have taken back one of this file's own records with a dirty page (`own_spare`: a fault, a `MakeRoom`): it is written before any grant is made over its window, as at the start (B1))
            if let Err(st) = self.settle(p, cache, fs, wall, node, first, want) {
                for r in r.into_iter().chain(made.into_iter().map(|m| m.2)) {
                    let _ = fs.release_promise(r);
                }
                return self.refuse_for_settle(p, node, first, asked, st);
            }
            // (making room may have written or dropped a record that was counted. One ahead: the gap is longer, and one promise for it costs less than two. One behind: the pieces after it stand beyond a hole, so all are given
            // back. Records only go here, so this ends)
            let behind = self.covered_to(node, first, &made, at) < at;
            if behind || self.gap_end(node, at, end, &made) > stop {
                if let Some(r) = r {
                    let _ = fs.release_promise(r);
                }
                if behind {
                    while let Some((_, _, r)) = made.pop() {
                        let _ = fs.release_promise(r);
                    }
                }
                heavy_failed = false;
                continue;
            }
            let Some(r) = r else { break };
            let n = r.pages();
            // (into the room made above)
            if let Err((_, _, r)) = push(&mut made, (at, n, r)) {
                let _ = fs.release_promise(r);
                break;
            }
        }
        let got = self.covered_to(node, first, &made, end).min(end) - first;
        if got == 0 {
            // (pieces beyond a hole that could not be filled)
            while let Some((_, _, r)) = made.pop() {
                let _ = fs.release_promise(r);
            }
            if self.short {
                return self.refuse_for_memory(p, node, first, asked);
            }
            // (the shortage is a busy file's grants, which an idle-only revoke does not take back: not a full volume. A stream write is refused for the budget and asks `MakeRoom`, which waits for it; a fault, which
            // cannot wait here, is refused as it was)
            // (the shortage may be promises for ranges of this file that the asking call is not writing, abandoned by a write that was interrupted and not made again: a `MakeRoom`, made when this call has
            // returned, takes them back, so the call is refused for the budget and asks; a fault has taken them already)
            if self.busy
                || self.more_to_write
                || (!self.by_fault && self.has_other_ranges(p, node, first, asked))
            {
                if self.by_fault {
                    // (a fault is held, never refused: it is served again when a writeback ends or the kernel says a busy file is idle)
                    let held_here = self.held.iter().any(
                        |h| matches!(h, Held::Fault(h) if h.node == node && h.offset / PAGE == first),
                    );
                    if self.more_to_write {
                        // (held for a record the request had no more writes for: a pass is wanted now, not when the commit tick comes, which under `LAZY_WRITEBACK` is never)
                        self.write_wanted = true;
                    }
                    if !held_here
                        && !self.hold(FaultHeld {
                            node,
                            offset: first * PAGE,
                            length: asked.min(MAX_GRANT_PAGES) * PAGE,
                        })
                    {
                        return self.refuse_for_memory(p, node, first, asked);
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
        // (the room of the records, before the kernel is told of the grant)
        let fresh = match self.room_for(node, made.len()) {
            Ok(f) => f,
            Err(NoMemory) => {
                for (_, _, r) in made {
                    let _ = fs.release_promise(r);
                }
                return self.refuse_for_memory(p, node, first, asked);
            }
        };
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
        if let Some(file) = fresh {
            let _ = self.files.insert_reserved(node, file);
        }
        let Some(recs) = self.files.get_mut(&node).map(|f| &mut f.recs) else {
            return Answer::Refused(status::NO_MEMORY);
        };
        let mut new_pages = 0;
        for (at, n, r) in made {
            let used = n.min((first + granted).saturating_sub(at));
            if used == 0 {
                let _ = fs.release_promise(r);
                continue;
            }
            new_pages += used;
            self.total += used;
            self.next_id += 1;
            let rec = Rec {
                id: self.next_id,
                first: at,
                pages: used,
                counted: used,
                revoked: false,
                promise: Some(r),
            };
            // (into the room made above)
            let _ = push(recs, rec);
        }
        self.stats.granted_pages += new_pages;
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

    /// A record the grant's window meets could not be written (`settle`).
    fn refuse_for_settle<P: Pages>(
        &mut self,
        p: &mut P,
        node: NodeId,
        first: u64,
        asked: u64,
        st: i32,
    ) -> Answer {
        self.stats.refused_space += 1;
        p.fail_grant(node, first, asked.min(MAX_GRANT_PAGES), st);
        Answer::Refused(st)
    }

    fn refuse_for_memory<P: Pages>(
        &mut self,
        p: &mut P,
        node: NodeId,
        first: u64,
        asked: u64,
    ) -> Answer {
        p.fail_grant(node, first, asked.min(MAX_GRANT_PAGES), status::NO_MEMORY);
        Answer::Refused(status::NO_MEMORY)
    }

    /// The room for `n` more records of `node`; a file new to the lists is answered, made and not yet listed.
    fn room_for(&mut self, node: NodeId, n: usize) -> Result<Option<File>, NoMemory> {
        if let Some(f) = self.files.get_mut(&node) {
            f.recs.try_reserve(n)?;
            return Ok(None);
        }
        let files = self.files.len() + 1;
        self.files.reserve(1)?;
        self.order.fit_for(files)?;
        self.spare.fit_for(files)?;
        Ok(Some(File {
            recs: FVec::try_with_capacity(n)?,
            ..File::default()
        }))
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
        while let Some(front) = self.held.front() {
            if matches!(front, Held::Fault(_))
                && self.total >= self.budget.saturating_mul(2)
                && self.writing
            {
                break;
            }
            // (taken out while it is served, and put back into the place it left if it goes on waiting)
            let Some(h) = self.held.pop_front() else {
                break;
            };
            match h {
                Held::Fault(h) => {
                    let kept = self.held.len();
                    self.serving = true;
                    let a = self.request(p, cache, fs, wall, h.node, h.offset, h.length, true);
                    self.serving = false;
                    // (held again, for a busy file: it goes back to the front as it was, whatever the request pushed, and the queue waits for what frees it)
                    if a == Answer::Held {
                        self.held.truncate(kept);
                        let _ = self.held.try_push_front(Held::Fault(h));
                        break;
                    }
                }
                Held::Room(mut r) => match self.serve_room(p, cache, fs, wall, &mut r, idle) {
                    Some(result) => {
                        let written = self.written_bytes.saturating_sub(r.written_from);
                        // (its place was made when it was queued)
                        let _ = self.done.try_push_back(RoomDone {
                            tag: r.tag,
                            result: result.map(|allowed| (allowed, written)),
                        });
                    }
                    None => {
                        let _ = self.held.try_push_front(Held::Room(r));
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
    ) -> Result<(), RoomError> {
        // (its place in the queue, the names it waits for and the place of its answer, before it is queued: with none of that it is refused now)
        let no_memory = |_| RoomError::Status(status::NO_MEMORY);
        let answers = self.rooms() + 1;
        self.done.try_reserve(answers).map_err(no_memory)?;
        self.held.try_reserve(1).map_err(no_memory)?;
        let pending = self.dirty_ids(p).map_err(no_memory)?;
        let _ = self.held.try_push_back(Held::Room(RoomReq {
            tag,
            node,
            offset,
            length,
            why,
            pending,
            written_from: self.written_bytes,
            rescan: false,
        }));
        self.serve_queue(p, cache, fs, wall, false);
        Ok(())
    }

    /// The ids of the records that have a dirty page now, **bounded**, as a `MakeRoom` names them at its arrival (and again, whenever a room that parked for a busy file is looked at: at every look while a file is busy, not only after it went idle).
    fn dirty_ids<P: Pages>(&self, p: &mut P) -> Result<FVec<u64>, NoMemory> {
        let mut pending = FVec::new();
        // (**bounded**: at most `ARRIVAL_SCAN` records are looked at, the oldest files' first, the order the pass writes them in; a record beyond them is not waited for: its room is made by the pass in due
        // course, and the answer stays right, for it says only what was allowed)
        let mut looked = 0usize;
        'scan: for n in self.order.values() {
            let Some(f) = self.files.get(n) else {
                continue;
            };
            for r in &f.recs {
                if looked >= ARRIVAL_SCAN {
                    break 'scan;
                }
                looked += 1;
                // (a record whose state is not known is neither waited for nor written: as the pass treats it)
                if p.dirty(*n, r.first, r.pages)
                    .is_ok_and(|l| !l.runs.is_empty())
                {
                    pending.try_push(r.id).map_err(|_| NoMemory)?;
                }
            }
        }
        pending.sort_unstable();
        Ok(pending)
    }

    /// The error of the last writeback step that failed in this pass, if any.
    pub fn last_failure(&self) -> Option<OpError> {
        self.last_failure
    }

    /// The next `MakeRoom` request that is finished, in the order they finished.
    pub fn next_done(&mut self) -> Option<RoomDone> {
        self.done.pop_front()
    }

    /// The finished `MakeRoom` tagged `tag`, taken out of the answers if it is among them.
    pub fn done_for(&mut self, tag: u64) -> Option<RoomDone> {
        let mut mine = None;
        self.done.retain(|d| {
            if d.tag == tag {
                mine = Some(*d);
            }
            d.tag != tag
        });
        mine
    }

    /// Is a record of `r.pending` still there (not written back, not given up)? With `dirty_only`, one that has no dirty page any more (it was cleaned some other way) does not count.
    fn pending_left<P: Pages>(&self, p: &mut P, r: &RoomReq, dirty_only: bool) -> bool {
        if r.pending.is_empty() {
            return false;
        }
        for (n, f) in self.files.iter() {
            for x in &f.recs {
                if r.pending.binary_search(&x.id).is_ok()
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

    /// Look at the request at the front of the queue: `Some(allowed bytes)` or the error that ends it, `None` while it waits for the pass.
    fn serve_room<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        r: &mut RoomReq,
        idle: bool,
    ) -> Option<Result<u64, RoomError>> {
        if r.rescan {
            match self.dirty_ids(p) {
                Ok(ids) => r.pending = ids,
                Err(NoMemory) => return Some(Err(RoomError::Status(status::NO_MEMORY))),
            }
            r.rescan = false;
        }
        let dirty_left = self.pending_left(p, r, idle);
        let left = dirty_left;
        self.busy = false;
        self.look += 1;
        self.short = false;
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
        // (the file's own spares only when no writeback it waits for is left to make room, or the pass has nothing more to try: a fault served just before it keeps its page)
        self.own_spare = !left || idle;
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
            let a = self.grant(p, cache, fs, wall, r.node, first, asked, want);
            self.serving = false;
            match a {
                Answer::Granted(n) => Some(Ok((n * PAGE).saturating_sub(in_page).min(length))),
                // (refused for space while records it named are still to be written: what they free is waited for, the pass is running; at its end the refusal stands)
                Answer::Refused(st) if st == status::NO_SPACE && left && !idle => None,
                // (at its end with such a record still there, the writeback's error says why: `settle` answers NO_SPACE for a device that failed)
                Answer::Refused(st) if st == status::NO_SPACE && left => Some(Err(self.failure())),
                // (the room is short of what a busy file holds, which an idle-only revoke does not take back: it waits, and is looked at again when the kernel says the file is idle (the notice), a writeback ends or a record is
                // written. A writer is never answered "nothing allowed" for it: the library would fail the live writer with `BUDGET`, `Room::after`)
                Answer::Refused(st)
                    if st == status::BUDGET
                        && (self.busy || ((left || self.more_to_write) && !idle)) =>
                {
                    None
                }
                // (at the end of the pass with a record that could not be written, or one the bound of the request left unwritten: the pass's own error ends it)
                Answer::Refused(st) if st == status::BUDGET => Some(Err(self.failure())),
                Answer::Refused(st) => Some(Err(RoomError::Status(st))),
                Answer::Held => None,
            }
        } else if !left {
            // (the limit is reached and no record it named is left: a busy file that holds the limit is waited for. With none the writer is told nothing was allowed: reachable only when the limit is held by dirty
            // pages of other files made after the arrival; the writer's library goes on if bytes were written back meanwhile (`Room::after`), and fails with the budget's refusal otherwise)
            if self.busy {
                None
            } else {
                Some(Ok(0))
            }
        } else if idle && dirty_left {
            Some(Err(self.failure()))
        } else {
            None
        };
        self.keep = None;
        self.own_spare = false;
        // (parked for a busy file: when it is looked at again, after the notice, the records that are dirty then are what it waits for)
        if out.is_none() && self.busy {
            r.rescan = true;
        }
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
        let mut after = 0;
        while let Some((st, node)) = self.next_file(after) {
            after = st;
            let pass = self.pass;
            let Some(recs) = self
                .files
                .get_mut(&node)
                .filter(|f| f.failed != pass)
                .map(|f| &mut f.recs)
            else {
                continue;
            };
            let mut i = 0;
            while i < recs.len() {
                let (first, pages) = (recs[i].first, recs[i].pages);
                // (an error is not a clean record: the kernel call can fail for more than a VMO that is gone (a refused query), and a record whose state is not known is neither written nor dropped)
                let Ok(l) = p.dirty(node, first, pages) else {
                    i += 1;
                    continue;
                };
                if !l.runs.is_empty() {
                    pick = Some((node, i));
                    break;
                }
                if !recs[i].revoked {
                    i += 1;
                    continue;
                }
                // (taken back and nothing of it dirty, however it came to be clean: nothing is left to write, and its promise and its count are given back)
                if let Some(r) = recs.remove(i) {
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
            self.drop_if_empty(node);
            if pick.is_some() {
                break;
            }
        }
        let Some((node, i)) = pick else {
            self.writing = false;
            // (nothing is left to try in this pass: a `MakeRoom` that still waits for a record waits for one that cannot be written, and ends with the error)
            self.serve_queue(p, cache, fs, wall, true);
            return Step::Idle;
        };
        if let Some(f) = self.files.get_mut(&node) {
            f.recs.swap(0, i);
        }
        let r = self.write_record(p, cache, fs, node, wall);
        if let Step::Failed(..) = r {
            let pass = self.pass;
            if let Some(f) = self.files.get_mut(&node) {
                f.failed = pass;
            }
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
        let Some(recs) = self.files.get_mut(&node).map(|f| &mut f.recs) else {
            return Step::Idle;
        };
        let Some(rec) = recs.get_mut(i) else {
            self.drop_if_empty(node);
            return Step::Idle;
        };
        let (first, pages) = (rec.first, rec.pages);
        if !rec.revoked {
            if let Ok(b) = p.revoke(node, first, pages) {
                let kept = still_held(p, node, (first, pages), rec.counted, b / PAGE);
                self.total -= rec.counted - kept;
                rec.counted = kept;
            }
            rec.revoked = true;
        }
        let Some(promise) = rec.promise.take() else {
            self.remove_record(node, i);
            return Step::Idle;
        };
        match cache.write_back(p, fs, node, (first, pages), promise, wall) {
            Ok((back, left)) => {
                let _ = fs.release_promise(left);
                self.remove_record(node, i);
                self.stats.transactions += back.transactions;
                self.written_bytes += back.bytes;
                Step::Done(node, back)
            }
            Err((e, promise)) => {
                if let Some(rec) = self.files.get_mut(&node).and_then(|f| f.recs.get_mut(i)) {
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
        let n = self.files.get(&node).map_or(0, |f| f.recs.len());
        for _ in 0..n {
            match self.write_record(p, cache, fs, node, wall) {
                Step::Failed(_, e) => {
                    err.get_or_insert(e);
                    // (the failed record is first still: the next is tried by turning it to the back)
                    if let Some(f) = self.files.get_mut(&node) {
                        f.recs.rotate_left(1);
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
        self.flush_all_serving(p, cache, fs, wall, true)
    }

    /// [`Grants::flush_all`], with `serve` false: the held faults and rooms are not served after it (a change of a file's size that goes on after the pass: a page granted just before a cut would be lost with it).
    pub fn flush_all_serving<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
        serve: bool,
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
        if serve {
            self.serve_queue(p, cache, fs, wall, true);
        }
        match err {
            None => Ok(()),
            Some(e) => Err(e),
        }
    }

    /// The `i`th record of `node` goes, with its count.
    fn remove_record(&mut self, node: NodeId, i: usize) {
        if let Some(r) = self.files.get_mut(&node).and_then(|f| f.recs.remove(i)) {
            debug_assert!(
                r.counted <= self.total,
                "a record counts more than the total"
            );
            self.total -= r.counted.min(self.total);
        }
        self.drop_if_empty(node);
    }

    /// The file is gone (unlinked and closed): its records go, with their promises. The pages it holds are dropped with the VMO.
    pub fn forget<D: Device>(&mut self, fs: &mut Fs<D>, node: NodeId) {
        if let Some(mut f) = self.drop_file(node) {
            while let Some(r) = f.recs.pop() {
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
        let done = &mut self.done;
        self.held.retain(|h| match h {
            Held::Fault(h) => h.node != node,
            Held::Room(r) => {
                if r.node == node {
                    // (a request that waited for this file is answered, or the server's record of it and the client's call would wait for ever; the place of its answer was made when it was queued)
                    let _ = done.try_push_back(RoomDone {
                        tag: r.tag,
                        result: Err(RoomError::Gone),
                    });
                }
                r.node != node
            }
        });
    }
}
