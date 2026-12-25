//! T335 section 4, check 2, the walker's part (slice A, ASC1): `kcore::mapwalk::MapperWalk` against a reference that visits every owner of every node.
//!
//! Random families (PRIVATE and SNAPSHOT children, nested; children whose last holder goes, so hidden nodes merge into their last child) and random
//! address spaces with fresh owner ids (regions on random nodes with random windows, read and write faults, unmaps that split a region, spaces that end).
//! A **change** is the decommit's, of the root or of a node in the middle of the family: a batch of the VMO's pages leaves its index (`range_step`), and the walk begins in the same hold. The walk then runs
//! **a step at a time, with random operations between the steps**, each step's apply clearing that owner's translations of that node
//! (`unmap_vmo_pages`), as the decommit's part B does. Checked:
//!
//! * ML1 (`Vmos::audit_maps`) after every step and every operation;
//! * when the walk ends, no space has a translation of a frame the change took (the frames are still held by the batch, so a frame number cannot have
//!   been reused: a translation of one is stale);
//! * every `(node, owner)` whose window met the pages at the change, and still does at the end, was visited.
//!
//! The same walker also runs a **swap-out** (a page in transit, rooted at a hidden node most of the time, with operations between the steps) and **reclaim
//! aging** (a random mask, the kernel's own window arithmetic `Visit::age_window`, used pages against the translations' flags). Every walk is the pre-order
//! subtree cursor (VID3), run with random SNAPSHOTs and merges between its steps (a node put over another, a hidden node merged into its last child).
//!
//! **Negative controls** (each must be caught; they are standing tests here, not hand edits): the bound read before the change (a space that maps the
//! VMO in between is left stale); a walk that stops at the first owner; an owner-major walk that visits each owner in the first node it finds it in and
//! skips its second node.
//!
//! **Cost**: a PRIVATE parent with many mapped children is walked in O(mappings): the walker's own count of what it looked at (`MapperWalk::work`) grows
//! linearly with the children, where the owner-major walk it replaced descended over every child for each owner.
mod common;
use common::{FakeMem, Rng};
use kcore::aspace::{Access, AddressSpace, ChildMode, Vmos};
use kcore::frame::{FrameDb, Pfn};
use kcore::job::{JobId, Jobs, Limits};
use kcore::mapwalk::{MapperWalk, Visit, WalkStep, STEP_SLACK, WALK_BUDGET};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use std::collections::{BTreeSet, HashSet};

const BASE: u64 = 0x10_0000_0000;
const PAGE: u64 = 4096;
/// The root's pages; every node is at most this big.
const ROOT_PAGES: u64 = 24;
/// Each region gets a slot of this many pages in its space.
const SLOT: u64 = 64;
const SEEDS: u64 = if cfg!(miri) { 4 } else { 150 };

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Walker {
    /// `MapperWalk`, begun in the hold of the change.
    Real,
    /// `MapperWalk`, begun before the change, with a new space mapping the VMO in between (negative control).
    BoundBefore,
    /// `MapperWalk`, stopped after its first visit (negative control).
    StopAtFirst,
    /// Owner-major: each owner once, in the first node it maps (negative control).
    OwnerMajor,
}

struct Space {
    owner: u64,
    a: AddressSpace,
    next_slot: u64,
}

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
    root: u64,
    /// The VMOs this test holds a reference on (the root first), and their sizes.
    nodes: Vec<(u64, u64)>,
    spaces: Vec<Space>,
    next_owner: u64,
    rng: Rng,
}

impl W {
    fn new(seed: u64) -> W {
        W::with_root(seed, false)
    }

    /// A world whose root is an ordinary VMO, or (`pager`, STR23) a **pager's**: its pages are supplied, and the family below it is copies of it and SNAPSHOTs of the copies, hidden nodes
    /// under a pager (the root itself is never a SNAPSHOT's source: `NotCopyable`).
    fn with_root(seed: u64, pager: bool) -> W {
        let mm = Mm {
            db: FrameDb::new(4000, 40_000),
            mem: FakeMem::default(),
        };
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        vmos.reserve_one().unwrap();
        let root = if pager {
            // (STR22: a pager's VMO is a file: its content is the root's pages, and the server has granted every page, so a store is no request)
            let r = vmos
                .create_pager_file_in(
                    &mut jobs,
                    job,
                    (7, None),
                    1,
                    (ROOT_PAGES * PAGE, 1),
                    vmos.host_uids(1),
                    0,
                )
                .unwrap();
            vmos.trap_grant(&mut jobs, r.id, 7, (0, ROOT_PAGES))
                .unwrap();
            r
        } else {
            vmos.create_in(&mut jobs, ROOT_PAGES, job, vmos.host_uids(1))
                .unwrap()
        };
        W {
            mm,
            vmos,
            jobs,
            job,
            root: root.id,
            nodes: vec![(root.id, ROOT_PAGES)],
            spaces: Vec::new(),
            next_owner: 10,
            rng: Rng::new(seed),
        }
    }

    fn audit(&self) -> Result<(), String> {
        let spaces: Vec<&AddressSpace> = self.spaces.iter().map(|s| &s.a).collect();
        self.vmos.audit_maps(&spaces)
    }

    /// A new space with a fresh owner id, mapping one to three nodes (the root more often than the rest), each with some pages faulted in; with
    /// `only`, that node (id, size) alone.
    fn new_space(&mut self, only: Option<(u64, u64)>) {
        let mut a = AddressSpace::new(PageTable::new(&mut self.mm).unwrap());
        a.set_owner_fresh(self.next_owner);
        self.spaces.push(Space {
            owner: self.next_owner,
            a,
            next_slot: 0,
        });
        self.next_owner += 1;
        let i = self.spaces.len() - 1;
        if let Some(node) = only {
            self.map_node(i, node);
            return;
        }
        for _ in 0..1 + self.rng.below(3) {
            let node = if self.rng.chance(40) {
                0
            } else {
                self.rng.below(self.nodes.len() as u64) as usize
            };
            self.map_more(i, node);
        }
    }

    /// Space `i` maps a random window of node `node` (an index into `nodes`) and faults some of its pages in.
    fn map_more(&mut self, i: usize, node: usize) {
        self.map_node(i, self.nodes[node]);
    }

    /// Space `i` maps a random window of node `(id, size)` and faults some of its pages in.
    fn map_node(&mut self, i: usize, (id, size): (u64, u64)) {
        let first = self.rng.below(size);
        let pages = 1 + self.rng.below(size - first);
        let vr_id = self.vmos.vr(id);
        let sp = &mut self.spaces[i];
        let at = BASE + sp.next_slot * SLOT * PAGE;
        sp.next_slot += 1;
        // (often as a run of small adjacent regions that a merge can join: the entries of one owner on one node are then many, and the walk's cursor can
        // stop between them)
        let piece = if self.rng.chance(45) {
            1 + self.rng.below(3)
        } else {
            pages
        };
        let mut off = 0;
        while off < pages {
            let n = piece.min(pages - off);
            if sp
                .a
                .map_region(
                    &mut self.vmos,
                    at + off * PAGE,
                    n,
                    vr_id,
                    first + off,
                    Perms::RW,
                )
                .is_err()
            {
                if off == 0 {
                    return;
                }
                break;
            }
            off += n;
        }
        for p in 0..pages {
            if self.rng.chance(70) {
                let acc = if self.rng.chance(30) {
                    Access::Write
                } else {
                    Access::Read
                };
                let _ = self.spaces[i].a.handle_fault(
                    &mut self.mm,
                    &mut self.vmos,
                    &mut self.jobs,
                    at + p * PAGE,
                    acc,
                );
            }
        }
    }

    /// One random operation on the families and the spaces.
    fn op(&mut self) {
        match self.rng.below(126) {
            0..=19 => self.new_space(None),
            20..=34 if !self.spaces.is_empty() => {
                let i = self.rng.below(self.spaces.len() as u64) as usize;
                let node = self.rng.below(self.nodes.len() as u64) as usize;
                self.map_more(i, node);
            }
            35..=54 if !self.spaces.is_empty() => {
                // a fault somewhere in a region of a space
                let i = self.rng.below(self.spaces.len() as u64) as usize;
                let rs = self.spaces[i].a.regions_info();
                if rs.is_empty() {
                    return;
                }
                let r = rs[self.rng.below(rs.len() as u64) as usize];
                let va = r.start + self.rng.below(r.pages) * PAGE;
                let acc = if self.rng.chance(40) {
                    Access::Write
                } else {
                    Access::Read
                };
                let _ = self.spaces[i].a.handle_fault(
                    &mut self.mm,
                    &mut self.vmos,
                    &mut self.jobs,
                    va,
                    acc,
                );
            }
            55..=64 if !self.spaces.is_empty() => {
                // an unmap of part of a region (a split when it is the middle) or of all of it
                let i = self.rng.below(self.spaces.len() as u64) as usize;
                let rs = self.spaces[i].a.regions_info();
                if rs.is_empty() {
                    return;
                }
                let r = rs[self.rng.below(rs.len() as u64) as usize];
                let lo = self.rng.below(r.pages);
                let n = 1 + self.rng.below(r.pages - lo);
                let _ = self.spaces[i].a.unmap_range(
                    &mut self.mm,
                    &mut self.vmos,
                    &mut self.jobs,
                    r.start + lo * PAGE,
                    n * PAGE,
                );
            }
            65..=71 if !self.spaces.is_empty() => {
                // a process ends
                let i = self.rng.below(self.spaces.len() as u64) as usize;
                let sp = self.spaces.swap_remove(i);
                sp.a.destroy(&mut self.mm, &mut self.vmos, &mut self.jobs);
            }
            72..=89 if self.nodes.len() < 12 => {
                // a child of a node, PRIVATE or SNAPSHOT
                let (src, size) = self.nodes[self.rng.below(self.nodes.len() as u64) as usize];
                let off = self.rng.below(size);
                let pages = 1 + self.rng.below(size - off);
                let mode = if self.rng.chance(50) {
                    ChildMode::Private
                } else {
                    ChildMode::Snapshot
                };
                if self.vmos.reserve_n(2).is_err() {
                    return;
                }
                let Ok(c) = self.vmos.child_prepare(
                    &mut self.jobs,
                    src,
                    off,
                    pages,
                    self.job,
                    mode,
                    self.vmos.host_uids(2),
                ) else {
                    return;
                };
                self.vmos
                    .child_attach(&mut self.jobs, c.id, src, off, pages, mode);
                self.nodes.push((c.id, pages));
            }
            90..=99 if self.nodes.len() > 1 => {
                // the test's reference on a child goes: it dies with its last mapping, and a hidden node left with one child merges into it
                let i = 1 + self.rng.below(self.nodes.len() as u64 - 1) as usize;
                let (id, _) = self.nodes.swap_remove(i);
                self.vmos.release(&mut self.mm, &mut self.jobs, id).unwrap();
            }
            100..=113 if !self.spaces.is_empty() => self.map_adjacent(),
            114..=125 => {
                // every space joins what it can (as the merges after a `process_map` or `process_protect` do)
                for sp in &mut self.spaces {
                    sp.a.merge_near(
                        &mut self.mm,
                        &mut self.vmos,
                        &mut self.jobs,
                        BASE,
                        BASE + sp.next_slot * SLOT * PAGE,
                    );
                }
            }
            _ => {}
        }
    }

    /// A region of a space grows by a neighbour: a new region of the same node right after (or before) an existing one, its pages the next (or the
    /// previous) pages of the node, then the space merges what it can (`merge_near`, as `process_map` and `process_protect` do). The merge keeps the
    /// lower key and grows it: the entries a walk's cursor has passed over can come to hold pages of ones it has not reached (ASF1 review).
    fn map_adjacent(&mut self) {
        let i = self.rng.below(self.spaces.len() as u64) as usize;
        let rs = self.spaces[i].a.regions_info();
        if rs.is_empty() {
            return;
        }
        let r = rs[self.rng.below(rs.len() as u64) as usize];
        let Some(&(_, size)) = self.nodes.iter().find(|(id, _)| *id == r.vmo.id) else {
            return;
        };
        let n = 1 + self.rng.below(4);
        let (at, first) = if self.rng.chance(50) {
            (r.start + r.pages * PAGE, r.vmo_page + r.pages)
        } else {
            let Some(first) = r.vmo_page.checked_sub(n) else {
                return;
            };
            (r.start - n * PAGE, first)
        };
        if first + n > size {
            return;
        }
        if self.spaces[i]
            .a
            .map_region(&mut self.vmos, at, n, r.vmo, first, Perms::RW)
            .is_err()
        {
            return;
        }
        let (lo, hi) = (
            r.start.saturating_sub(8 * PAGE),
            r.start + (r.pages + 8) * PAGE,
        );
        self.spaces[i]
            .a
            .merge_near(&mut self.mm, &mut self.vmos, &mut self.jobs, lo, hi);
    }

