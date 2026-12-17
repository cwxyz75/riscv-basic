//! VID3 (OD418, KW1, ASF1): what a walk of a family costs does not depend on how big the family is, but on the part of it the walk is about. Each case runs at two
//! sizes and holds the cost to one bound for both (the style of `job_walk_cost.rs`):
//!
//! (a) the mapwalk over a subtree: a root with 10 and with 1,000 descendants (one level of siblings; and a chain, 1,000 deep: VID4 took the depth limit away) costs at most `WALK_BUDGET + STEP_SLACK` units in every step, and the whole walk the nodes plus the links climbed
//!     plus the entries it looks at (it was a scan of the family's slots for every node it left);
//! (b) the copy log: a sync of one thread's entries looks at O(log threads) of the map of runs (`kcore::fmap::visits`, which counts the entries an iteration steps
//!     over: a lookup steps over none) and at its own entries, with 10 threads and with 1,000, each with one entry (it was every entry of the log).
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, VmoRef, Vmos};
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
/// The tests of this file run one at a time: the thread-map tests read `kcore::fmap::visits`, a counter of the whole process, which any test that looks at a thread
/// map moves (S4 of the VID4 review: it failed about one run in fourteen with the tests in parallel).
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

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
    let _serial = serial();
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
    let _serial = serial();
    let mut costs = Vec::new();
    for n in [FEW, MANY] {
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

/// The chain of 1,000 the ticket asks for (VID3 acceptance (a), un-ignored by VID4: the depth limit is gone): the same bounds as the shorter chain, at a depth the
/// old per-node climb made quadratic.
#[test]
fn a_walk_down_a_chain_of_a_thousand_costs_a_unit_a_node_and_a_link() {
    let _serial = serial();
    let (w, root) = chain(MANY);
    let (worst, total, _) = walk_cost(&w, root, 4);
    assert!(worst <= WALK_BUDGET + STEP_SLACK);
    assert!(total <= 4 * MANY + 8);
}

/// VID4 acceptance (a): a lookup of the root's page from the bottom of a chain costs at most `WALK_BUDGET` links in any slice, and the chain's length in all (a unit a
/// link), at 10 and at 1,000; a page that is the VMO's own costs no link.
#[test]
fn a_lookup_up_a_chain_costs_a_link_each_in_slices_of_the_budget() {
    let _serial = serial();
    let mut costs = Vec::new();
    for n in [FEW, MANY] {
        let (mut w, root) = W::new(4);
        let (mm, vmos, jobs) = (&mut w.mm, &mut w.vmos, &mut w.jobs);
        vmos.write(mm, jobs, root.id, 0, &[9]).unwrap();
        let mut at = root;
        for _ in 0..n {
            at = w.child(at, 4, ChildMode::Private);
        }
        let (slices, most, total, frame) = w.vmos.climb_cost(at.id, 0).unwrap();
        eprintln!("chain {n}: {slices} slices, most {most}, total {total}, frame {frame}");
        assert!(frame, "the root's byte is found ({n} links)");
        assert!(
            most <= WALK_BUDGET,
            "chain of {n}: a slice did {most} links"
        );
        assert_eq!(total, n, "a unit a link ({n} links)");
        assert_eq!(slices, n / WALK_BUDGET + 1, "slices at {n}");
        assert_eq!(
            w.vmos.climb_cost(root.id, 0).unwrap().2,
            0,
            "its own page costs no link"
        );
        // (a read through the chain, a slice at a time, gives the byte)
        let mut b = [0u8; 1];
        let mut rd = kcore::aspace::ReadAt::NEW;
        let mut calls = 0;
        while !w
            .vmos
            .read_step(&mut w.mm, at.id, 0, &mut b, &mut rd)
            .unwrap()
        {
            calls += 1;
        }
        assert_eq!(b[0], 9);
        assert_eq!(
            calls,
            n / WALK_BUDGET,
            "a read of {n} links is {calls} sections more"
        );
        costs.push((n, total));
    }
    assert_eq!(
        costs[1].1 / costs[0].1,
        MANY / FEW,
        "the cost is linear in the chain"
    );
}

/// VID4 acceptance (a): a SNAPSHOT of the deepest child of a chain does work that does not grow with the subtree the chain makes above it: the mapwalk it starts
/// visits the one node and costs the same number of units with 10 nodes above it and with 1,000 (the old `child_prepare` measured the chain's depth and height).
#[test]
fn a_snapshot_of_the_deepest_child_costs_the_same_under_ten_nodes_and_a_thousand() {
    let _serial = serial();
    let mut costs = Vec::new();
    for n in [FEW, MANY] {
        let (mut w, root) = W::new(4);
        let mut at = root;
        for i in 0..n {
            at = w.child(at, 4, ChildMode::Private);
            if i + 1 == n {
                w.map(10 + i, at, 4, Perms::R);
            }
        }
        let before = w.vmos.count();
        let snap = w.child(at, 4, ChildMode::Snapshot);
        // (one new hidden node and the child)
        assert_eq!(w.vmos.count(), before + 2, "{n}");
        let (worst, total, visits) = walk_cost(&w, at, 4);
        let (_, snap_total, _) = walk_cost(&w, snap, 4);
        eprintln!("snapshot under {n}: worst {worst}, total {total}, visits {visits}, the child's walk {snap_total}");
        assert!(worst <= WALK_BUDGET + STEP_SLACK);
        costs.push((n, total, visits, snap_total));
    }
    assert_eq!(
        (costs[0].1, costs[0].2, costs[0].3),
        (costs[1].1, costs[1].2, costs[1].3),
        "{costs:?}: the same work with {FEW} nodes above and {MANY}"
    );
}

/// VID4: a walk whose cursor's node dies under it goes on from where it was, and **does not walk again what it has passed**. The adversary: each time the cursor stands
/// on a leaf child of the root, SNAPSHOT it (a hidden node over it, in its seat), hang `K` new children on the snapshot, and close the leaf: the hidden node merges into the
/// snapshot, which takes the leaf's seat, and the cursor's anchor finds it at the seat it went on from. The walk used to walk that snapshot again (and its `K` children)
/// for every round; a node made after the walk began shows the changed state, so it is passed. The walk's work is the same after 10 rounds as after 40.
#[test]
fn a_walk_whose_node_is_snapshotted_and_closed_again_and_again_does_not_walk_what_it_passed() {
    let _serial = serial();
    const KIDS: u64 = 30;
    const M: u64 = 40;
    let mut costs = Vec::new();
    for rounds in [10u64, M] {
        let (mut w, root) = W::new(4);
        let leaves: Vec<VmoRef> = (0..M)
            .map(|_| w.child(root, 4, ChildMode::Private))
            .collect();
        let mut walk = MapperWalk::new_of(&w.vmos, root, 0, 4).with_budget(1);
        let mut done_rounds = 0;
        let mut steps = 0u64;
        loop {
            steps += 1;
            assert!(
                steps < 100_000,
                "the walk does not end: it walks what it passed again"
            );
            let step = walk.next(&w.vmos);
            if matches!(step, WalkStep::Done) {
                break;
            }
            let at = walk.cursor_node();
            if done_rounds < rounds {
                if let Some(&leaf) = leaves.iter().find(|l| l.id == at) {
                    let snap = w.child(leaf, 4, ChildMode::Snapshot);
                    for _ in 0..KIDS {
                        w.child(snap, 4, ChildMode::Private);
                    }
                    w.vmos.release(&mut w.mm, &mut w.jobs, leaf.id).unwrap();
                    done_rounds += 1;
                }
            }
        }
        assert_eq!(done_rounds, rounds, "the adversary got its rounds");
        eprintln!("snapshot-and-close, {rounds} rounds: work {}", walk.work());
        costs.push((rounds, walk.work()));
    }
    assert!(
        costs[1].1 <= costs[0].1 + 8 * (M - costs[0].0),
        "{costs:?}: the work grows with the rounds of the adversary, not with the nodes the walk began with"
    );
    assert!(
        costs[1].1 <= 6 * M + 16,
        "{costs:?}: more than a few units a node the walk began with"
    );
}

impl W {
    /// A SNAPSHOT of all of `src` as the kernel makes it (VID5): the prepare, the frames of the copies staged when `stage` (the shallow plan), the attach, the fence, and
    /// the fence's end, which makes the copies. Without `stage` the plan is the hidden node's, whatever the source holds.
    fn snapshot(&mut self, src: VmoRef, pages: u64, stage: bool) -> VmoRef {
        self.vmos.reserve_n(2).unwrap();
        let c = self
            .vmos
            .child_prepare(
                &mut self.jobs,
                src.id,
                0,
                pages,
                self.job,
                ChildMode::Snapshot,
                self.vmos.host_uids(2),
            )
            .unwrap();
        if stage {
            self.vmos
                .child_stage(&mut self.mm, &mut self.jobs, (c.id, src.id), (0, pages));
            self.vmos
                .child_settle(&mut self.mm, &mut self.jobs, (c.id, src.id), (0, pages));
        }
        self.vmos
            .child_attach_paid(&mut self.jobs, c.id, src.id, 0, pages, ChildMode::Snapshot)
            .unwrap();
        self.vmos.snapshot_fence(src.id, c.id);
        self.vmos
            .snapshot_unfence(&mut self.mm, &mut self.jobs, src, c);
        c
    }
}

/// VID5 acceptance: a parent that writes 3 pages and forks again and again, every child kept. The pages the parent wrote are copied into each child and the child hangs
/// beside the parent: the parent's chain to its root stays 2 links at most however many children live (it grew by one a fork, 200 in all), and a lookup of a page only the
/// root holds climbs at most 2 links, at 10 forks and at 200. The same parent without the shallow plan (the control: no frames staged) is 1 link a fork deep.
#[test]
fn a_parent_that_writes_three_pages_and_forks_again_and_again_keeps_a_chain_of_two_links() {
    let _serial = serial();
    const FORKS: [u64; 2] = [10, 200];
    for stage in [true, false] {
        let mut costs = Vec::new();
        for forks in FORKS {
            let (mut w, parent) = W::new(8);
            // (the page only the root of the chain holds: written before the first fork, never again)
            w.vmos
                .write(&mut w.mm, &mut w.jobs, parent.id, 7 * PAGE, &[0x77])
                .unwrap();
            let mut kids = Vec::new();
            for i in 0..forks {
                for p in 0..3u64 {
                    w.vmos
                        .write(
                            &mut w.mm,
                            &mut w.jobs,
                            parent.id,
                            p * PAGE,
                            &[i as u8 ^ p as u8],
                        )
                        .unwrap();
                }
                kids.push(w.snapshot(parent, 8, stage));
            }
            // (each child's page 0 is what the parent wrote just before its fork, whichever fork: COW1)
            for i in [0, forks / 2, forks - 1] {
                let mut b = [0u8; 1];
                w.vmos
                    .read(&mut w.mm, kids[i as usize].id, 0, &mut b)
                    .unwrap();
                assert_eq!(b[0], i as u8, "fork {i}: the child's page 0");
                w.vmos
                    .read(&mut w.mm, kids[i as usize].id, 7 * PAGE, &mut b)
                    .unwrap();
                assert_eq!(b[0], 0x77, "fork {i}: the root's page");
            }
            let (_, _, links, found) = w.vmos.climb_cost(parent.id, 7).unwrap();
            let (_, _, kid_links, kid_found) =
                w.vmos.climb_cost(kids[kids.len() - 1].id, 7).unwrap();
            assert!(found && kid_found);
            eprintln!("stage {stage}, {forks} forks: parent links {links}, a child's {kid_links}, nodes {}", w.vmos.count());
            costs.push((forks, links, kid_links, w.vmos.count()));
            w.vmos.audit_families(true).unwrap();
        }
        if stage {
            for &(forks, links, kid_links, nodes) in &costs {
                assert!(
                    links <= 2,
                    "{forks} forks: the parent's lookup climbs {links} links"
                );
                assert!(
                    kid_links <= 2,
                    "{forks} forks: a child's lookup climbs {kid_links} links"
                );
                // (the parent, its one hidden node, and the children: no node a fork)
                assert_eq!(nodes as u64, forks + 2, "{forks} forks: the nodes");
            }
            assert_eq!(
                (costs[0].1, costs[0].2),
                (costs[1].1, costs[1].2),
                "{costs:?}: the same chain at both sizes"
            );
        } else {
            // (the control: a hidden node a fork)
            assert!(
                costs[1].1 >= FORKS[1],
                "{costs:?}: the control's chain grows with the forks"
            );
        }
    }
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
    let _serial = serial();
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
    let _serial = serial();
    for threads in [FEW, MANY] {
        let mut vmos = logged(threads);
        let before = fmap::visits();
        assert!(!vmos.has_copies_of(threads + 5));
        assert!(vmos.copy_sync_begin(threads + 5).is_none());
        assert_eq!(fmap::visits() - before, 0, "{threads} threads");
    }
}

/// VID4 review (M2): a walk whose cursor is paused on a hidden node (walk still to come) under a hidden parent whose other child is before it, and the hidden parent's other child before it; both merge into the node's child, which takes the grandparent's seat and has not been walked (the mutation that skips the seat there walks no owner).
#[test]
fn a_walk_paused_on_a_hidden_node_under_a_hidden_node_visits_the_survivor_both_merges_leave() {
    let _serial = serial();
    let (mut w, root) = W::new(4);
    let s = w.child(root, 4, ChildMode::Private);
    let c1 = w.child(s, 4, ChildMode::Snapshot);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, c1.id, 0, &[5])
        .unwrap();
    let c2 = w.child(c1, 4, ChildMode::Snapshot);
    w.map(11, c1, 4, Perms::R);
    let nodes = w.vmos.subtree_nodes(root.id);
    assert_eq!(nodes.len(), 6);
    assert_eq!(nodes[2].0, s.id);
    assert_eq!(nodes[4].0, c1.id);
    let h2 = nodes[3].0;
    let mut walk = MapperWalk::new_of(&w.vmos, root, 0, 4).with_budget(1);
    let mut visited = Vec::new();
    let mut done = false;
    for _ in 0..10_000 {
        let step = walk.next(&w.vmos);
        match step {
            WalkStep::Visit(v) => visited.push(v.owner),
            WalkStep::NotYet => {}
            WalkStep::Done => break,
        }
        if !done && walk.cursor_node() == h2 {
            w.vmos.release(&mut w.mm, &mut w.jobs, c2.id).unwrap();
            w.vmos.release(&mut w.mm, &mut w.jobs, s.id).unwrap();
            done = true;
        }
    }
    assert!(done, "the cursor stood on the hidden node");
    assert_eq!(visited, vec![11], "C1's mapper is visited");
}

