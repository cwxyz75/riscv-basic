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
use kcore::mapwalk::{MapperWalk, Visit};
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
        let mm = Mm {
            db: FrameDb::new(4000, 40_000),
            mem: FakeMem::default(),
        };
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        vmos.reserve_one().unwrap();
        let root = vmos.create_in(&mut jobs, ROOT_PAGES, job).unwrap();
        W {
            mm,
            vmos,
            jobs,
            job,
            root,
            nodes: vec![(root, ROOT_PAGES)],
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
        let sp = &mut self.spaces[i];
        let at = BASE + sp.next_slot * SLOT * PAGE;
        sp.next_slot += 1;
        if sp
            .a
            .map_region(&mut self.vmos, at, pages, id, first, Perms::RW)
            .is_err()
        {
            return;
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
        match self.rng.below(100) {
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
                let Ok(c) =
                    self.vmos
                        .child_prepare(&mut self.jobs, src, off, pages, self.job, mode)
                else {
                    return;
                };
                self.vmos
                    .child_attach(&mut self.jobs, c, src, off, pages, mode);
                self.nodes.push((c, pages));
            }
            90..=99 if self.nodes.len() > 1 => {
                // the test's reference on a child goes: it dies with its last mapping, and a hidden node left with one child merges into it
                let i = 1 + self.rng.below(self.nodes.len() as u64 - 1) as usize;
                let (id, _) = self.nodes.swap_remove(i);
                self.vmos.release(&mut self.mm, &mut self.jobs, id).unwrap();
            }
            _ => {}
        }
    }

    /// The `(node, owner)` pairs whose window meets pages `first .. first + pages` of VMO `top` (the reference: every owner of every node).
    fn meeting(&self, top: u64, first: u64, pages: u64) -> BTreeSet<(u64, u64)> {
        let mut out = BTreeSet::new();
        let end = first + pages;
        self.vmos.for_each_below(top, 0, &mut |d, base| {
            if end <= base {
                return;
            }
            let (lo, hi) = (first.saturating_sub(base), end - base);
            for ((o, _), m) in self.vmos.mappings(d) {
                if m.vmo_page < hi && lo < m.vmo_page + m.pages {
                    out.insert((d, o));
                }
            }
        });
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
                                r.vmo,
                                r.vmo_page + p
                            ));
                        }
                    }
                }
            }
        }
        None
    }

    /// The decommit's part B apply: owner `v.owner` clears its translations of the walk's pages of node `v.node` (`v.span` of them).
    fn apply(&mut self, v: &Step) {
        let (first, count) = v.span;
        if let Some(sp) = self.spaces.iter_mut().find(|s| s.owner == v.owner) {
            sp.a.unmap_vmo_pages(&mut self.mm, v.node, first, count);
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
                .then(|| MapperWalk::new(&self.vmos, top, first, end - first));
            self.new_space(Some((top, size)));
            let st = self
                .vmos
                .range_step(&mut self.jobs, top, &mut frames, &|_, _| false)
                .map_err(|e| format!("range_step: {e:?}"))?;
            let (lo, hi) = (st.lo, st.next);
            let mut walk = match early {
                Some(w) => w,
                None => MapperWalk::new(&self.vmos, top, lo, hi - lo),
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
                    _ => walk.next(&self.vmos).map(Step::of),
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
            node: v.node,
            span: v.span(),
        }
    }
}

/// The owner-major walk this replaced, with its fault: the next owner above `cursor` (up to `bound`) that maps any node below the VMO, visited in the
/// first node (in `for_each_below`'s order) it maps, and never in a second.
fn owner_major_next(
    vmos: &Vmos,
    root: u64,
    (first, pages): (u64, u64),
    cursor: &mut u64,
    bound: u64,
) -> Option<Step> {
    let end = first + pages;
    let mut best: Option<Step> = None;
    vmos.for_each_below(root, 0, &mut |d, base| {
        if end <= base {
            return;
        }
        let (lo, hi) = (first.saturating_sub(base), end - base);
        for ((o, _), m) in vmos.mappings(d) {
            let meets = m.vmo_page < hi && lo < m.vmo_page + m.pages;
            if o > *cursor && o <= bound && meets && best.as_ref().is_none_or(|b| o < b.owner) {
                best = Some(Step {
                    owner: o,
                    node: d,
                    span: (lo, hi - lo),
                });
            }
        }
    });
    let b = best?;
    *cursor = b.owner;
    Some(b)
}

/// Space 0 maps the whole root and writes every page of it: a read through a child then maps the root's own frame.
fn commit_root(w: &mut W) {
    let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    a.set_owner_fresh(w.next_owner);
    a.map_region(&mut w.vmos, BASE, ROOT_PAGES, w.root, 0, Perms::RW)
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
    let mut w = W::new(seed);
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
        for _ in 0..10 {
            w.op();
            w.audit()?;
        }
    }
    Ok(())
}

#[test]
fn the_walker_visits_every_owner_of_every_node_and_leaves_nothing_stale() {
    for seed in 0..SEEDS {
        if let Err(e) = run(seed, Walker::Real) {
            panic!("{e}");
        }
    }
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
            )
            .unwrap();
        w.vmos
            .child_attach(&mut w.jobs, c, w.root, 0, ROOT_PAGES, ChildMode::Private);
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
    while let Some(v) = walk.next(&w.vmos) {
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

/// A walk below a small node of a large family costs the node's subtree, not the family (the descent of `next_node_below`): a PRIVATE child with one
/// mapped grandchild, beside `k` mapped siblings.
fn small_in_large(k: u64) -> (usize, u64) {
    let mut w = W::new(2);
    commit_root(&mut w);
    let child = |w: &mut W, src: u64| {
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(&mut w.jobs, src, 0, ROOT_PAGES, w.job, ChildMode::Private)
            .unwrap();
        w.vmos
            .child_attach(&mut w.jobs, c, src, 0, ROOT_PAGES, ChildMode::Private);
        w.new_space(Some((c, ROOT_PAGES)));
        c
    };
    let root = w.root;
    let mid = child(&mut w, root);
    child(&mut w, mid);
    for _ in 0..k {
        child(&mut w, root);
    }
    let mut walk = MapperWalk::new(&w.vmos, mid, 0, ROOT_PAGES);
    let mut visits = 0;
    while walk.next(&w.vmos).is_some() {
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