    /// The `(node, owner)` pairs whose window meets pages `first .. first + pages` of VMO `top` (the reference: every owner of every node).
    fn meeting(&self, top: u64, first: u64, pages: u64) -> BTreeSet<(u64, u64)> {
        let mut out = BTreeSet::new();
        let end = first + pages;
        for (d, base) in self.vmos.subtree_nodes(top) {
            if end <= base {
                continue;
            }
            let (lo, hi) = (first.saturating_sub(base), end - base);
            for ((o, _), m) in self.vmos.mappings(d) {
                if m.vmo_page() < hi && lo < m.vmo_page() + m.pages() {
                    out.insert((d, o));
                }
            }
        }
        out
    }

    /// A translation, in any space, of a frame in `taken`.
    fn stale(&self, taken: &HashSet<Pfn>) -> Option<String> {
        for sp in &self.spaces {
            for r in sp.a.regions_info() {
                for p in 0..r.pages {
                    let va = r.start + p * PAGE;
                    if let Some(t) = sp.a.table().translate(&self.mm, va) {
                        if taken.contains(&t.pfn) {
                            return Some(format!(
                                "owner {} still maps a taken frame at {va:#x} (VMO {:#x} page {})",
                                sp.owner,
                                r.vmo.id,
                                r.vmo_page + p
                            ));
                        }
                    }
                }
            }
        }
        None
    }

    /// A walk over pages `first .. first + pages` of `top`, begun now.
    fn walk(&self, top: u64, first: u64, pages: u64, _walker: Walker) -> MapperWalk {
        budgeted(MapperWalk::new(&self.vmos, top, first, pages))
    }

    /// The hidden nodes of the family (a SNAPSHOT's): found above the nodes the test holds.
    fn hidden(&self) -> Vec<u64> {
        let mut out = BTreeSet::new();
        for &(id, _) in &self.nodes {
            let mut cur = id;
            while let Some(p) = self.vmos.parent_of(cur) {
                if self.vmos.is_hidden(p) {
                    out.insert(p);
                }
                cur = p;
            }
        }
        out.into_iter().collect()
    }

    /// A swap-out's walk (T324), rooted at a hidden node when there is one (a hidden node's pages are the anonymous pages the sweep picks most in a
    /// forked family), else at a node of the test: one page goes in transit (`swap_begin`), the walk takes it out of every space that maps it, a step
    /// at a time with random operations between. If the page is still in transit at the end (no fault touched it, which ends the transit and gives the
    /// write-out up), no space translates its frame; every `(node, owner)` that met the page throughout was visited.
    fn swap_out(&mut self, walker: Walker) -> Result<(), String> {
        let hidden = self.hidden();
        let top = if !hidden.is_empty() && self.rng.chance(80) {
            hidden[self.rng.below(hidden.len() as u64) as usize]
        } else {
            self.nodes[self.rng.below(self.nodes.len() as u64) as usize].0
        };
        let start = self.rng.below(ROOT_PAGES);
        let Some((page, pfn)) = (0..ROOT_PAGES)
            .map(|i| (start + i) % ROOT_PAGES)
            .find_map(|p| self.vmos.swap_begin(top, p, &|_| false).map(|f| (p, f)))
        else {
            return Ok(());
        };
        let mut walk = self.walk(top, page, 1, walker);
        let mut want = self.meeting(top, page, 1);
        let mut visited = BTreeSet::new();
        loop {
            for _ in 0..self.rng.below(3) {
                self.op();
                self.audit()?;
                let now = self.meeting(top, page, 1);
                want.retain(|p| now.contains(p));
            }
            let v = match walker {
                Walker::StopAtFirst if !visited.is_empty() => None,
                _ => match step(&mut walk, &self.vmos) {
                    WalkStep::Visit(v) => Some(Step::of(v)),
                    // (the section ends: the loop's next round runs operations, as the kernel's switch point lets others run)
                    WalkStep::NotYet => continue,
                    WalkStep::Done => None,
                },
            };
            let Some(v) = v else { break };
            visited.insert((v.node, v.owner));
            self.apply(&v);
            self.audit()?;
        }
        let mut result = Ok(());
        if self.vmos.swap_transit_frame(top, page) == Some(pfn) {
            if !visited.is_empty() {
                LIVE_SWAPS.with(|c| c.set(c.get() + 1));
            }
            if let Some(e) = self.stale(&HashSet::from([pfn])) {
                result = Err(format!("swap-out of {top:#x} page {page}: {e}"));
            }
        }
        if let Some(p) = want.iter().find(|p| !visited.contains(p)) {
            result = Err(format!(
                "swap-out: (node {:#x}, owner {}) met the page and was not visited",
                p.0, p.1
            ));
        }
        self.vmos.swap_cancel(top, page, pfn);
        result
    }

    /// Reclaim aging's walk (T321) over a random mask of pages of a node (the root, a node of the test or a hidden one), with the apply the kernel's
    /// (`Visit::age_window`, then `age_vmo_pages`, the answer shifted back). No operation runs between the steps (a fault between them sets the flag
    /// again, which is a use, not a miss), so the reference is exact: the pages answered used are those some translation showed accessed at the start,
    /// and no translation of a page of the mask keeps its flag.
    fn age(&mut self, walker: Walker) -> Result<(), String> {
        let hidden = self.hidden();
        let top = if !hidden.is_empty() && self.rng.chance(40) {
            hidden[self.rng.below(hidden.len() as u64) as usize]
        } else {
            self.nodes[self.rng.below(self.nodes.len() as u64) as usize].0
        };
        // (the leaf the mask is over starts at a random page, so a node can start below, at or above it: the three cases of `age_window`)
        let leaf = self.rng.below(ROOT_PAGES);
        let mask = self.rng.next() & ((1u64 << (ROOT_PAGES - leaf)) - 1);
        if mask == 0 {
            return Ok(());
        }
        let mut bases = std::collections::HashMap::new();
        for (d, b) in self.vmos.subtree_nodes(top) {
            bases.insert(d, b);
        }
        // (the reference: every translation of a page of the mask, and whether it shows the flag)
        let mut expect = 0u64;
        let mut flagged = Vec::new();
        for (i, sp) in self.spaces.iter().enumerate() {
            for r in sp.a.regions_info() {
                let Some(&b) = bases.get(&r.vmo.id) else {
                    continue;
                };
                for p in 0..r.pages {
                    let page = r.vmo_page + p + b;
                    let Some(bit) = page.checked_sub(leaf).filter(|&i| i < 64) else {
                        continue;
                    };
                    if mask >> bit & 1 == 0 {
                        continue;
                    }
                    let va = r.start + p * PAGE;
                    if let Some(t) = sp.a.table().translate(&self.mm, va) {
                        if t.accessed {
                            expect |= 1 << bit;
                            flagged.push((i, va));
                        }
                    }
                }
            }
        }
        let lo = u64::from(mask.trailing_zeros());
        let hi = 64 - u64::from(mask.leading_zeros());
        let mut walk = self.walk(top, leaf + lo, hi - lo, walker);
        let want = self.meeting(top, leaf + lo, hi - lo);
        let (mut used, mut visited) = (0u64, BTreeSet::new());
        loop {
            let v = match walker {
                Walker::StopAtFirst if !visited.is_empty() => None,
                _ => match step(&mut walk, &self.vmos) {
                    WalkStep::Visit(v) => Some(v),
                    WalkStep::NotYet => continue,
                    WalkStep::Done => None,
                },
            };
            let Some(v) = v else { break };
            visited.insert((v.node.id, v.owner));
            if let Some((first, m, up)) = v.age_window(leaf, mask) {
                if let Some(sp) = self.spaces.iter_mut().find(|s| s.owner == v.owner) {
                    used |= sp.a.age_vmo_pages(&mut self.mm, v.node, first, m) << up;
                }
            }
            self.audit()?;
        }
        if used != expect {
            return Err(format!(
                "aging {top:#x} mask {mask:#x}: used {used:#x}, the translations showed {expect:#x}"
            ));
        }
        for (i, va) in flagged {
            let t = self.spaces[i].a.table().translate(&self.mm, va);
            if t.is_some_and(|t| t.accessed) {
                return Err(format!(
                    "aging {top:#x}: owner {} still shows the flag at {va:#x}",
                    self.spaces[i].owner
                ));
            }
        }
        if let Some(p) = want.iter().find(|p| !visited.contains(p)) {
            return Err(format!(
                "aging: (node {:#x}, owner {}) met the pages and was not visited",
                p.0, p.1
            ));
        }
        Ok(())
    }

    /// The decommit's part B apply: owner `v.owner` clears its translations of the walk's pages of node `v.node` (`v.span` of them).
    fn apply(&mut self, v: &Step) {
        let (first, count) = v.span;
        if let Some(sp) = self.spaces.iter_mut().find(|s| s.owner == v.owner) {
            sp.a.unmap_vmo_pages(&mut self.mm, self.vmos.vr(v.node), first, count);
        }
    }

    /// One decommit of a random range of node `(top, size)` (the root, or a node in the middle of the family), walked by `walker` with random
    /// operations between its steps. `Err` says what the checks caught.
    fn decommit(&mut self, (top, size): (u64, u64), walker: Walker) -> Result<(), String> {
        let first = self.rng.below(size);
        let end = first + 1 + self.rng.below(size - first);
        match self.vmos.range_begin(&mut self.jobs, top, first, end, None) {
            Ok(true) => {}
            // (a read-only child, or one that is busy: not one to decommit)
            Ok(false) | Err(_) => return Ok(()),
        }
        let mut result = Ok(());
        loop {
            let mut frames = [0 as Pfn; kcore::aspace::RANGE_STEP];
            // the change, and the walk begun in its hold (or, for the negative control, before it with a mapping in between)
            let early = (walker == Walker::BoundBefore)
                .then(|| budgeted(MapperWalk::new(&self.vmos, top, first, end - first)));
            self.new_space(Some((top, size)));
            let st = self
                .vmos
                .range_step(&mut self.jobs, top, &mut frames, &|_, _| false)
                .map_err(|e| format!("range_step: {e:?}"))?;
            let (lo, hi) = (st.lo, st.next);
            let mut walk = match early {
                Some(w) => w,
                None => self.walk(top, lo, hi - lo, walker),
            };
            let taken: HashSet<Pfn> = frames[..st.n].iter().copied().collect();
            // (a pair that stops meeting the pages leaves the reference: a mapping made again later is a new one)
            let mut want = self.meeting(top, lo, hi - lo);
            let mut visited = BTreeSet::new();
            let mut om_cursor = 0u64;
            let bound = walk.bound();
            loop {
                for _ in 0..self.rng.below(3) {
                    self.op();
                    self.audit()?;
                    let now = self.meeting(top, lo, hi - lo);
                    want.retain(|p| now.contains(p));
                }
                let v = match walker {
                    Walker::OwnerMajor => {
                        owner_major_next(&self.vmos, top, (lo, hi - lo), &mut om_cursor, bound)
                    }
                    Walker::StopAtFirst if !visited.is_empty() => None,
                    _ => match step(&mut walk, &self.vmos) {
                        WalkStep::Visit(v) => Some(Step::of(v)),
                        WalkStep::NotYet => continue,
                        WalkStep::Done => None,
                    },
                };
                let Some(v) = v else { break };
                visited.insert((v.node, v.owner));
                self.apply(&v);
                self.audit()?;
            }
            if result.is_ok() {
                if let Some(e) = self.stale(&taken) {
                    result = Err(format!("stale translation after the walk: {e}"));
                } else {
                    if let Some(p) = want.iter().find(|p| !visited.contains(p)) {
                        result = Err(format!(
                            "(node {:#x}, owner {}) met the pages and was not visited",
                            p.0, p.1
                        ));
                    }
                }
            }
            // C: the frames go back (in the negative controls a stale mapping still holds its own reference)
            self.vmos.range_free(&mut self.mm, &frames[..st.n]);
            if st.done || st.err.is_some() {
                break;
            }
        }
        self.vmos.range_end(&mut self.mm, &mut self.jobs, top, true);
        self.audit()?;
        result
    }
}

