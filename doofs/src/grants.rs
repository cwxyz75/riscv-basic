//! What `fsd` does with the requests for leave to dirty pages (STR10; `docs/reference/SYSCALLS.md` "Grants", `work/STR10.md`): the pure half, behind the kernel's calls (`cache::Pages`) and the file
//! system (`Fs`), so that a host test can drive it with a model of both.
//!
//! **The rules it keeps**
//!
//! * **Blocks are promised before a page can go dirty** (ST7: no page goes dirty without a grant, so every dirty page has a promise). A request names the first page that lacks leave and the bytes
//!   the write wants; the server grants `max(asked, 64 pages)` (at most [`MAX_GRANT_PAGES`]) in **records of at most 64 pages, one promise each** (`Fs::reserve_pages`; **one promise is spent by
//!   exactly one transaction**), or as many as fit. Short of blocks it takes back the **spare grants** first, oldest first (`pager_revoke`: the unspent pages come back, a record none of whose pages
//!   was spent gives its whole promise back and one with some spent is priced again for those), then commits once (what a transaction retired becomes free), and only then refuses with `NO_SPACE`
//!   (a full disk is a refusal at the write, never after it).
//! * **The dirty budget** (a tenth of RAM for the volume; the figure is the server's): at the budget the server is to write back at once ([`Grants::wants_writeback`]). At twice the budget, after
//!   the spare grants were taken back, a request with 0 (a stream write) is granted as far as the budget allows and the rest refused at once with `BUDGET` (the library asks the server to make
//!   room, 2b), except that **a request with 0 for a page a held fault waits on is granted its page** (the grant satisfies the fault; `pager_fail_grant` ends every waiter of the page, so a refusal
//!   would kill a mapped store), and a fault's request (1) is **held**, in the one queue, while a writeback is under way, and granted when it ends: a request that says it is a fault is never refused for the budget. **Not
//!   guaranteed:** a fault that joins a key a call asked for first (or a call that joins one before its request was written) reaches the server as a call (0), and a refusal then ends it too; the kernel
//!   does not tell the server (`work/STR10.md`, "Open: a refusal and a fault that joined").
//! * **Writeback is a record at a time** ([`Grants::step`]): the record's unspent pages are revoked, the dirty pages of its range written in one transaction (`Cache::write_back`) and the promise's
//!   rest given back. The server yields between steps. A step that fails (`NO_SPACE`, a device error) leaves the pages dirty (`pager_writeback_fail`), the promise whole and the record where it was: the
//!   file stays on the list, a later step and `sync` try again, and `sync` answers the error.
//! * **The list of files that have records is the list of files that may be dirty** (every dirty page has a grant): a whole-volume sync needs no scan of the VMOs.

use crate::cache::{Back, Cache, OpError, Pages, PAGE};
use crate::{Fs, NodeId, Reservation, MAX_RUN_PAGES};
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use fsfmt::Device;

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
    first: u64,
    pages: u64,
    /// The pages of it that may be dirty (not taken back).
    counted: u64,
    revoked: bool,
    promise: Option<Reservation>,
}