/// VID4 re-review (M1): the other way round: the survivor of both merges is the hidden parent's other child that the walk has already walked (it is before the node in
/// the parent), and it is not walked again. Together with the test above: the survivor is walked if it was not, and skipped if it was (identified by its uid).
#[test]
fn a_walk_paused_on_a_hidden_node_does_not_walk_the_walked_sibling_that_takes_the_grandparents_seat(
) {
    let _serial = serial();
    let (mut w, root) = W::new(4);
    let s = w.child(root, 4, ChildMode::Private);
    let c1 = w.child(s, 4, ChildMode::Snapshot);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, c1.id, 0, &[5])
        .unwrap();
    let c2 = w.child(c1, 4, ChildMode::Snapshot);
    w.map(22, s, 4, Perms::R);
    let nodes = w.vmos.subtree_nodes(root.id);
    assert_eq!(nodes[2].0, s.id);
    let h2 = nodes[3].0;
    let mut walk = MapperWalk::new_of(&w.vmos, root, 0, 4).with_budget(1);
    let mut visited = Vec::new();
    let mut done = false;
    for _ in 0..10_000 {
        match walk.next(&w.vmos) {
            WalkStep::Visit(v) => visited.push(v.owner),
            WalkStep::NotYet => {}
            WalkStep::Done => break,
        }
        if !done && walk.cursor_node() == h2 {
            w.vmos.release(&mut w.mm, &mut w.jobs, c2.id).unwrap();
            w.vmos.release(&mut w.mm, &mut w.jobs, c1.id).unwrap();
            done = true;
        }
    }
    assert!(done);
    assert_eq!(visited, vec![22], "S walked once");
}