thread_local! {
    /// Swap-outs whose page was still in transit at the end of a walk that visited someone: the runs where the stale check had something to catch.
    /// Per thread, so each test (a thread of its own) counts its own.
    static LIVE_SWAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// The step budget the walks of this test thread run with (0: the kernel's `WALK_BUDGET`), and whether they ignore it (a negative control).
    static BUDGET: std::cell::Cell<(u64, bool)> = const { std::cell::Cell::new((0, false)) };
    /// The steps that answered `NotYet` on this thread.
    static NOT_YET: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The walks of this test thread go by the scan of the family's slots from their first step (VID4: what a walk does after two restarts from the VMO).
    static SCANNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `w` with the budget this test thread asked for.
fn budgeted(w: MapperWalk) -> MapperWalk {
    let w = if SCANNING.with(|s| s.get()) {
        w.scanning()
    } else {
        w
    };
    match BUDGET.with(|b| b.get()) {
        (0, _) => w,
        (n, false) => w.with_budget(n),
        (n, true) => w.with_budget(n).ignoring_budget(),
    }
}

/// One step of `walk`, counting the `NotYet`s, and **checking KW1**: the step looked at no more than its budget and the slack of the unit it was in
/// the middle of (`MapperWalk::work`, counted by the walker itself).
fn step(walk: &mut MapperWalk, vmos: &Vmos) -> WalkStep {
    let before = walk.work();
    let r = walk.next(vmos);
    let asked = BUDGET.with(|b| b.get()).0;
    let limit = if asked == 0 { WALK_BUDGET } else { asked } + STEP_SLACK;
    // (the scan of the slots adds the one node's climb it is in, up to the family's nodes, in one hold: B2 of the VID4 re-review)
    let limit = if SCANNING.with(|s| s.get()) {
        limit + vmos.count() as u64 + 1
    } else {
        limit
    };
    let did = walk.work() - before;
    assert!(
        did <= limit,
        "one step looked at {did} units, more than its budget allows ({limit})"
    );
    if r == WalkStep::NotYet {
        NOT_YET.with(|c| c.set(c.get() + 1));
    }
    r
}

/// One visit, as the apply takes it: the owner, the node and the walk's pages as pages of the node.
struct Step {
    owner: u64,
    node: u64,
    span: (u64, u64),
}

impl Step {
    fn of(v: Visit) -> Step {
        Step {
            owner: v.owner,
            node: v.node.id,
            span: v.span(),
        }
    }
}

/// The owner-major walk this replaced, with its fault: the next owner above `cursor` (up to `bound`) that maps any node below the VMO, visited in the
/// first node (in `Vmos::subtree_nodes`'s order) it maps, and never in a second.
fn owner_major_next(
    vmos: &Vmos,
    root: u64,
    (first, pages): (u64, u64),
    cursor: &mut u64,
    bound: u64,
) -> Option<Step> {
    let end = first + pages;
    let mut best: Option<Step> = None;
    for (d, base) in vmos.subtree_nodes(root) {
        if end <= base {
            continue;
        }
        let (lo, hi) = (first.saturating_sub(base), end - base);
        for ((o, _), m) in vmos.mappings(d) {
            let meets = m.vmo_page() < hi && lo < m.vmo_page() + m.pages();
            if o > *cursor && o <= bound && meets && best.as_ref().is_none_or(|b| o < b.owner) {
                best = Some(Step {
                    owner: o,
                    node: d,
                    span: (lo, hi - lo),
                });
            }
        }
    }
    let b = best?;
    *cursor = b.owner;
    Some(b)
}

/// Space 0 maps the whole root and writes every page of it: a read through a child then maps the root's own frame.
fn commit_root(w: &mut W) {
    // (a pager's root: its pages are supplied from a source of the pager's own, so that the faults below find them)
    if w.vmos.is_pager(w.root) {
        w.vmos.reserve_one().unwrap();
        let src = w
            .vmos
            .create_in(&mut w.jobs, ROOT_PAGES, w.job, w.vmos.host_uids(1))
            .unwrap();
        w.vmos
            .write(
                &mut w.mm,
                &mut w.jobs,
                src.id,
                0,
                &vec![0x5a; (ROOT_PAGES * PAGE) as usize],
            )
            .unwrap();
        let r = w
            .vmos
            .supply(&mut w.mm, &mut w.jobs, w.root, 0, ROOT_PAGES, src.id, 0);
        assert_eq!(r, Ok(ROOT_PAGES));
        let _ = w.vmos.release(&mut w.mm, &mut w.jobs, src.id);
    }
    let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    a.set_owner_fresh(w.next_owner);
    let vr_root = w.vmos.vr(w.root);
    a.map_region(&mut w.vmos, BASE, ROOT_PAGES, vr_root, 0, Perms::RW)
        .unwrap();
    for p in 0..ROOT_PAGES {
        a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + p * PAGE,
            Access::Write,
        )
        .unwrap();
    }
    w.spaces.push(Space {
        owner: w.next_owner,
        a,
        next_slot: 1,
    });
    w.next_owner += 1;
}

fn run(seed: u64, walker: Walker) -> Result<(), String> {
    run_in(seed, walker, false)
}

/// `run` over a family whose root is a pager's VMO when `pager` (STR23): the walks of a reclaim, a cut, a swap-out of a hidden node and aging, from the file down through copies and the hidden
/// nodes of SNAPSHOTs of them.
fn run_in(seed: u64, walker: Walker, pager: bool) -> Result<(), String> {
    let mut w = W::with_root(seed, pager);
    commit_root(&mut w);
    for _ in 0..30 {
        w.op();
        w.audit()?;
    }
    for _ in 0..3 {
        // (the walked VMO: the root, or a node of the family, PRIVATE or SNAPSHOT child, at any depth)
        let top = if w.rng.chance(50) {
            w.nodes[0]
        } else {
            w.nodes[w.rng.below(w.nodes.len() as u64) as usize]
        };
        // (the pages a decommit took read as zeros: write them, through a space of the walked VMO, so that it has frames of its own to take)
        w.new_space(Some(top));
        let i = w.spaces.len() - 1;
        for r in w.spaces[i].a.regions_info() {
            for p in 0..r.pages {
                let _ = w.spaces[i].a.handle_fault(
                    &mut w.mm,
                    &mut w.vmos,
                    &mut w.jobs,
                    r.start + p * PAGE,
                    Access::Write,
                );
            }
        }
        w.decommit(top, walker)
            .map_err(|e| format!("seed {seed}, {walker:?}: {e}"))?;
        if matches!(walker, Walker::Real | Walker::StopAtFirst) {
            w.swap_out(walker)
                .map_err(|e| format!("seed {seed}, {walker:?}: {e}"))?;
            w.age(walker)
                .map_err(|e| format!("seed {seed}, {walker:?}: {e}"))?;
        }
        for _ in 0..10 {
            w.op();
            w.audit()?;
        }
    }
    Ok(())
}

#[test]
fn the_walker_visits_every_owner_of_every_node_and_leaves_nothing_stale() {
    let before = LIVE_SWAPS.with(|c| c.get());
    for seed in 0..SEEDS {
        if let Err(e) = run(seed, Walker::Real) {
            panic!("{e}");
        }
    }
    // (the swap-out's stale check is live in enough runs: its page still in transit after a walk that visited someone)
    let live = LIVE_SWAPS.with(|c| c.get()) - before;
    eprintln!("swap-outs with a live stale check: {live} in {SEEDS} seeds");
    assert!(
        live >= SEEDS as usize / 4,
        "only {live} swap-outs ended in transit after a visit"
    );
}

/// STR23: the same walks over a family whose root is a pager's VMO. A hidden node (a SNAPSHOT of a copy of the file) has no mapping and may shadow a page of the file; the walk from the
/// file (a reclaim's, a cut's, a decommit's) passes through it to the mappings of its children, and a swap-out of a page of the node itself walks the same.
#[test]
fn the_walker_visits_every_owner_of_every_node_under_a_pager_and_leaves_nothing_stale() {
    let before = LIVE_SWAPS.with(|c| c.get());
    for seed in 0..SEEDS {
        if let Err(e) = run_in(seed, Walker::Real, true) {
            panic!("{e}");
        }
    }
    let live = LIVE_SWAPS.with(|c| c.get()) - before;
    eprintln!("under a pager: swap-outs with a live stale check: {live} in {SEEDS} seeds");
    assert!(
        live >= SEEDS as usize / 8,
        "only {live} swap-outs ended in transit after a visit"
    );
}

/// The pager-rooted model reaches what it is for: hidden nodes under the pager's VMO (a SNAPSHOT of a copy of it), with mappers below them, in a tenth of the seeds at least; and the
/// control that stops at the first owner is caught there too.
#[test]
fn the_pager_rooted_model_reaches_hidden_nodes_under_the_pager() {
    let (mut hidden, mut mapped) = (0, 0);
    for seed in 0..SEEDS {
        let mut w = W::with_root(seed, true);
        commit_root(&mut w);
        for _ in 0..60 {
            w.op();
        }
        let h = w.hidden();
        hidden += usize::from(!h.is_empty());
        mapped += usize::from(h.iter().any(|&t| !w.meeting(t, 0, ROOT_PAGES).is_empty()));
        for &t in &h {
            assert!(
                w.vmos.pager_in_chain(t),
                "a hidden node under a pager has its bit"
            );
        }
    }
    eprintln!("under a pager: hidden nodes in {hidden} of {SEEDS} seeds, with mappers in {mapped}");
    assert!(hidden >= SEEDS as usize / 4 && mapped >= SEEDS as usize / 10);
    let n = (0..SEEDS)
        .filter(|&s| run_in(s, Walker::StopAtFirst, true).is_err())
        .count();
    eprintln!("under a pager: StopAtFirst caught on {n} of {SEEDS} seeds");
    assert!(
        n >= SEEDS as usize / 10,
        "the control went unnoticed under a pager"
    );
}

/// How often the swap-out and aging walks ran, and from a hidden node (the model must reach them: a generator that never did would pass vacuously).
#[test]
fn the_model_reaches_hidden_roots_swap_outs_and_aging() {
    let (mut hidden, mut swaps, mut ages) = (0, 0, 0);
    for seed in 0..SEEDS {
        let mut w = W::new(seed);
        commit_root(&mut w);
        for _ in 0..40 {
            w.op();
        }
        let h = w.hidden();
        hidden += usize::from(!h.is_empty());
        if let Some(&top) = h.first() {
            swaps += usize::from((0..ROOT_PAGES).any(|p| {
                w.vmos.swap_begin(top, p, &|_| false).is_some_and(|f| {
                    w.vmos.swap_cancel(top, p, f);
                    !w.meeting(top, p, 1).is_empty()
                })
            }));
            ages += usize::from(!w.meeting(top, 0, ROOT_PAGES).is_empty());
        }
    }
    eprintln!(
        "hidden {hidden}, swap-outs with mappers {swaps}, aging with mappers {ages} of {SEEDS}"
    );
    assert!(
        hidden >= SEEDS as usize / 4 && swaps >= SEEDS as usize / 10 && ages >= SEEDS as usize / 10
    );
}

/// How many seeds catch `walker`; a control must be caught by at least a tenth of them, or the generator has gone weak.
fn caught(walker: Walker) -> usize {
    let n = (0..SEEDS).filter(|&s| run(s, walker).is_err()).count();
    eprintln!("{walker:?} caught on {n} of {SEEDS} seeds");
    n
}

#[test]
fn negative_control_the_bound_read_before_the_change_is_caught() {
    assert!(
        caught(Walker::BoundBefore) >= SEEDS as usize / 10,
        "a walk whose bound was read before the change went unnoticed"
    );
}

#[test]
fn negative_control_a_walk_that_stops_at_the_first_owner_is_caught() {
    assert!(
        caught(Walker::StopAtFirst) >= SEEDS as usize / 10,
        "a walk that stopped at its first owner went unnoticed"
    );
}

#[test]
fn negative_control_an_owner_major_walk_that_skips_a_second_node_is_caught() {
    assert!(
        caught(Walker::OwnerMajor) >= SEEDS as usize / 10,
        "an owner-major walk that skips an owner's second node went unnoticed"
    );
}

