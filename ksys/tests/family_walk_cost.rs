//! VID3 (OD418, KW1, ASF1): what a walk of a family costs does not depend on how big the family is, but on the part of it the walk is about. Each case runs at two
//! sizes and holds the cost to one bound for both (the style of `job_walk_cost.rs`):
//!
//! (a) the mapwalk over a subtree: a root with 10 and with 1,000 descendants (one level of siblings; and a chain, as deep as a family goes: `MAX_FAMILY_DEPTH`, VID4
//!     lifts it and the chain's size with it) costs at most `WALK_BUDGET + STEP_SLACK` units in every step, and the whole walk the nodes plus the links climbed
//!     plus the entries it looks at (it was a scan of the family's slots for every node it left);
//! (b) the copy log: a sync of one thread's entries looks at O(log threads) of the map of runs (`kcore::fmap::visits`, which counts the entries an iteration steps
//!     over: a lookup steps over none) and at its own entries, with 10 threads and with 1,000, each with one entry (it was every entry of the log).
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, VmoRef, Vmos, MAX_FAMILY_DEPTH};
use kcore::fmap;
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::mapwalk::{MapperWalk, WalkStep, STEP_SLACK, WALK_BUDGET};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const PAGE: u64 = 4096;
const BASE: u64 = 0x10_0000_0000;
const FEW: u64 = 10;
/// (under Miri the big size is smaller: the shape, a family of many, is the same)
const MANY: u64 = if cfg!(miri) { 100 } else { 1_000 };

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
    spaces: Vec<AddressSpace>,
}

impl W {
    fn new(pages: u64) -> (W, VmoRef) {
        let mm = Mm {
            db: FrameDb::new(4000, 60_000),
            mem: FakeMem::default(),
        };
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        vmos.reserve_one().unwrap();
        let root = vmos
            .create_in(&mut jobs, pages, job, vmos.host_uids(1))
            .unwrap();
        (
            W {
                mm,
                vmos,
                jobs,
                job,
                spaces: Vec::new(),
            },
            root,
        )
    }

    fn child(&mut self, src: VmoRef, pages: u64, mode: ChildMode) -> VmoRef {
        self.vmos.reserve_n(2).unwrap();
        let c = self
            .vmos
            .child_prepare(
                &mut self.jobs,
                src.id,
                0,
                pages,
                self.job,
                mode,
                self.vmos.host_uids(2),
            )
            .unwrap();
        self.vmos
            .child_attach(&mut self.jobs, c.id, src.id, 0, pages, mode);
        c
    }

    /// A new space (owner `owner`) that maps `vmo`'s `pages` pages.
    fn map(&mut self, owner: u64, vmo: VmoRef, pages: u64, perms: Perms) -> usize {
        let mut a = AddressSpace::new(PageTable::new(&mut self.mm).unwrap());
        a.set_owner_fresh(owner);
        a.map_region(&mut self.vmos, BASE, pages, vmo, 0, perms)
            .unwrap();
        self.spaces.push(a);
        self.spaces.len() - 1
    }
}

/// The cost of a whole walk over `root`'s subtree: `(most units of any step, total units, visits)`.
fn walk_cost(w: &W, root: VmoRef, pages: u64) -> (u64, u64, u64) {
    let mut walk = MapperWalk::new_of(&w.vmos, root, 0, pages);
    let (mut worst, mut last, mut visits) = (0, 0, 0);
    loop {
        let step = walk.next(&w.vmos);
        worst = worst.max(walk.work() - last);
        last = walk.work();
        match step {
            WalkStep::Visit(_) => visits += 1,
            WalkStep::NotYet => {}
            WalkStep::Done => return (worst, walk.work(), visits),
        }
    }
}

/// A root with `n` children, each mapped by a space of its own: one level of siblings.
fn siblings(n: u64) -> (W, VmoRef) {
    let (mut w, root) = W::new(4);
    for i in 0..n {
        let c = w.child(root, 4, ChildMode::Private);
        w.map(10 + i, c, 4, Perms::R);
    }
    (w, root)
}

/// A chain of `n` nodes below the root, each mapped by a space of its own.
fn chain(n: u64) -> (W, VmoRef) {
    let (mut w, root) = W::new(4);
    let mut at = root;
    for i in 0..n {
        at = w.child(at, 4, ChildMode::Private);
        w.map(10 + i, at, 4, Perms::R);
    }
    (w, root)
}

#[test]
fn a_walk_over_siblings_costs_a_unit_a_node_and_no_step_more_than_the_budget() {
    let mut costs = Vec::new();
    for n in [FEW, MANY] {
        let (w, root) = siblings(n);
        let (worst, total, visits) = walk_cost(&w, root, 4);
        assert_eq!(visits, n, "every child's owner is visited ({n} nodes)");
        assert!(
            worst <= WALK_BUDGET + STEP_SLACK,
            "{n} siblings: a step did {worst} units"
        );
        // (a node entered or moved to, a link climbed at the end, an entry looked at and the one that ends each node: 3 a node, plus the root and the last climb)
        assert!(
            total <= 3 * n + 8,
            "{n} siblings: {total} units for {n} nodes"
        );
        assert!(
            total >= n,
            "{n} siblings: {total} units is too few to be a walk"
        );
        eprintln!("siblings {n}: worst step {worst}, total {total}, visits {visits}");
        costs.push((n, total));
    }
    // (the same cost for each node at both sizes, whatever the family's size)
    let per = |&(n, t): &(u64, u64)| (t * 100) / n;
    assert!(
        per(&costs[1]) <= per(&costs[0]),
        "{costs:?}: a node costs more in the big family"
    );
}