/// A fault's request kept until the writeback ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Held {
    node: NodeId,
    offset: u64,
    length: u64,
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
            failed: BTreeSet::new(),
            stats: GrantStats::default(),
        }
    }

    pub fn stats(&self) -> GrantStats {
        self.stats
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
        self.held.len()
    }
    /// The first page of each request held, with its file.
    pub fn held_pages(&self) -> Vec<(NodeId, u64)> {
        self.held
            .iter()
            .map(|h| (h.node, h.offset / PAGE))
            .collect()
    }
    /// Is a writeback pass under way?
    pub fn writing(&self) -> bool {
        self.writing
    }
    /// At or over the budget: the server writes back at once.
    pub fn wants_writeback(&self) -> bool {
        self.total >= self.budget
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

    /// Begin a pass of the writeback: what failed in the last one is tried again.
    pub fn begin_pass(&mut self) {
        self.failed.clear();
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
        let mut visited = 0;
        while !done(self, fs) {
            let keep = self.keep;
            let Some((&st, &node)) = self.spare.iter().find(|(_, n)| Some(**n) != keep) else {
                break;
            };
            self.spare.remove(&st);
            visited += 1;
            self.stats.revoked_files += 1;
            let Some(recs) = self.files.get_mut(&node) else {
                continue;
            };
            let mut i = 0;
            while i < recs.len() {
                if recs[i].revoked {
                    i += 1;
                    continue;
                }
                let (first, pages) = (recs[i].first, recs[i].pages);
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
            if recs.is_empty() {
                self.files.remove(&node);
                self.untouch(node);
            }
        }
        visited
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
            // one spare file at a time, until a promise fits or none is left
            let mut once = true;
            self.take_spares(p, fs, |_, _| !core::mem::take(&mut once));
        }
        // (the blocks promised to what is dirty are the volume's room too: write the oldest records back, one at a time, until a promise fits. What a transaction spends it takes from its own promise, and
        // the rest of it is free at once)
        let mut tried = BTreeSet::new();
        while let Some(node) = self
            .order
            .values()
            .copied()
            .find(|n| !tried.contains(n) && (!own_only || Some(*n) == self.keep))
        {
            tried.insert(node);
            if Some(node) == self.keep {
                // (the file the request is for: only a record every page of which is dirty is written, since its writeback takes back no grant the writer is waiting to use)
                let at = self.files.get(&node).and_then(|recs| {
                    recs.iter().position(|r| {
                        p.dirty(node, r.first, r.pages)
                            .is_ok_and(|l| l.runs.len() == 1 && l.runs[0] == (r.first, r.pages))
                    })
                });
                let Some(i) = at else { continue };
                if let Some(recs) = self.files.get_mut(&node) {
                    recs.swap(0, i);
                }
            }
            if let Step::Done(..) = self.write_record(p, cache, fs, node, wall) {
                if let Ok(r) = fs.reserve_pages(pages) {
                    return Some(r);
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
        let answer = self.request_for(p, cache, fs, wall, node, offset, length, fault);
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
        if self.total >= self.budget && !self.writing && !self.serving {
            self.writing = true;
        }
        let limit = self.budget.saturating_mul(2);
        if self.total >= limit {
            self.take_spares(p, fs, |g, _| g.total < limit);
        }
        let held_here = self
            .held
            .iter()
            .any(|h| h.node == node && h.offset / PAGE == first);
        let mut room = limit.saturating_sub(self.total);
        if room == 0 {
            if fault {
                if self.writing && !held_here {
                    self.held.push_back(Held {
                        node,
                        offset,
                        length,
                    });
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
                    self.held
                        .retain(|h| h.node != node || h.offset / PAGE >= b || h.offset / PAGE < a);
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
            recs.push(Rec {
                first: at,
                pages: used,
                counted: used,
                revoked: false,
                promise: Some(r),
            });
        }
        self.stats.granted_pages += granted;
        // (a fault that waited on a page the grant covers is satisfied by it)
        self.held.retain(|h| {
            h.node != node || h.offset / PAGE < first || h.offset / PAGE >= first + granted
        });
        self.touch(node);
        Answer::Granted(granted)
    }

    /// Serve the held requests again in the order they came, after a step (the room a writeback made) or at the end of a pass (when nothing is waited for any more). Stops at the first still held.
    pub fn serve_held<P: Pages, D: Device>(
        &mut self,
        p: &mut P,
        cache: &mut Cache,
        fs: &mut Fs<D>,
        wall: u64,
    ) {
        while let Some(h) = self.held.front().copied() {
            let limit = self.budget.saturating_mul(2);
            if self.total >= limit && self.writing {
                break;
            }
            self.held.pop_front();
            self.serving = true;
            self.request(p, cache, fs, wall, h.node, h.offset, h.length, true);
            self.serving = false;
        }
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
            self.serve_held(p, cache, fs, wall);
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
                Step::Done(node, back)
            }
            Err((e, promise)) => {
                if let Some(rec) = self.files.get_mut(&node).and_then(|r| r.get_mut(i)) {
                    rec.promise = Some(promise);
                }
                // (the file goes to the back of the line: the others are written first)
                self.touch(node);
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
        self.serve_held(p, cache, fs, wall);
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
        self.held.retain(|h| h.node != node);
    }
}