/// A PRIVATE parent with `k` children, each mapped (and read through) by a space of its own, and one more space mapping the parent: the walk over the
/// parent's pages. Returns the visits and the walker's work.
fn private_fan(k: u64) -> (usize, u64) {
    let mut w = W::new(1);
    commit_root(&mut w);
    for _ in 0..k {
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                w.root,
                0,
                ROOT_PAGES,
                w.job,
                ChildMode::Private,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos
            .child_attach(&mut w.jobs, c.id, w.root, 0, ROOT_PAGES, ChildMode::Private);
        let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
        a.set_owner_fresh(w.next_owner);
        w.next_owner += 1;
        a.map_region(&mut w.vmos, BASE, ROOT_PAGES, c, 0, Perms::R)
            .unwrap();
        a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Read)
            .unwrap();
        w.spaces.push(Space {
            owner: w.next_owner - 1,
            a,
            next_slot: 1,
        });
    }
    let mut walk = MapperWalk::new(&w.vmos, w.root, 0, ROOT_PAGES);
    let mut visits = 0;
    while let Some(v) = walk.next_visit(&w.vmos) {
        visits += 1;
        w.apply(&Step::of(v));
    }
    w.audit().unwrap();
    (visits, walk.work())
}

#[test]
fn a_private_parent_with_many_mapped_children_is_walked_in_o_mappings() {
    let (v1, w1) = private_fan(100);
    let (v4, w4) = private_fan(400);
    assert_eq!(v1, 101, "every child's mapper and the parent's");
    assert_eq!(v4, 401);
    // (linear: a few looks per node and per mapping; the owner-major walk looked at every child for each owner, 100 x 100 and 400 x 400)
    assert!(w1 <= 6 * 101, "work {w1} for 101 mappings");
    assert!(w4 <= 6 * 401, "work {w4} for 401 mappings");
    assert!(
        w4 < 5 * w1,
        "work grows faster than the mappings: {w1} then {w4}"
    );
}

/// A walk below a small node of a large family costs the node's subtree, not the family (the subtree cursor): a PRIVATE child with one
/// mapped grandchild, beside `k` mapped siblings.
fn small_in_large(k: u64) -> (usize, u64) {
    let mut w = W::new(2);
    commit_root(&mut w);
    let child = |w: &mut W, src: u64| {
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                src,
                0,
                ROOT_PAGES,
                w.job,
                ChildMode::Private,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos
            .child_attach(&mut w.jobs, c.id, src, 0, ROOT_PAGES, ChildMode::Private);
        w.new_space(Some((c.id, ROOT_PAGES)));
        c
    };
    let root = w.root;
    let mid = child(&mut w, root);
    child(&mut w, mid.id);
    for _ in 0..k {
        child(&mut w, root);
    }
    let mut walk = MapperWalk::new(&w.vmos, mid.id, 0, ROOT_PAGES);
    let mut visits = 0;
    while walk.next_visit(&w.vmos).is_some() {
        visits += 1;
    }
    (visits, walk.work())
}

#[test]
fn a_walk_below_a_small_node_of_a_large_family_costs_its_subtree() {
    let (v1, w1) = small_in_large(10);
    let (v2, w2) = small_in_large(400);
    assert!(v1 >= 1 && v1 == v2, "the same mappers: {v1} and {v2}");
    assert_eq!(
        w1, w2,
        "the work does not grow with the family: {w1} then {w2}"
    );
}

/// The bug this model found (T324's fault-around, fixed here): a fault in a PRIVATE child mapped its neighbour, a page the child inherits from a parent
/// whose page was in transit to swap, without ending the transit, against PIN4 (a fault-around never maps a page in transit) and the premise of
/// `swap_commit` (a mapping since the unmap would have ended the transit). The commit itself refuses a frame a mapping holds (`out_done` wants one
/// reference), so no frame was freed under the mapping; the write-out wrote a page that was mapped again. A fault-around leaves such a page unmapped
/// (`Vmos::neighbour_frame` asks the node that holds the frame), and the transit goes on.
#[test]
fn a_fault_around_does_not_map_an_inherited_page_in_transit() {
    let mut w = W::new(3);
    commit_root(&mut w);
    w.vmos.reserve_n(2).unwrap();
    let c = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            w.root,
            0,
            ROOT_PAGES,
            w.job,
            ChildMode::Private,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, c.id, w.root, 0, ROOT_PAGES, ChildMode::Private);
    let pfn = w
        .vmos
        .swap_begin(w.root, 1, &|_| false)
        .expect("a clean page");
    let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    a.set_owner_fresh(w.next_owner);
    a.map_region(&mut w.vmos, BASE, ROOT_PAGES, c, 0, Perms::R)
        .unwrap();
    a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Read)
        .unwrap();
    assert!(
        a.table().translate(&w.mm, BASE + 2 * PAGE).is_some(),
        "the fault-around maps the neighbours that are not in transit"
    );
    assert_ne!(
        a.table().translate(&w.mm, BASE + PAGE).map(|t| t.pfn),
        Some(pfn),
        "the inherited page in transit was mapped by the fault-around"
    );
    assert_eq!(w.vmos.swap_transit_frame(w.root, 1), Some(pfn));
}

/// `Visit::age_window`'s three cases, and the one past the leaf: a node that starts below the leaf, at it, above it, and 64 pages or more above it.
#[test]
fn the_aging_window_of_a_node_below_at_and_above_the_leaf() {
    let mut w = W::new(4);
    commit_root(&mut w);
    let node_at = |w: &mut W, off: u64| {
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                w.root,
                off,
                ROOT_PAGES - off,
                w.job,
                ChildMode::Private,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos.child_attach(
            &mut w.jobs,
            c.id,
            w.root,
            off,
            ROOT_PAGES - off,
            ChildMode::Private,
        );
        // (a space that maps the whole child)
        let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
        a.set_owner_fresh(w.next_owner);
        a.map_region(&mut w.vmos, BASE, ROOT_PAGES - off, c, 0, Perms::R)
            .unwrap();
        w.spaces.push(Space {
            owner: w.next_owner,
            a,
            next_slot: 1,
        });
        w.next_owner += 1;
        c
    };
    let below = node_at(&mut w, 3);
    let at = node_at(&mut w, 8);
    let above = node_at(&mut w, 11);
    let mut walk = MapperWalk::new(&w.vmos, w.root, 8, 10);
    let mut seen = 0;
    while let Some(v) = walk.next_visit(&w.vmos) {
        let got = v.age_window(8, 0b1011);
        if v.node == below {
            assert_eq!(
                got,
                Some((5, 0b1011, 0)),
                "leaf page 8 is page 5 of a node at 3"
            );
            seen |= 1;
        } else if v.node == at {
            assert_eq!(got, Some((0, 0b1011, 0)));
            seen |= 2;
        } else if v.node == above {
            assert_eq!(
                got,
                Some((0, 0b1, 3)),
                "a node at 11 starts at the leaf's bit 3"
            );
            seen |= 4;
        }
    }
    assert_eq!(seen, 7, "the walk visits the three children");
    // (and past the leaf's 64 pages, which a node of this model never is)
    assert_eq!(kcore::mapwalk::age_window(64, 0, u64::MAX), None);
    assert_eq!(
        kcore::mapwalk::age_window(63, 0, u64::MAX),
        Some((0, 1, 63))
    );
    assert_eq!(kcore::mapwalk::age_window(70, 70, 5), Some((0, 5, 0)));
}

// ---- T335 slice C (ASC3): the SNAPSHOT walk and its fence (check 2, the SNAPSHOT part) ----
//
// A SNAPSHOT moves the source's pages to a hidden node it shares with the child, in one hold of the family's lock; the write permission then leaves the
// source's mappings **one space at a time** (`MapperWalk::own`, the apply `write_protect_vmo_range`), with random operations between the steps: stores
// through any mapping, faults, new spaces and mappings, unmaps, process ends, other children, and the copy log's sync (`common::sync_every_copy` over every
// space, the reference sync), which runs at random moments and always before a space that logged a copy stores again (COW1: before the logger runs on).
// A store goes through a writable translation as a user store does, or write-faults first; a fault the fence refuses (`FaultError::Fenced`) stores
// nothing (the instruction is tried again later). When the walk ends, and after one more store through the source:
//
// * every mapper of the source agrees with the source: every translation of a source page shows the last value stored to that page through any
//   mapping of the source;
// * the child agrees with the snapshot: each of its pages shows the last value stored to the source's page before the call ended, and a store to the
//   source after it is not seen in the child.
//
// **Negative control** (`snapshot_unfenced_is_caught`): the same walk with the fence left out (`snapshot_fence` not called) must be caught: a space
// already visited copies the page on a write fault while a space not yet visited stores into the frame the child now shares through its old writable
// translation, and two mappers of the source disagree.

/// The pages of the source a store goes to (few, so that two spaces meet on one).
const HOT: u64 = 2;

impl W {
    /// The copy log's sync over every space at once (the reference: what the kernel does today at the end of every fault and call).
    fn sync(&mut self) {
        let W {
            spaces, mm, vmos, ..
        } = self;
        common::sync_every_copy(spaces.iter_mut().map(|s| &mut s.a), mm, vmos);
    }

    /// A user store of `val` to the first word of the page at `va` in space `i`: through a writable translation, or after a write fault. `false`: nothing
    /// was stored (the fault was refused, `Fenced` among others: the instruction would be tried again).
    fn store(&mut self, i: usize, va: u64, val: u64) -> bool {
        self.store_word(i, va, 0, val)
    }

    /// `store` to word `word` of the page.
    fn store_word(&mut self, i: usize, va: u64, word: u64, val: u64) -> bool {
        let writable = |w: &W| {
            w.spaces[i]
                .a
                .table()
                .translate(&w.mm, va)
                .filter(|t| t.perms.write)
                .map(|t| t.pfn)
        };
        let pfn = match writable(self) {
            Some(p) => p,
            None => {
                if self.spaces[i]
                    .a
                    .handle_fault(
                        &mut self.mm,
                        &mut self.vmos,
                        &mut self.jobs,
                        va,
                        Access::Write,
                    )
                    .is_err()
                {
                    return false;
                }
                match writable(self) {
                    Some(p) => p,
                    None => return false,
                }
            }
        };
        kcore::pagetable::PhysMem::write_u64(&mut self.mm.mem, (pfn << 12) + 8 * word, val);
        true
    }

    /// What the translation of `va` in space `i` shows (the first word of its frame), `None` when there is none.
    fn shown(&self, i: usize, va: u64) -> Option<u64> {
        let t = self.spaces[i].a.table().translate(&self.mm, va)?;
        Some(kcore::pagetable::PhysMem::read_u64(
            &self.mm.mem,
            t.pfn << 12,
        ))
    }

    /// The spaces and addresses that map page `p` of VMO `vmo`.
    fn mappers_of(&self, vmo: u64, p: u64) -> Vec<(usize, u64)> {
        let mut out = Vec::new();
        for (i, sp) in self.spaces.iter().enumerate() {
            for r in sp.a.regions_info() {
                if r.vmo == self.vmos.vr(vmo) && r.vmo_page <= p && p < r.vmo_page + r.pages {
                    out.push((i, r.start + (p - r.vmo_page) * PAGE));
                }
            }
        }
        out
    }

    /// A store by a random mapper of page `p` of `vmo`, as its thread would make it: a space that logged a copy has it synced before it stores again.
    /// The value stored, if one was.
    fn store_through(
        &mut self,
        vmo: u64,
        p: u64,
        owing: &mut BTreeSet<u64>,
        val: u64,
    ) -> Option<u64> {
        let m = self.mappers_of(vmo, p);
        if m.is_empty() {
            return None;
        }
        let (i, va) = m[self.rng.below(m.len() as u64) as usize];
        let owner = self.spaces[i].owner;
        if owing.contains(&owner) {
            self.sync();
            owing.clear();
        }
        let logged = self.vmos.copy_log_len();
        if !self.store(i, va, val) {
            return None;
        }
        if self.vmos.copy_log_len() != logged {
            owing.insert(owner);
        }
        Some(val)
    }

    /// What the child shows at its page `q` (its first word): read through a space of its own (a read fault maps the frame the family gives it).
    fn child_shows(&mut self, child: u64, q: u64) -> Option<u64> {
        self.child_shows_word(child, q, 0)
    }