#[test]
fn a_walk_down_a_chain_costs_a_unit_a_node_and_a_link() {
    let depth = MAX_FAMILY_DEPTH as u64 - 2;
    let mut costs = Vec::new();
    for n in [FEW, depth] {
        let (w, root) = chain(n);
        let (worst, total, visits) = walk_cost(&w, root, 4);
        assert_eq!(visits, n);
        assert!(
            worst <= WALK_BUDGET + STEP_SLACK,
            "chain of {n}: a step did {worst} units"
        );
        // (down a unit a node; at the bottom one climb for each link, none a node: the chain's nodes have one child)
        assert!(total <= 4 * n + 8, "chain of {n}: {total} units");
        eprintln!("chain {n}: worst step {worst}, total {total}");
        costs.push((n, total));
    }
    let per = |&(n, t): &(u64, u64)| (t * 100) / n;
    assert!(
        per(&costs[1]) <= per(&costs[0]) + 100,
        "{costs:?}: a node costs more in the deep chain"
    );
}

/// The chain of 1,000 the ticket asks for (VID3 acceptance (a)). **Left ready for VID4**: `chain` stops at the family-depth limit (`MAX_FAMILY_DEPTH`, 64: a
/// `child_prepare` below it is refused), so this cannot be built until VID4 lifts the limit. When VID4 does, remove the `#[ignore]` and run it as it stands:
/// it holds the same bounds as the shorter chain (no step past `WALK_BUDGET + STEP_SLACK`, a few units a node), at a depth the old per-node climb made quadratic.
/// Nothing else in it needs to change; `a_walk_down_a_chain_costs_a_unit_a_node_and_a_link` keeps the deepest chain the limit allows meanwhile.
#[test]
#[ignore = "VID4 lifts MAX_FAMILY_DEPTH: a chain of 1,000 can be built then"]
fn a_walk_down_a_chain_of_a_thousand_costs_a_unit_a_node_and_a_link() {
    let (w, root) = chain(MANY);
    let (worst, total, _) = walk_cost(&w, root, 4);
    assert!(worst <= WALK_BUDGET + STEP_SLACK);
    assert!(total <= 4 * MANY + 8);
}

/// A family with `threads` threads, each with one entry in the copy log (every other page of the root, so none coalesces), and a reader of the child that made
/// them copies.
fn logged(threads: u64) -> Vmos {
    let pages = threads * 2;
    let (mut w, root) = W::new(pages);
    let child = w.child(root, pages, ChildMode::Private);
    let writer = w.map(1, root, pages, Perms::RW);
    let reader = w.map(2, child, pages, Perms::R);
    for p in (0..pages).step_by(2) {
        let (mm, vmos, jobs) = (&mut w.mm, &mut w.vmos, &mut w.jobs);
        w.spaces[reader]
            .handle_fault(mm, vmos, jobs, BASE + p * PAGE, Access::Read)
            .unwrap();
        vmos.set_logger(1 + p / 2);
        w.spaces[writer]
            .handle_fault(mm, vmos, jobs, BASE + p * PAGE, Access::Write)
            .unwrap();
    }
    assert_eq!(w.vmos.copy_log_threads() as u64, threads);
    assert_eq!(w.vmos.copy_log_len() as u64, threads);
    w.vmos
}

#[test]
fn a_sync_looks_at_the_map_of_threads_a_search_deep_and_at_its_own_entries() {
    let mut costs = Vec::new();
    for threads in [FEW, MANY] {
        let mut vmos = logged(threads);
        let tid = threads / 2;
        assert!(vmos.has_copies_of(tid));
        let before = fmap::visits();
        let mut walk = vmos.copy_sync_begin(tid).expect("the thread's entry");
        let mut units = walk.work();
        while walk.next_visit(&vmos).is_some() {}
        units += walk.work();
        let looked = fmap::visits() - before;
        assert!(
            vmos.copy_sync_begin(tid).is_none(),
            "its one entry is taken"
        );
        assert!(!vmos.has_copies_of(tid));
        assert!(vmos.has_copies_of(tid + 1), "no other thread's entry went");
        assert_eq!(vmos.copy_log_len() as u64, threads - 1);
        eprintln!("{threads} threads: {looked} entries stepped over, {units} units");
        costs.push((threads, looked, units));
    }
    for &(threads, looked, units) in &costs {
        // (the entry's own walk is a few units; the map of threads, a lookup that steps over no entry)
        assert!(
            looked <= 2 && units <= 16,
            "{threads} threads: {looked} entries stepped over, {units} units"
        );
    }
    assert_eq!(
        (costs[0].1, costs[0].2),
        (costs[1].1, costs[1].2),
        "{costs:?}: a sync costs the same with {FEW} threads and {MANY}"
    );
}

#[test]
fn a_look_for_a_thread_that_has_none_steps_over_no_entry() {
    for threads in [FEW, MANY] {
        let mut vmos = logged(threads);
        let before = fmap::visits();
        assert!(!vmos.has_copies_of(threads + 5));
        assert!(vmos.copy_sync_begin(threads + 5).is_none());
        assert_eq!(fmap::visits() - before, 0, "{threads} threads");
    }
}