    /// `child_shows`, word `word` of the page.
    fn child_shows_word(&mut self, child: u64, q: u64, word: u64) -> Option<u64> {
        let mut a = AddressSpace::new(PageTable::new(&mut self.mm).unwrap());
        a.set_owner_fresh(self.next_owner);
        self.next_owner += 1;
        let vr_child = self.vmos.vr(child);
        a.map_region(&mut self.vmos, BASE, 1, vr_child, q, Perms::R)
            .ok()?;
        let r = a
            .handle_fault(
                &mut self.mm,
                &mut self.vmos,
                &mut self.jobs,
                BASE,
                Access::Read,
            )
            .ok()
            .and_then(|()| a.table().translate(&self.mm, BASE))
            .map(|t| kcore::pagetable::PhysMem::read_u64(&self.mm.mem, (t.pfn << 12) + 8 * word));
        a.destroy(&mut self.mm, &mut self.vmos, &mut self.jobs);
        r
    }

    /// Three spaces that map the whole of node `(id, size)` writable; every page of it stored to through each, so that each holds a writable
    /// translation of every page (the frames the SNAPSHOT will move). The values stored last.
    fn writers_of(&mut self, (id, size): (u64, u64)) -> Vec<u64> {
        let mut idx = Vec::new();
        for _ in 0..3 {
            let mut a = AddressSpace::new(PageTable::new(&mut self.mm).unwrap());
            a.set_owner_fresh(self.next_owner);
            let vr_id = self.vmos.vr(id);
            if a.map_region(&mut self.vmos, BASE, size, vr_id, 0, Perms::RW)
                .is_err()
            {
                a.destroy(&mut self.mm, &mut self.vmos, &mut self.jobs);
                continue;
            }
            self.spaces.push(Space {
                owner: self.next_owner,
                a,
                next_slot: 1,
            });
            self.next_owner += 1;
            idx.push(self.spaces.len() - 1);
        }
        let mut last = vec![0u64; size as usize];
        for p in 0..size {
            for &i in &idx {
                let val = 0x1000 * (p + 1) + i as u64;
                if self.store(i, BASE + p * PAGE, val) {
                    last[p as usize] = val;
                }
                self.sync();
            }
        }
        last
    }

    /// A SNAPSHOT of a node of the family, its walk run a step at a time with random operations between the steps, fenced or (the negative control)
    /// not. `Err` says what the checks caught.
    fn snapshot(&mut self, fenced: bool) -> Result<(), String> {
        let (src, size) = if self.rng.chance(50) {
            self.nodes[0]
        } else {
            self.nodes[self.rng.below(self.nodes.len() as u64) as usize]
        };
        self.sync();
        let mut last = self.writers_of((src, size));
        if self.vmos.reserve_n(2).is_err() {
            return Ok(());
        }
        let off = self.rng.below(HOT.min(size));
        let pages = size - off;
        let Ok(child) = self.vmos.child_prepare(
            &mut self.jobs,
            src,
            off,
            pages,
            self.job,
            ChildMode::Snapshot,
            self.vmos.host_uids(2),
        ) else {
            return Ok(());
        };
        // the call's first section: the attach, the fence and the walk's start, in one hold of the family's lock (VID5: a shallow SNAPSHOT stages the copies' frames
        // after the prepare and keeps them if its plan holds at the attach; not in the negative control, which has no fence for a pending copy to wait behind)
        if fenced {
            self.vmos
                .child_stage(&mut self.mm, &mut self.jobs, (child.id, src), (off, pages));
            self.vmos
                .child_settle(&mut self.mm, &mut self.jobs, (child.id, src), (off, pages));
        }
        self.vmos.child_attach(
            &mut self.jobs,
            child.id,
            src,
            off,
            pages,
            ChildMode::Snapshot,
        );
        if fenced {
            self.vmos.snapshot_fence(src, child.id);
        }
        // a space of the caller's maps the child writable and stores to the second word of its pages (the fence holds the child's copies off too: a
        // copy made now would miss a store through a translation of the source not yet visited)
        self.map_child_writer(child.id, pages);
        let mut child_last: Vec<Option<u64>> = vec![None; pages as usize];
        let mut owing = BTreeSet::new();
        let mut val = 0xc0de_0000u64;
        // (the kernel begins the walk in a section after the attach's: things happen between, and the bound it reads then is no smaller)
        let mut walk = None;
        // the walk, a space at a time, with stores, syncs and random operations between the steps
        loop {
            for _ in 0..self.rng.below(5) {
                match self.rng.below(100) {
                    0..=39 => {
                        let p = self.rng.below(HOT.min(size));
                        val += 1;
                        if let Some(v) = self.store_through(src, p, &mut owing, val) {
                            last[p as usize] = v;
                        }
                    }
                    40..=49 => {
                        let q = self.rng.below(HOT.min(pages));
                        val += 1;
                        if self.child_store(child.id, q, &mut owing, val) {
                            child_last[q as usize] = Some(val);
                        }
                    }
                    50..=64 => {
                        self.sync();
                        owing.clear();
                    }
                    _ => {
                        self.op();
                        self.audit()?;
                    }
                }
            }
            let w = walk.get_or_insert_with(|| budgeted(MapperWalk::own(&self.vmos, src, 0, size)));
            let v = match step(w, &self.vmos) {
                WalkStep::Visit(v) => v,
                WalkStep::NotYet => continue,
                WalkStep::Done => break,
            };
            let (first, count) = v.span();
            if let Some(sp) = self.spaces.iter_mut().find(|s| s.owner == v.owner) {
                sp.a.write_protect_vmo_range(&mut self.mm, v.node, first, count);
            }
            self.audit()?;
        }
        // the walk's last section
        if fenced {
            self.vmos
                .snapshot_unfence(&mut self.mm, &mut self.jobs, self.vmos.vr(src), child);
        }
        // (the call returns: every thread that logged a copy has synced it)
        self.sync();
        let mut result = self.snapshot_agrees(src, child.id, (off, size), &mut last);
        // the child's own stores are its own
        for (q, want) in child_last.iter().enumerate() {
            if let (Some(want), Ok(())) = (want, &result) {
                let seen = self.child_shows_word(child.id, q as u64, 1);
                if seen != Some(*want) {
                    result = Err(format!(
                        "the child lost its own store at its page {q}: {seen:x?}, stored {want:#x}"
                    ));
                }
            }
        }
        self.vmos
            .release(&mut self.mm, &mut self.jobs, child.id)
            .unwrap();
        self.sync();
        self.audit()?;
        result
    }

    /// A space that maps the whole child writable (the caller's own mapping of it, made while the walk runs).
    fn map_child_writer(&mut self, child: u64, pages: u64) {
        let mut a = AddressSpace::new(PageTable::new(&mut self.mm).unwrap());
        a.set_owner_fresh(self.next_owner);
        let vr_55986 = self.vmos.vr(child);
        if a.map_region(&mut self.vmos, BASE, pages, vr_55986, 0, Perms::RW)
            .is_err()
        {
            a.destroy(&mut self.mm, &mut self.vmos, &mut self.jobs);
            return;
        }
        self.spaces.push(Space {
            owner: self.next_owner,
            a,
            next_slot: 1,
        });
        self.next_owner += 1;
    }

    /// A store of `val` to the second word of the child's page `q` by a mapper of the child (as `store_through`). Whether it stored.
    fn child_store(&mut self, child: u64, q: u64, owing: &mut BTreeSet<u64>, val: u64) -> bool {
        let m = self.mappers_of(child, q);
        let Some(&(i, va)) = m.first() else {
            return false;
        };
        let owner = self.spaces[i].owner;
        if owing.contains(&owner) {
            self.sync();
            owing.clear();
        }
        let logged = self.vmos.copy_log_len();
        if !self.store_word(i, va, 1, val) {
            return false;
        }
        if self.vmos.copy_log_len() != logged {
            owing.insert(owner);
        }
        true
    }

    /// The checks at the end of a SNAPSHOT call (see the section's comment): `last` is the value last stored to each page of the source.
    fn snapshot_agrees(
        &mut self,
        src: u64,
        child: u64,
        (off, size): (u64, u64),
        last: &mut [u64],
    ) -> Result<(), String> {
        if self.vmos.pages(src).is_none() {
            return Ok(()); // (the source went with its last holder)
        }
        for p in 0..size {
            for (i, va) in self.mappers_of(src, p) {
                if let Some(seen) = self.shown(i, va) {
                    if seen != last[p as usize] {
                        return Err(format!(
                            "owner {} shows {seen:#x} at page {p} of the source, the last store there was {:#x}",
                            self.spaces[i].owner, last[p as usize]
                        ));
                    }
                }
            }
        }
        for q in 0..size - off {
            let seen = self.child_shows(child, q);
            if seen != Some(last[(off + q) as usize]) {
                return Err(format!(
                    "the child shows {seen:x?} at its page {q}, the source's page {} held {:#x} when the call ended",
                    off + q,
                    last[(off + q) as usize]
                ));
            }
        }
        // a store to the source after the call: every mapper of the source sees it, the child does not
        let p = off;
        let mut owing = BTreeSet::new();
        if let Some(v) = self.store_through(src, p, &mut owing, 0xaf7e_0000) {
            self.sync();
            for (i, va) in self.mappers_of(src, p) {
                if let Some(seen) = self.shown(i, va) {
                    if seen != v {
                        return Err(format!(
                            "after the call, owner {} shows {seen:#x} at page {p} of the source, not the store {v:#x}",
                            self.spaces[i].owner
                        ));
                    }
                }
            }
            let seen = self.child_shows(child, 0);
            if seen != Some(last[p as usize]) {
                return Err(format!(
                    "a store to the source after the call is seen in the child: {seen:x?}, the snapshot held {:#x}",
                    last[p as usize]
                ));
            }
            last[p as usize] = v;
        }
        Ok(())
    }
}

fn run_snapshot(seed: u64, fenced: bool) -> Result<(), String> {
    let mut w = W::new(seed);
    commit_root(&mut w);
    for _ in 0..20 {
        w.op();
        w.audit()?;
    }
    for _ in 0..3 {
        w.snapshot(fenced)
            .map_err(|e| format!("seed {seed}, fenced {fenced}: {e}"))?;
        for _ in 0..5 {
            w.op();
            w.audit()?;
        }
    }
    Ok(())
}

#[test]
fn a_fenced_snapshot_walk_leaves_every_mapper_of_the_source_and_the_child_agreeing() {
    for seed in 0..SEEDS {
        if let Err(e) = run_snapshot(seed, true) {
            panic!("{e}");
        }
    }
}

#[test]
fn negative_control_a_snapshot_walk_without_the_fence_is_caught() {
    let n = (0..SEEDS)
        .filter(|&s| run_snapshot(s, false).is_err())
        .count();
    eprintln!("the unfenced SNAPSHOT walk caught on {n} of {SEEDS} seeds");
    assert!(
        n >= SEEDS as usize / 10,
        "a SNAPSHOT walk without the fence went unnoticed"
    );
}

// ---- T335 slice C (ASC3): the supply's and the writeback's walks ----
//
// **Supply.** A plain VMO whose pages several spaces map and touch is a `pager_supply`'s source: it is marked (`supply_hold`), the walk takes its pages
// out of every space a step at a time with faults, stores, new mappings and unmaps of the source between the steps, then the frames move to a pager's
// VMO (`supply_held`). Checked: the move succeeds (no mapping of a source frame came back during the walk: a fault on the source is held off) and
// afterwards no space translates a frame that moved. **Negative control**: the mark taken down for the walk (the fence left out) is caught: a fault
// between two steps maps a page again, and the move is refused for a frame held twice.
//
// **Writeback.** A pager's VMO whose dirty pages several spaces map writable: `writeback_begin` puts them in transit and the walk takes the write
// permission away a step at a time, with stores (which make a page dirty again) between the steps. Checked (PG2): when the walk ends, no translation of
// a page in transit is writable. **Negative control**: a walk that stops at its first owner is caught.

impl W {
    /// `n` spaces that map node `(id, size)` whole and touch every page (writes when `write`).
    fn mappers(&mut self, (id, size): (u64, u64), n: usize, write: bool) {
        for _ in 0..n {
            let mut a = AddressSpace::new(PageTable::new(&mut self.mm).unwrap());
            a.set_owner_fresh(self.next_owner);
            let vr_62035 = self.vmos.vr(id);
            a.map_region(&mut self.vmos, BASE, size, vr_62035, 0, Perms::RW)
                .unwrap();
            for p in 0..size {
                let acc = if write { Access::Write } else { Access::Read };
                let _ = a.handle_fault(
                    &mut self.mm,
                    &mut self.vmos,
                    &mut self.jobs,
                    BASE + p * PAGE,
                    acc,
                );
            }
            self.spaces.push(Space {
                owner: self.next_owner,
                a,
                next_slot: 1,
            });
            self.next_owner += 1;
        }
    }

    /// A random operation on the spaces that map `vmo`: a fault or a store on one of its pages, a new space mapping it, an unmap of one.
    fn touch_op(&mut self, (vmo, size): (u64, u64)) {
        match self.rng.below(10) {
            0..=5 => {
                let p = self.rng.below(size);
                let m = self.mappers_of(vmo, p);
                if let Some(&(i, va)) = m.get(self.rng.below(m.len().max(1) as u64) as usize) {
                    let acc = if self.rng.chance(50) {
                        Access::Write
                    } else {
                        Access::Read
                    };
                    let _ = self.spaces[i].a.handle_fault(
                        &mut self.mm,
                        &mut self.vmos,
                        &mut self.jobs,
                        va,
                        acc,
                    );
                }
            }
            6..=7 => self.mappers((vmo, size), 1, false),
            _ => {
                let p = self.rng.below(size);
                let m = self.mappers_of(vmo, p);
                if let Some(&(i, va)) = m.first() {
                    let _ = self.spaces[i].a.unmap_range(
                        &mut self.mm,
                        &mut self.vmos,
                        &mut self.jobs,
                        va,
                        PAGE,
                    );
                }
            }
        }
    }

    /// One supply of a fresh source's pages to a fresh pager's VMO, its walk run a step at a time, fenced or not (the negative control).
    fn supply_walk(&mut self, fenced: bool) -> Result<(), String> {
        let size = 2 + self.rng.below(6);
        self.vmos.reserve_one().unwrap();
        let src = self
            .vmos
            .create_in(&mut self.jobs, size, self.job, self.vmos.host_uids(1))
            .unwrap();
        self.vmos
            .write(
                &mut self.mm,
                &mut self.jobs,
                src.id,
                0,
                &vec![0x5a; (size * PAGE) as usize],
            )
            .unwrap();
        self.vmos.reserve_one().unwrap();
        let dst = self
            .vmos
            .create_pager_file_in(
                &mut self.jobs,
                self.job,
                (7, None),
                0x77,
                (size * PAGE, 1),
                self.vmos.host_uids(1),
                0,
            )
            .unwrap();
        let (n, write) = (1 + self.rng.below(3) as usize, self.rng.chance(50));
        self.mappers((src.id, size), n, write);
        self.vmos
            .supply_hold(src.id, 0, size)
            .map_err(|e| format!("supply_hold: {e:?}"))?;
        if !fenced {
            self.vmos.supply_end(src.id);
        }
        let mut walk = budgeted(MapperWalk::own(&self.vmos, src.id, 0, size));
        loop {
            for _ in 0..self.rng.below(4) {
                self.touch_op((src.id, size));
                self.audit()?;
            }
            let v = match step(&mut walk, &self.vmos) {
                WalkStep::Visit(v) => v,
                WalkStep::NotYet => continue,
                WalkStep::Done => break,
            };
            let (first, count) = v.span();
            if let Some(sp) = self.spaces.iter_mut().find(|s| s.owner == v.owner) {
                sp.a.unmap_vmo_pages(&mut self.mm, v.node, first, count);
            }
        }
        if !fenced {
            // (the mark again for the move, which wants it)
            self.vmos
                .supply_hold(src.id, 0, size)
                .map_err(|e| format!("supply_hold: {e:?}"))?;
        }
        let frames: HashSet<Pfn> = (0..size)
            .filter_map(|p| self.vmos.own_frame(src.id, p))
            .collect();
        let moved = {
            let mut one = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            kcore::vmofam::supply_held(&mut one, (dst, 0), size, (src, 0))
        };
        if moved != Ok(size) {
            return Err(format!("the supply of {size} pages moved {moved:?}"));
        }
        if let Some(e) = self.stale(&frames) {
            return Err(format!("after the supply: {e}"));
        }
        self.audit()
    }

    /// One writeback of a pager's VMO whose pages several spaces dirtied, its walk run a step at a time (`stop_at_first`: the negative control).
    fn writeback_walk(&mut self, stop_at_first: bool) -> Result<(), String> {
        let size = 2 + self.rng.below(6);
        self.vmos.reserve_one().unwrap();
        let src = self
            .vmos
            .create_in(&mut self.jobs, size, self.job, self.vmos.host_uids(1))
            .unwrap();
        self.vmos
            .write(
                &mut self.mm,
                &mut self.jobs,
                src.id,
                0,
                &vec![0x5a; (size * PAGE) as usize],
            )
            .unwrap();
        self.vmos.reserve_one().unwrap();
        let pv = self
            .vmos
            .create_pager_file_in(
                &mut self.jobs,
                self.job,
                (7, None),
                0x78,
                (size * PAGE, 1),
                self.vmos.host_uids(1),
                0,
            )
            .unwrap();
        // (STR22: the stores of the mappers below go dirty only with the server's grant)
        self.vmos
            .trap_grant(&mut self.jobs, pv.id, 7, (0, size))
            .unwrap();
        self.vmos
            .supply(&mut self.mm, &mut self.jobs, pv.id, 0, size, src.id, 0)
            .map_err(|e| format!("supply: {e:?}"))?;
        let n = 2 + self.rng.below(3) as usize;
        self.mappers((pv.id, size), n, true);
        let moved = self
            .vmos
            .writeback_begin(pv.id, 0, size)
            .map_err(|e| format!("{e:?}"))?;
        if moved == 0 {
            return Ok(());
        }
        self.vmos
            .protect_begin(pv.id)
            .map_err(|e| format!("{e:?}"))?;
        let mut walk = budgeted(MapperWalk::own(&self.vmos, pv.id, 0, size));
        let mut visits = 0;
        loop {
            for _ in 0..self.rng.below(4) {
                self.touch_op((pv.id, size));
                self.audit()?;
            }
            if stop_at_first && visits > 0 {
                break;
            }
            let v = match step(&mut walk, &self.vmos) {
                WalkStep::Visit(v) => v,
                WalkStep::NotYet => continue,
                WalkStep::Done => break,
            };
            visits += 1;
            let (first, count) = v.span();
            if let Some(sp) = self.spaces.iter_mut().find(|s| s.owner == v.owner) {
                sp.a.write_protect_vmo_range(&mut self.mm, v.node, first, count);
            }
        }
        self.vmos.protect_end(pv.id);
        // PG2: a page in transit has no writable translation anywhere
        for p in 0..size {
            if self.vmos.page_state(pv.id, p) != Some(kcore::pagemap::PageState::Transit) {
                continue;
            }
            for (i, va) in self.mappers_of(pv.id, p) {
                if self.spaces[i]
                    .a
                    .table()
                    .translate(&self.mm, va)
                    .is_some_and(|t| t.perms.write)
                {
                    return Err(format!(
                        "page {p} is in transit and owner {} still writes it",
                        self.spaces[i].owner
                    ));
                }
            }
        }
        self.audit()
    }
}

fn run_pager_walks(seed: u64, fenced: bool, whole: bool) -> Result<(), String> {
    let mut w = W::new(seed);
    commit_root(&mut w);
    for _ in 0..3 {
        w.supply_walk(fenced)
            .map_err(|e| format!("seed {seed}, supply: {e}"))?;
        w.writeback_walk(!whole)
            .map_err(|e| format!("seed {seed}, writeback: {e}"))?;
    }
    Ok(())
}

#[test]
fn a_supply_and_a_writeback_walk_a_space_at_a_time_and_leave_nothing_stale() {
    for seed in 0..SEEDS {
        if let Err(e) = run_pager_walks(seed, true, true) {
            panic!("{e}");
        }
    }
}

#[test]
fn negative_control_a_supply_without_its_fence_is_caught() {
    let n = (0..SEEDS)
        .filter(|&s| {
            let mut w = W::new(s);
            commit_root(&mut w);
            (0..3).any(|_| w.supply_walk(false).is_err())
        })
        .count();
    eprintln!("the unfenced supply caught on {n} of {SEEDS} seeds");
    assert!(
        n >= SEEDS as usize / 10,
        "a supply whose source was not held off went unnoticed"
    );
}

#[test]
fn negative_control_a_writeback_walk_that_stops_at_the_first_owner_is_caught() {
    let n = (0..SEEDS)
        .filter(|&s| {
            let mut w = W::new(s);
            commit_root(&mut w);
            (0..3).any(|_| w.writeback_walk(true).is_err())
        })
        .count();
    eprintln!("the short writeback walk caught on {n} of {SEEDS} seeds");
    assert!(
        n >= SEEDS as usize / 10,
        "a writeback walk that stopped early went unnoticed"
    );
}

// ---- T335 slice E (ASC4, OD285): the copy-on-write sync by the thread that logged it (check 2, the rest) ----
//
// Three loggers (threads 1 to 3) act on the families and spaces of the model (`W::op`: faults that copy or first-touch pages, which log into the
// family's copy log under the acting thread's id (`Vmos::set_logger`), new spaces and mappings, unmaps and splits, process ends, PRIVATE and SNAPSHOT
// children, releases that merge a hidden node into its last child). A logger then syncs **its own entries**, a step at a time, its steps interleaved
// with the other loggers' operations and their own syncs: `Vmos::copy_sync_begin` takes one of its entries and begins its node-major walk in that
// hold, each visit clears that owner's translations of that node (`unmap_vmo_pages`) and flushes the harts that ran the space (a model TLB per hart,
// filled as the harts run the spaces; the visit's batch is flushed on the harts of the space's `ran` set, TLB2), and the logger takes its next entry
// until it has none. A logger acts on nothing while it syncs (it is at its call's tail). The reference is the change itself: for each page it logged,
// the frame the page showed before (or the zero frame).
//
// Checked: after each logger's sync ends, **no space, and no hart's TLB, translates a page that logger logged (in the node or any node below it) to the
// frame it showed before, when the family now gives that node something else**; after every step, no writable translation of a page its VMO does not
// own (COW1's own clause; a SNAPSHOT here takes the write permission off every mapper of its source at once, as a fenced SNAPSHOT call does by its
// end), and ML1 (`audit_maps`).
//
// **Negative control** (must be caught): a logger that takes another's entries too and walks them after its own (`SyncKind::Steal`: the other
// finds none, returns early, and is checked while the thief is mid-walk).
//
// The merge question of T335 (5) and section 7, answered by reading `try_merge` and `merge_relink` (OD285 (5)): a merge folds a **hidden** node
// into its last child, which keeps its id, its pages and every node below it; the hidden node goes. Entries name only VMOs a fault or a write was
// made in, never a hidden node (nothing maps or writes one), and a node never becomes hidden (a SNAPSHOT makes a new hidden node above the
// source), so no merge renames a node an entry names, and the log needs no rewrite at a merge (VID3: there is none, and no index from a node to the threads
// that name it). The model runs the real SNAPSHOT and release (merge) paths between the loggers' steps, and `audit_families` after every step checks that no
// entry names a hidden node. A logged node that dies has no mapping and no child (both hold references), so nothing to sync is left behind it.

const LOGGERS: u64 = 3;
const HARTS: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SyncKind {
    /// Each logger takes its own entries (`copy_sync_begin`).
    Own,
    /// Negative control: a logger takes the others' entries too.
    Steal,
}

/// A page one logger logged: what it showed before the change.
#[derive(Clone, Copy, Debug)]
struct Change {
    node: u64,
    page: u64,
    old: Option<Pfn>,
}

#[derive(Default)]
struct Logger {
    /// Logged, its sync not yet begun.
    owed: Vec<Change>,
    /// What the sync under way must leave cleared.
    checking: Vec<Change>,
    syncing: bool,
    walk: Option<MapperWalk>,
    /// `Steal`: the entries this logger took from the others, walked after its own.
    stolen: Vec<(u64, u64, u64)>,
    /// The walk under way is of a stolen entry (not begun by `copy_sync_begin`).
    stolen_walk: bool,
}

struct L {
    w: W,
    kind: SyncKind,
    loggers: Vec<Logger>,
    /// Each hart's TLB: (owner, va) to frame.
    tlb: Vec<std::collections::HashMap<(u64, u64), Pfn>>,
    /// The harts that ran each space (its `ran_on`).
    ran: std::collections::HashMap<u64, BTreeSet<usize>>,
}

type Pages = std::collections::BTreeMap<(u64, u64), usize>;

impl L {
    fn new(seed: u64, kind: SyncKind) -> L {
        let mut w = W::new(seed);
        commit_root(&mut w);
        L {
            w,
            kind,
            loggers: (0..=LOGGERS).map(|_| Logger::default()).collect(),
            tlb: vec![Default::default(); HARTS],
            ran: Default::default(),
        }
    }

    /// The VMOs whose pages a change may log: those the test holds and those any space maps.
    fn candidates(&self) -> BTreeSet<u64> {
        let mut c: BTreeSet<u64> = self.w.nodes.iter().map(|n| n.0).collect();
        for sp in &self.w.spaces {
            for r in sp.a.regions_info() {
                c.insert(r.vmo.id);
            }
        }
        c
    }

    /// What every candidate's pages show now.
    fn frames_now(&self) -> std::collections::HashMap<(u64, u64), Option<Pfn>> {
        let mut out = std::collections::HashMap::new();
        for id in self.candidates() {
            for p in 0..self.w.vmos.pages(id).unwrap_or(0) {
                out.insert((id, p), self.w.vmos.frame(id, p));
            }
        }
        out
    }

    /// The pages thread `t` has in the log, counted.
    fn logged(&self, t: u64) -> Pages {
        let mut out = Pages::new();
        for e in self.w.vmos.copy_entries().iter().filter(|e| e.tid == t) {
            for p in e.first..e.first + e.count {
                *out.entry((e.node, p)).or_default() += 1;
            }
        }
        out
    }

    /// A harts flushes what a batch of owner `o`'s space changed (TLB2: every hart of its `ran` set).
    fn flush(&mut self, o: u64, b: &kcore::unmapbatch::UnmapBatch) {
        if b.is_empty() {
            return;
        }
        let harts: Vec<usize> = self.ran.get(&o).into_iter().flatten().copied().collect();
        for h in harts {
            self.tlb[h].retain(|&(owner, va), _| {
                owner != o
                    || !(b.is_whole() || b.ranges().iter().any(|r| r.start <= va && va < r.end()))
            });
        }
    }

    /// Every space's own shootdowns of what the last operation changed (the unmaps', the protects', a fault's own replaced translations: their
    /// threads flush them, which is not what this model checks), and the TLB entries of spaces that ended.
    fn flush_all(&mut self) {
        let mut batches = Vec::new();
        for sp in self.w.spaces.iter_mut() {
            batches.push((sp.owner, sp.a.take_batch()));
        }
        for (o, b) in batches {
            self.flush(o, &b);
        }
        let live: HashSet<u64> = self.w.spaces.iter().map(|s| s.owner).collect();
        for t in self.tlb.iter_mut() {
            t.retain(|&(o, _), _| live.contains(&o));
        }
    }

    /// Every mapping of a page its VMO does not own loses its write permission (a SNAPSHOT call has done this by its end: ASC3's fenced walk).
    fn protect_unowned(&mut self) {
        let W {
            spaces, mm, vmos, ..
        } = &mut self.w;
        for sp in spaces.iter_mut() {
            for r in sp.a.regions_info() {
                for p in 0..r.pages {
                    let q = r.vmo_page + p;
                    if !vmos.frame_info(r.vmo.id, q).is_some_and(|(_, own)| own) {
                        sp.a.write_protect_vmo_range(mm, r.vmo, q, 1);
                    }
                }
            }
        }
    }

    /// A random hart runs a random space and caches some of its translations.
    fn run_space(&mut self) {
        if self.w.spaces.is_empty() {
            return;
        }
        let h = self.w.rng.below(HARTS as u64) as usize;
        let i = self.w.rng.below(self.w.spaces.len() as u64) as usize;
        let o = self.w.spaces[i].owner;
        self.ran.entry(o).or_default().insert(h);
        for r in self.w.spaces[i].a.regions_info() {
            for p in 0..r.pages {
                let va = r.start + p * PAGE;
                if let Some(t) = self.w.spaces[i].a.table().translate(&self.w.mm, va) {
                    if self.w.rng.chance(60) {
                        self.tlb[h].insert((o, va), t.pfn);
                    }
                }
            }
        }
    }

    /// Thread `t` acts: one operation, logged as its own; what it logged is recorded with the frames the pages showed before.
    fn act(&mut self, t: u64) -> Result<(), String> {
        let before = self.frames_now();
        let was = self.logged(t);
        self.w.vmos.set_logger(t);
        self.w.op();
        let now = self.logged(t);
        for (&(node, page), &n) in &now {
            if n > was.get(&(node, page)).copied().unwrap_or(0) {
                let old = before.get(&(node, page)).copied().flatten();
                self.loggers[t as usize]
                    .owed
                    .push(Change { node, page, old });
            }
        }
        self.protect_unowned();
        self.flush_all();
        if self.w.rng.chance(50) {
            self.run_space();
        }
        self.w.audit()?;
        self.writable_owned()
    }

    /// One step of thread `t`'s sync: begin it, visit one owner, or take its next entry; at its end, the check.
    fn sync_step(&mut self, t: u64) -> Result<(), String> {
        let lg = &mut self.loggers[t as usize];
        if !lg.syncing {
            lg.syncing = true;
            lg.checking = std::mem::take(&mut lg.owed);
            if self.kind == SyncKind::Steal {
                for u in (1..=LOGGERS).filter(|&u| u != t) {
                    while let Some(e) = self.w.vmos.take_copy_of(u) {
                        self.loggers[t as usize].stolen.push(e);
                    }
                }
            }
            return Ok(());
        }
        if let Some(mut walk) = lg.walk.take() {
            if let Some(v) = walk.next_visit(&self.w.vmos) {
                self.loggers[t as usize].walk = Some(walk);
                let (first, count) = v.span();
                let W { spaces, mm, .. } = &mut self.w;
                if let Some(sp) = spaces.iter_mut().find(|s| s.owner == v.owner) {
                    sp.a.unmap_vmo_pages(mm, v.node, first, count);
                    let b = sp.a.take_batch();
                    self.flush(v.owner, &b);
                }
                self.w.audit()?;
                return self.writable_owned();
            }
            // (a walk `copy_sync_begin` began ends: Steal's walks of taken entries were never begun so)
            if !self.loggers[t as usize].stolen_walk {
                while self.w.vmos.copy_sync_end(&mut self.w.mm) {}
            }
            return Ok(());
        }
        let next = match self.w.vmos.copy_sync_begin(t) {
            Some(w) => {
                lg.stolen_walk = false;
                Some(w)
            }
            None => {
                lg.stolen_walk = true;
                lg.stolen
                    .pop()
                    .map(|(n, f, c)| MapperWalk::new(&self.w.vmos, n, f, c))
            }
        };
        match next {
            Some(w) => self.loggers[t as usize].walk = Some(w),
            None => {
                let lg = &mut self.loggers[t as usize];
                lg.syncing = false;
                let changes = std::mem::take(&mut lg.checking);
                return self
                    .stale_after(&changes)
                    .map_or(Ok(()), |e| Err(format!("thread {t} synced: {e}")));
            }
        }
        Ok(())
    }

    /// A translation, in a space or a hart's TLB, of a page of `changes` (in its node or any node below it) to the frame the page showed before the
    /// change, where the family now gives that node something else.
    fn stale_after(&self, changes: &[Change]) -> Option<String> {
        let zero = self.w.vmos.zero_pfn();
        for c in changes {
            let Some(stale) = c.old.or(zero) else {
                continue;
            };
            let below = self.w.vmos.subtree_nodes(c.node);
            for &(d, base) in &below {
                let Some(q) = c.page.checked_sub(base) else {
                    continue;
                };
                if self.w.vmos.frame(d, q) == Some(stale) {
                    continue;
                }
                for sp in &self.w.spaces {
                    for r in sp.a.regions_info() {
                        if r.vmo != self.w.vmos.vr(d) || q < r.vmo_page || q >= r.vmo_page + r.pages
                        {
                            continue;
                        }
                        let va = r.start + (q - r.vmo_page) * PAGE;
                        if sp.a.table().translate(&self.w.mm, va).map(|t| t.pfn) == Some(stale) {
                            return Some(format!(
                                "owner {} still maps {stale:#x} at {va:#x} (VMO {d:#x} page {q}; logged {:#x} page {})",
                                sp.owner, c.node, c.page
                            ));
                        }
                        for (h, tlb) in self.tlb.iter().enumerate() {
                            if tlb.get(&(sp.owner, va)) == Some(&stale) {
                                return Some(format!(
                                    "hart {h} still caches {stale:#x} for owner {} at {va:#x} (VMO {d:#x} page {q})",
                                    sp.owner
                                ));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// COW1's own clause: no writable translation of a page its VMO does not own, ever.
    fn writable_owned(&self) -> Result<(), String> {
        for sp in &self.w.spaces {
            for r in sp.a.regions_info() {
                for p in 0..r.pages {
                    let va = r.start + p * PAGE;
                    let Some(t) = sp.a.table().translate(&self.w.mm, va) else {
                        continue;
                    };
                    if t.perms.write
                        && self.w.vmos.frame_info(r.vmo.id, r.vmo_page + p) != Some((t.pfn, true))
                    {
                        return Err(format!(
                            "owner {} maps {va:#x} writable to a page its VMO {:#x} does not own",
                            sp.owner, r.vmo.id
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

fn run_loggers(seed: u64, kind: SyncKind) -> Result<(), String> {
    let mut l = L::new(seed, kind);
    for _ in 0..15 {
        let t = 1 + l.w.rng.below(LOGGERS);
        l.act(t)?;
    }
    for _ in 0..400 {
        let t = 1 + l.w.rng.below(LOGGERS);
        if l.loggers[t as usize].syncing || l.w.rng.chance(35) {
            l.sync_step(t)?;
        } else {
            l.act(t)?;
        }
    }
    // every logger finishes its sync (its next call's tail)
    for t in 1..=LOGGERS {
        for _ in 0..10_000 {
            l.sync_step(t)?;
            if !l.loggers[t as usize].syncing {
                break;
            }
        }
    }
    Ok(())
}

#[test]
fn each_logger_syncs_its_own_copies_and_leaves_nothing_stale() {
    for seed in 0..SEEDS {
        if let Err(e) = run_loggers(seed, SyncKind::Own) {
            panic!("seed {seed}: {e}");
        }
    }
}

#[test]
fn negative_control_a_logger_that_takes_anothers_entries_is_caught() {
    let n = (0..SEEDS)
        .filter(|&s| run_loggers(s, SyncKind::Steal).is_err())
        .count();
    eprintln!("a logger taking another's entries caught on {n} of {SEEDS} seeds");
    assert!(n >= SEEDS as usize / 10, "a stolen entry went unnoticed");
}

/// OD285 (3): a thread's record keeps four families in itself and more in a list whose room is made before the section that would need it, two at a
/// time (a section holds at most two families); a family is recorded once whatever its VMO; the record empties as the thread syncs.
#[test]
fn a_threads_record_keeps_every_family_it_logged_into_with_room_made_first() {
    use kcore::cowsync::Owed;
    let fam = |tag: u64, i: u64| (tag << 32) | i;
    let mut o = Owed::new();
    assert!(!o.is_pending());
    for t in 1..=7u64 {
        o.room_for(fam(t, 1)).unwrap();
        assert!(
            o.note(fam(t, 1), (true, false)),
            "room was made for family {t}"
        );
        // (another VMO of the same family is the same family)
        assert!(o.note(fam(t, 2), (true, false)));
    }
    assert_eq!(o.families(), 7);
    assert!(o.has(fam(5, 9)) && !o.has(fam(8, 1)));
    // (a section's two families, room made for both before either is noted)
    o.room_for(fam(8, 1)).unwrap();
    o.room_for(fam(9, 1)).unwrap();
    assert!(o.note(fam(8, 1), (true, false)) && o.note(fam(9, 1), (true, true)));
    let mut got = std::collections::BTreeSet::new();
    while let Some(f) = o.next_family() {
        got.insert(f >> 32);
    }
    assert_eq!(got, (1..=9).collect());
    assert!(o.is_pending() && o.take_own() && !o.is_pending());
    // (a section that logged nothing records nothing)
    assert!(o.note(fam(3, 1), (false, false)) && !o.is_pending());
}

/// The Fable review of ASC4 (OD285 (10)): while a logger's walk is under way its entry is out of the log, but a space it has not reached may still
/// read the frame the copy replaced; a SNAPSHOT sibling must not take that frame over meanwhile and write into it (COW1). The root is mapped in two
/// spaces and has a SNAPSHOT child B, mapped in a third; thread 1 copies the root's page 0 and begins its walk; thread 2 then write-faults B's page 0
/// before the walk reaches the root's other mapper. B must copy, not take the old frame over; when the walk ends, the takeover is allowed again.
#[test]
fn no_takeover_of_a_frame_while_the_copy_that_replaced_it_is_being_walked() {
    let mut w = W::new(1);
    commit_root(&mut w);
    let root = w.root;
    let mk = |w: &mut W, vmo: u64| {
        let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
        a.set_owner_fresh(w.next_owner);
        let vr_vmo = w.vmos.vr(vmo);
        a.map_region(&mut w.vmos, BASE, 1, vr_vmo, 0, Perms::RW)
            .unwrap();
        a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Read)
            .unwrap();
        w.spaces.push(Space {
            owner: w.next_owner,
            a,
            next_slot: 1,
        });
        w.next_owner += 1;
    };
    mk(&mut w, root);
    let f = w.vmos.frame(root, 0).unwrap();
    w.vmos.reserve_n(2).unwrap();
    let b = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            root,
            0,
            ROOT_PAGES,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, b.id, root, 0, ROOT_PAGES, ChildMode::Snapshot);
    {
        let rroot = w.vmos.vr(root);
        let W { spaces, mm, .. } = &mut w;
        for sp in spaces.iter_mut() {
            sp.a.write_protect_vmo_range(mm, rroot, 0, ROOT_PAGES);
        }
    }
    mk(&mut w, b.id);
    w.vmos.set_logger(1);
    w.spaces[0]
        .a
        .handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Write)
        .unwrap();
    assert_ne!(w.vmos.frame(root, 0), Some(f), "the root copied");
    let mut walk = w.vmos.copy_sync_begin(1).expect("thread 1's entry");
    w.vmos.set_logger(2);
    w.spaces[2]
        .a
        .handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Write)
        .unwrap();
    let bt = w.spaces[2].a.table().translate(&w.mm, BASE).unwrap();
    let s1 = w.spaces[1].a.table().translate(&w.mm, BASE).unwrap();
    assert!(
        !(bt.pfn == f && bt.perms.write && s1.pfn == f),
        "B writes into the frame the root's other mapper still reads"
    );
    while let Some(v) = walk.next_visit(&w.vmos) {
        let (first, count) = v.span();
        let W { spaces, mm, .. } = &mut w;
        if let Some(sp) = spaces.iter_mut().find(|s| s.owner == v.owner) {
            sp.a.unmap_vmo_pages(mm, v.node, first, count);
        }
    }
    while w.vmos.copy_sync_end(&mut w.mm) {}
    assert!(
        !w.vmos.has_copies_of(1),
        "thread 1 synced its own; thread 2's copy, if any, is its own to sync"
    );
}

// ---- ASF1 (as-scale-2, OD289 (3), KW1): the walker's step budget ----
//
// `MapperWalk::next` does at most `WALK_BUDGET` units of work (plus the slack of the unit it is in) and answers `NotYet` with its cursor kept. Every walk
// above (the decommit's, swap-out's, aging's, a SNAPSHOT's, a supply's and a writeback's) is run again with a budget of 1 and of 2, with the same
// operations between steps and ML1 checked after each (`step` also checks every step's work against the budget). The negative control ignores the
// budget: no step answers `NotYet`, which the step-count assertion catches.

/// All the walks of the model with a budget of `budget` units a step (`ignore`: the control, which asks for the budget and then ignores it). `Err`:
/// a check failed, or no step ever answered `NotYet` (a budget that does nothing).
fn run_tiny(budget: u64, ignore: bool) -> Result<(), String> {
    BUDGET.with(|b| b.set((budget, ignore)));
    NOT_YET.with(|c| c.set(0));
    let r: Result<(), String> = (|| {
        for seed in 0..SEEDS {
            run(seed, Walker::Real)?;
            run_snapshot(seed, true)?;
            run_pager_walks(seed, true, true)?;
        }
        Ok(())
    })();
    let n = NOT_YET.with(|c| c.get());
    BUDGET.with(|b| b.set((0, false)));
    r?;
    eprintln!("budget {budget}, ignored {ignore}: {n} steps answered NotYet");
    if n < SEEDS {
        return Err(format!(
            "only {n} steps answered NotYet with a budget of {budget}: the budget is not applied"
        ));
    }
    Ok(())
}

#[test]
fn every_walk_with_a_budget_of_one_visits_every_owner_and_leaves_nothing_stale() {
    if let Err(e) = run_tiny(1, false) {
        panic!("{e}");
    }
}

#[test]
fn every_walk_with_a_budget_of_two_visits_every_owner_and_leaves_nothing_stale() {
    if let Err(e) = run_tiny(2, false) {
        panic!("{e}");
    }
}

/// VID4 (OD418 (3)): every walk of the model, by the scan of the family's slots (what a walk does once it restarted from the VMO twice), with a budget of 1 and of 2,
/// visits every owner and leaves nothing stale.
#[test]
fn every_walk_by_the_scan_of_the_slots_visits_every_owner_and_leaves_nothing_stale() {
    SCANNING.with(|s| s.set(true));
    let r = run_tiny(1, false).and_then(|()| run_tiny(2, false));
    SCANNING.with(|s| s.set(false));
    if let Err(e) = r {
        panic!("{e}");
    }
}

#[test]
fn negative_control_a_walk_that_ignores_its_budget_is_caught_by_the_step_count() {
    // (caught either by the step's own work assertion, which panics, or by the step count)
    let caught = std::panic::catch_unwind(|| run_tiny(1, true)).is_err_or_else_err();
    BUDGET.with(|b| b.set((0, false)));
    assert!(caught, "a walk that ignored its budget went unnoticed");
}

/// `catch_unwind`'s answer as "the check failed".
trait Caught {
    fn is_err_or_else_err(&self) -> bool;
}

impl Caught for std::thread::Result<Result<(), String>> {
    fn is_err_or_else_err(&self) -> bool {
        !matches!(self, Ok(Ok(())))
    }
}

/// The nodes the huge family has: 65,535 less the root's own and two spare (what one family held before VID2 made its ids 24 bits of index: `FAMILY_MAX_VMOS` is 2^24 - 1 now,
/// far more than a host test needs to build).
const HUGE_FAMILY: u64 = 0xffff;

/// The cost of a walk over a family of 65,533 nodes (the most one family held before VID2, less the root's own and two spare): `k` of the root's children are
/// mapped, each by a space of its own, and one more space maps the root. The walk goes over the root's subtree, a node and a link at a time.
/// Returns `(visits, steps, the most one step looked at, the walk's whole work, the work `new` did)`.
fn huge_family(k: u64) -> (usize, u64, u64, u64, u64) {
    let mut w = W::new(3);
    commit_root(&mut w);
    let kids = HUGE_FAMILY - 3;
    let every = kids / k;
    for i in 0..kids {
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                w.root,
                0,
                ROOT_PAGES,
                w.job,
                ChildMode::Private,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos
            .child_attach(&mut w.jobs, c.id, w.root, 0, ROOT_PAGES, ChildMode::Private);
        if i % every == 0 && i / every < k {
            w.new_space(Some((c.id, ROOT_PAGES)));
        }
    }
    let mut walk = MapperWalk::new(&w.vmos, w.root, 0, ROOT_PAGES);
    let begun = walk.work();
    assert_eq!(begun, 0, "`new` looks at no node: the bound is one word");
    let (mut visits, mut steps, mut most) = (0usize, 0u64, 0u64);
    loop {
        let before = walk.work();
        let r = walk.next(&w.vmos);
        most = most.max(walk.work() - before);
        steps += 1;
        match r {
            WalkStep::Visit(_) => visits += 1,
            WalkStep::NotYet => {}
            WalkStep::Done => break,
        }
    }
    (visits, steps, most, walk.work() - begun, begun)
}

#[test]
fn a_walk_over_a_family_of_65535_nodes_does_bounded_work_a_step_and_each_node_once() {
    let (v, steps, most, total, begun) = huge_family(40);
    // (the root's own mapper (space 0) and the mapped children: each visited once)
    assert!(v >= 40, "visits {v}");
    assert!(
        most <= WALK_BUDGET + STEP_SLACK,
        "one step looked at {most} units, over the budget {WALK_BUDGET} and its slack"
    );
    assert_eq!(begun, 0);
    // (O(nodes + links + mappings): each node entered once and each link climbed once; the nodes here are the family)
    let slots = HUGE_FAMILY;
    assert!(
        total <= slots + 4 * v as u64 + 64,
        "whole walk {total}, for {slots} nodes and {v} visits"
    );
    // (and it was done in budget-sized steps: a walk that did it all in one would be the unbounded hold)
    assert!(
        steps >= slots / (WALK_BUDGET + STEP_SLACK),
        "only {steps} steps for {slots} slots"
    );
}

/// One owner with thousands of regions on one VMO, none meeting the walked pages but the last: no step looks at more than its budget (a budget check
/// in the middle of a node's list), and the merge the review found (a region merged into an entry the cursor passed) cannot hide the owner.
#[test]
fn a_walk_through_a_long_list_of_entries_does_bounded_work_a_step_and_still_finds_the_owner() {
    let mut w = W::new(4);
    w.vmos.reserve_one().unwrap();
    let big = w
        .vmos
        .create_in(&mut w.jobs, 6000, w.job, w.vmos.host_uids(1))
        .unwrap();
    let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    a.set_owner_fresh(w.next_owner);
    for i in 0..3000u64 {
        a.map_region(&mut w.vmos, BASE + i * 2 * PAGE, 1, big, 3000 + i, Perms::R)
            .unwrap();
    }
    a.map_region(&mut w.vmos, BASE + 7000 * PAGE, 1, big, 0, Perms::R)
        .unwrap();
    w.spaces.push(Space {
        owner: w.next_owner,
        a,
        next_slot: 1,
    });
    let mut walk = MapperWalk::new(&w.vmos, big.id, 0, 1);
    let (mut visits, mut steps, mut most) = (0, 0u64, 0u64);
    loop {
        let before = walk.work();
        let r = walk.next(&w.vmos);
        most = most.max(walk.work() - before);
        steps += 1;
        match r {
            WalkStep::Visit(_) => visits += 1,
            WalkStep::NotYet => {}
            WalkStep::Done => break,
        }
    }
    assert!(
        most <= WALK_BUDGET + STEP_SLACK,
        "a step looked at {most} units"
    );
    assert!(visits >= 1, "the owner was never visited");
    // (the budget ends in the middle of the owner's run: the owner is visited then, and its run is passed)
    assert!(steps >= 2, "{steps} steps");
}

/// The merge the review found: owner maps pages [0,2) and [4,8); the walk of [4,8) is paused after the first entry; the owner then maps [2,4), the three
/// merge into the first key. The owner must still be visited.
#[test]
fn a_region_merged_into_an_entry_the_walk_passed_is_still_visited() {
    let mut w = W::new(5);
    w.vmos.reserve_one().unwrap();
    let v = w
        .vmos
        .create_in(&mut w.jobs, 16, w.job, w.vmos.host_uids(1))
        .unwrap();
    let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    a.set_owner_fresh(w.next_owner);
    a.map_region(&mut w.vmos, BASE, 2, v, 0, Perms::R).unwrap();
    a.map_region(&mut w.vmos, BASE + 4 * PAGE, 4, v, 4, Perms::R)
        .unwrap();
    w.spaces.push(Space {
        owner: w.next_owner,
        a,
        next_slot: 1,
    });
    let mut walk = MapperWalk::new(&w.vmos, v.id, 4, 4).with_budget(1);
    // (the first step passes the first entry, which does not meet pages 4..8)
    let first = walk.next(&w.vmos);
    let sp = &mut w.spaces[0].a;
    sp.map_region(&mut w.vmos, BASE + 2 * PAGE, 2, v, 2, Perms::R)
        .unwrap();
    sp.merge_near(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, BASE + 8 * PAGE);
    let mut visited = matches!(first, WalkStep::Visit(_));
    while walk.next_visit(&w.vmos).is_some() {
        visited = true;
    }
    assert!(visited, "the owner was skipped after its entries merged");
}
