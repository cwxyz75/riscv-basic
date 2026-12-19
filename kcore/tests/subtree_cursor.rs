//! VID3 (OD418 (1), KW1): the mapwalk's pre-order subtree cursor stays right when the family changes under a paused walk. The cursor holds the node it stands on and no
//! stack, so what it finds next is read from the family as it is then: the next sibling after the node's seat (`Vmo::place`) in the node's parent's set, else up.
//! A node's seat belongs to a position, not to a node. Each test pauses a walk (a budget of one unit a step) with the cursor on a node, changes the family, and
//! checks that every owner that mapped a node at the start is still visited. Each is mutation-checked (the PR says how): the rule it holds is one line, and each of
//! the three gives a different node's mapper to miss.
mod common;
use common::FakeMem;
use kcore::aspace::{AddressSpace, ChildMode, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::mapwalk::{MapperWalk, WalkStep};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use std::collections::BTreeSet;

const BASE: u64 = 0x10_0000_0000;
const PAGES: u64 = 4;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
    /// The spaces, kept alive (a dropped space would leave its mappings listed): `(owner, space)`.
    spaces: Vec<(u64, AddressSpace)>,
}

impl W {
    fn new() -> (W, VmoRef) {
        let mm = Mm {
            db: FrameDb::new(4000, 4000),
            mem: FakeMem::default(),
        };
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        vmos.reserve_one().unwrap();
        let root = vmos
            .create_in(&mut jobs, PAGES, job, vmos.host_uids(1))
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

    /// A child of `src` (`mode`), attached.
    fn child(&mut self, src: VmoRef, mode: ChildMode) -> VmoRef {
        self.vmos.reserve_n(2).unwrap();
        let c = self
            .vmos
            .child_prepare_as(
                &mut self.jobs,
                src.id,
                0,
                PAGES,
                self.job,
                mode,
                true,
                self.vmos.host_uids(2),
            )
            .unwrap();
        self.vmos
            .child_attach(&mut self.jobs, c.id, src.id, 0, PAGES, mode);
        c
    }

    /// A space of owner `owner` that maps `vmo` whole.
    fn map(&mut self, owner: u64, vmo: VmoRef) {
        let mut a = AddressSpace::new(PageTable::new(&mut self.mm).unwrap());
        a.set_owner_fresh(owner);
        a.map_region(&mut self.vmos, BASE, PAGES, vmo, 0, Perms::R)
            .unwrap();
        self.spaces.push((owner, a));
    }

    /// Step `walk` (a budget of 1) until it visits `owner`; the owners visited so far (the pause is right after that visit).
    fn until(&self, walk: &mut MapperWalk, owner: u64) -> BTreeSet<u64> {
        let mut seen = BTreeSet::new();
        for _ in 0..10_000 {
            match walk.next(&self.vmos) {
                WalkStep::Visit(v) => {
                    seen.insert(v.owner);
                    if v.owner == owner {
                        return seen;
                    }
                }
                WalkStep::NotYet => {}
                WalkStep::Done => break,
            }
        }
        panic!("owner {owner} was never visited: {seen:?}");
    }

    /// The owners the walk visits from here to its end.
    fn rest(&self, walk: &mut MapperWalk) -> BTreeSet<u64> {
        let mut seen = BTreeSet::new();
        while let Some(v) = walk.next_visit(&self.vmos) {
            seen.insert(v.owner);
        }
        seen
    }
}

fn set(v: &[u64]) -> BTreeSet<u64> {
    v.iter().copied().collect()
}

/// The cursor is in the subtree of a node a SNAPSHOT then puts a hidden node over: the hidden node takes the source's seat among its siblings, so the siblings
/// after the seat are still next. (With the hidden node's own seat, made after every sibling, the cursor climbs out of the source into the hidden node, whose
/// next sibling is none: the siblings the walk had not reached are never visited.)
#[test]
fn a_hidden_node_put_over_the_node_the_cursor_is_in_leaves_the_siblings_after_it_to_visit() {
    let (mut w, root) = W::new();
    let p: Vec<VmoRef> = (0..4).map(|_| w.child(root, ChildMode::Private)).collect();
    let g = w.child(p[1], ChildMode::Private);
    for (i, n) in p.iter().enumerate() {
        w.map(20 + i as u64, *n);
    }
    w.map(30, g);
    // (pre-order: root, p0, p1, g, p2, p3; paused on g)
    let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).with_budget(1);
    let before = w.until(&mut walk, 30);
    assert_eq!(before, set(&[20, 21, 30]));
    // (a SNAPSHOT of p1: a hidden node over it, in its seat)
    w.child(p[1], ChildMode::Snapshot);
    assert_eq!(w.vmos.audit_families(true), Ok(()));
    let after = w.rest(&mut walk);
    assert!(
        after.is_superset(&set(&[22, 23])),
        "the siblings after the source went unvisited: {after:?}"
    );
    assert_eq!(walk.restarts(), 0, "nothing the cursor stood on went");
}

/// The cursor is on the child of a hidden node whose other child then goes: the hidden node is merged into the child, which takes its seat. The child's seat
/// is the hidden node's, so the siblings after it are next. (With the child's own seat, made after those siblings, they are skipped.)
#[test]
fn a_child_merged_into_its_hidden_nodes_place_leaves_the_siblings_after_it_to_visit() {
    let (mut w, root) = W::new();
    let q = w.child(root, ChildMode::Private);
    let w1 = w.child(root, ChildMode::Private);
    let w2 = w.child(root, ChildMode::Private);
    // (a SNAPSHOT of q after the others: its child c is made after w2, so its own seat is after theirs; the hidden node over q has q's seat, before them)
    let c = w.child(q, ChildMode::Snapshot);
    w.map(40, c);
    w.map(41, w1);
    w.map(42, w2);
    let h = w.vmos.parent_of(q.id).expect("q hangs under a hidden node");
    assert!(w.vmos.is_hidden(h));
    // (pre-order: root, h, q, c, w1, w2; paused on c)
    let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).with_budget(1);
    let before = w.until(&mut walk, 40);
    assert_eq!(before, set(&[40]));
    // (q goes: no handle, no mapping; h has one child left and is merged into c)
    w.vmos.release(&mut w.mm, &mut w.jobs, q.id).unwrap();
    assert!(!w.vmos.is_hidden(w.vmos.parent_of(c.id).unwrap()));
    assert_eq!(w.vmos.parent_of(c.id), Some(root.id), "the merge happened");
    assert_eq!(w.vmos.audit_families(true), Ok(()));
    let after = w.rest(&mut walk);
    assert!(
        after.is_superset(&set(&[41, 42])),
        "the siblings after the merged child went unvisited: {after:?}"
    );
    assert_eq!(walk.restarts(), 0);
}

/// A cursor whose node has gone (freed, or its id naming another VMO now) goes on from the node's parent, to the siblings after its seat: nothing is visited
/// again, nothing is missed, and no restart is counted (a node put in the seat since the walk began shows the changed state). (A cursor that took the id for the node it stood on would go on from another VMO's seat.)
#[test]
fn a_cursor_whose_node_went_goes_on_from_its_parent() {
    for reissue in [false, true] {
        let (mut w, root) = W::new();
        let p: Vec<VmoRef> = (0..4).map(|_| w.child(root, ChildMode::Private)).collect();
        for (i, n) in p.iter().enumerate() {
            w.map(50 + i as u64, *n);
        }
        let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).with_budget(1);
        let before = w.until(&mut walk, 51);
        assert_eq!(before, set(&[50, 51]));
        if reissue {
            // (a node made in its place once places are made again: the same id, another uid)
            w.vmos.reissue_uid(p[1].id, u64::MAX - 5);
        } else {
            // (p1, the node the cursor stands on, goes: its space unmaps it first, the last holder is its creator's handle)
            let (_, sp) = &mut w.spaces[1];
            sp.unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE)
                .unwrap();
            w.vmos.release(&mut w.mm, &mut w.jobs, p[1].id).unwrap();
        }
        let after = w.rest(&mut walk);
        // (a node gone leaves its seat empty: the siblings after it. A node put in its place, the same id and seat with another uid, was made after the walk began
        // and shows the changed state: it is not walked, VID4 (the walk goes on after the seat), and no restart is counted either way)
        assert_eq!(after, set(&[52, 53]), "reissue: {reissue}");
        assert_eq!(walk.restarts(), 0, "no restart, reissue: {reissue}");
        assert!(walk.is_done());
    }
}

/// The cursor is on the child of a hidden node, and that child goes: the hidden node merges into the other child (which takes its seat), so the parent has gone
/// too. The walk goes on from the grandparent at the parent's seat, which finds the siblings after it; the merged child was walked before the cursor came and is not walked again (VID4). No restart.
#[test]
fn a_cursor_whose_node_and_parent_went_goes_on_from_the_grandparent() {
    let (mut w, root) = W::new();
    let q = w.child(root, ChildMode::Private);
    let w1 = w.child(root, ChildMode::Private);
    let w2 = w.child(root, ChildMode::Private);
    let c = w.child(q, ChildMode::Snapshot);
    w.map(43, q);
    w.map(40, c);
    w.map(41, w1);
    w.map(42, w2);
    // (pre-order: root, h, q, c, w1, w2; paused on c)
    let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).with_budget(1);
    let before = w.until(&mut walk, 40);
    assert_eq!(before, set(&[43, 40]));
    // (c goes: h has one child left and merges into q)
    let (_, sp) = &mut w.spaces[1];
    sp.unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE)
        .unwrap();
    w.vmos.release(&mut w.mm, &mut w.jobs, c.id).unwrap();
    assert_eq!(w.vmos.parent_of(q.id), Some(root.id), "the merge happened");
    assert_eq!(w.vmos.audit_families(true), Ok(()));
    let after = w.rest(&mut walk);
    assert_eq!(
        after,
        set(&[41, 42]),
        "q, which took h's seat, was walked before it (VID4: not walked again); then the siblings"
    );
    assert_eq!(walk.restarts(), 0, "no restart");
}

/// Only when the node and its anchor have both gone does the walk begin again from the VMO (counted), and it then visits what is left.
#[test]
fn a_cursor_with_no_ancestor_left_begins_again() {
    let (mut w, root) = W::new();
    let a = w.child(root, ChildMode::Private);
    let b = w.child(a, ChildMode::Private);
    let c = w.child(b, ChildMode::Private);
    let side = w.child(root, ChildMode::Private);
    w.map(71, a);
    w.map(72, b);
    w.map(73, c);
    w.map(70, side);
    let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).with_budget(1);
    let before = w.until(&mut walk, 73);
    assert_eq!(before, set(&[71, 72, 73]));
    for (i, n) in [(2usize, c), (1, b), (0, a)] {
        let (_, sp) = &mut w.spaces[i];
        sp.unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE)
            .unwrap();
        w.vmos.release(&mut w.mm, &mut w.jobs, n.id).unwrap();
    }
    assert_eq!(w.vmos.audit_families(true), Ok(()));
    let after = w.rest(&mut walk);
    assert_eq!(after, set(&[70]));
    assert_eq!(walk.restarts(), 1);
}

/// The cursor stands on a hidden node H (none of its children visited) and one of H's children goes: H merges into the other, which takes H's seat. The walk goes
/// on from H's parent at H's seat and finds the survivor: its owner is visited, and the recovery is counted (the survivor that took the seat was not walked, and is).
#[test]
fn a_cursor_on_a_hidden_node_that_merges_finds_the_child_that_took_its_seat() {
    let (mut w, root) = W::new();
    let q = w.child(root, ChildMode::Private);
    let w1 = w.child(root, ChildMode::Private);
    let c = w.child(q, ChildMode::Snapshot);
    w.map(50, root);
    w.map(43, q);
    w.map(40, c);
    w.map(41, w1);
    let h = w.vmos.parent_of(q.id).expect("a hidden node over q");
    assert!(w.vmos.is_hidden(h));
    // (pre-order: root, h, q, c, w1; the walk is paused on h: the root's owner is visited, then the cursor enters h, which has no mapping)
    let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).with_budget(1);
    let before = w.until(&mut walk, 50);
    assert_eq!(before, set(&[50]));
    assert_eq!(
        walk.next(&w.vmos),
        WalkStep::NotYet,
        "the cursor is on h now"
    );
    let (_, sp) = &mut w.spaces[2];
    sp.unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE)
        .unwrap();
    w.vmos.release(&mut w.mm, &mut w.jobs, c.id).unwrap();
    assert_eq!(w.vmos.parent_of(q.id), Some(root.id), "h merged into q");
    let after = w.rest(&mut walk);
    assert!(
        after.contains(&43),
        "the child that took h's seat was missed: {after:?}"
    );
    assert!(after.contains(&41));
    assert_eq!(
        walk.restarts(),
        0,
        "no restart: the survivor is simply walked"
    );
}

/// A node the cursor stands on dies after every visit (the fork-and-exit churn): the walk still ends, visits every owner once, and counts no restart.
#[test]
fn a_walk_whose_cursor_node_dies_after_every_visit_ends_without_a_restart() {
    let (mut w, root) = W::new();
    let n = 24u64;
    let kids: Vec<VmoRef> = (0..n).map(|_| w.child(root, ChildMode::Private)).collect();
    for (i, k) in kids.iter().enumerate() {
        w.map(100 + i as u64, *k);
    }
    let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).with_budget(1);
    let mut seen = Vec::new();
    for _ in 0..10_000 {
        match walk.next(&w.vmos) {
            WalkStep::Visit(v) => {
                seen.push(v.owner);
                let i = (v.owner - 100) as usize;
                let (_, sp) = &mut w.spaces[i];
                sp.unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE)
                    .unwrap();
                w.vmos.release(&mut w.mm, &mut w.jobs, kids[i].id).unwrap();
            }
            WalkStep::NotYet => {}
            WalkStep::Done => break,
        }
    }
    assert_eq!(seen, (100..100 + n).collect::<Vec<_>>());
    assert_eq!(walk.restarts(), 0);
}

/// OD285 (5): a copy-log entry names a node a fault or a write was made in, and **a logged node is never hidden**: a SNAPSHOT puts a new hidden node above its
/// source, the source keeps its id, and a merge folds the hidden node into its child, so the node an entry names is the same node, live and not hidden, through
/// every SNAPSHOT and merge. Checked by `audit_families` (which looks at each entry) after each step; that the audit refuses such an entry is `aspace.rs`'s own unit test.
#[test]
fn a_logged_node_is_never_hidden_through_snapshots_and_merges() {
    use kcore::aspace::Access;
    let (mut w, root) = W::new();
    let c = w.child(root, ChildMode::Private);
    // (the child's pages are the root's: a write to the root's page that the child shows is logged in the root; mapped RW for the writer)
    let mut writer = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    writer.set_owner_fresh(60);
    writer
        .map_region(&mut w.vmos, BASE, PAGES, root, 0, Perms::RW)
        .unwrap();
    let mut reader = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    reader.set_owner_fresh(61);
    reader
        .map_region(&mut w.vmos, BASE, PAGES, c, 0, Perms::R)
        .unwrap();
    reader
        .handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Read)
        .unwrap();
    w.vmos.set_logger(7);
    writer
        .handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Write)
        .unwrap();
    let logged = w.vmos.copy_entries();
    assert_eq!(logged.len(), 1, "the write was logged");
    let node = logged[0].node;
    let check = |w: &W, step: &str| {
        assert_eq!(w.vmos.audit_families(true), Ok(()), "{step}");
        for e in w.vmos.copy_entries() {
            assert_eq!(w.vmos.uid(e.node), Some(e.uid), "{step}: the node went");
            assert!(!w.vmos.is_hidden(e.node), "{step}: a logged node is hidden");
        }
    };
    check(&w, "logged");
    // (SNAPSHOTs of the logged node, of its child and of the new children: hidden nodes above each, then the snapshots go and the hidden nodes merge)
    let s1 = w.child(root, ChildMode::Snapshot);
    check(&w, "a SNAPSHOT of the logged node");
    let s2 = w.child(c, ChildMode::Snapshot);
    check(&w, "a SNAPSHOT of its child");
    w.vmos.release(&mut w.mm, &mut w.jobs, s1.id).unwrap();
    check(&w, "the first SNAPSHOT released (its hidden node merges)");
    w.vmos.release(&mut w.mm, &mut w.jobs, s2.id).unwrap();
    check(&w, "the second SNAPSHOT released");
    assert_eq!(
        w.vmos.copy_entries()[0].node,
        node,
        "the entry names its node still"
    );
}

/// One tree of the adversary (VID4, OD418 (3)): under a node `s` of the root, a SNAPSHOT child `y` (a hidden node `G` over `s` and `y`), then a SNAPSHOT child `c` of `s`
/// (a hidden node `P` over `s` and `c`, in `s`'s seat in `G`). Pre-order: `G`, `P`, `s`, `c`, `y`. `a`, `b` and `cc` are the owners of `s`, `y` and `c`.
struct Trio {
    y: VmoRef,
    c: VmoRef,
    owners: (u64, u64, u64),
}

/// The adversary kills `y` (the hidden node over `s` and `y` merges into `P`) and then `c`, the node the cursor stands on (`P` merges into `s`): the cursor's node, its
/// parent `P` and its grandparent `G` are all gone, so the walk must begin again from the root.
fn kill_under_the_cursor(w: &mut W, t: &Trio, idx: (usize, usize)) {
    for (i, n) in [(idx.0, t.y), (idx.1, t.c)] {
        let (_, sp) = &mut w.spaces[i];
        sp.unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE)
            .unwrap();
        w.vmos.release(&mut w.mm, &mut w.jobs, n.id).unwrap();
    }
}

fn trio(w: &mut W, root: VmoRef, base_owner: u64) -> Trio {
    let s = w.child(root, ChildMode::Private);
    let y = w.child(s, ChildMode::Snapshot);
    // (a write to `s`, so that the second SNAPSHOT puts a hidden node of its own over it)
    w.vmos.write(&mut w.mm, &mut w.jobs, s.id, 0, &[1]).unwrap();
    let c = w.child(s, ChildMode::Snapshot);
    let owners = (base_owner, base_owner + 1, base_owner + 2);
    w.map(owners.0, s);
    w.map(owners.1, y);
    w.map(owners.2, c);
    Trio { y, c, owners }
}

/// The walk's cursor, its node and both its anchors gone again and again: after two restarts from the VMO the walk goes by the scan of the family's slots, which no
/// change moves, so it ends with every owner that maps a live node visited, whatever the adversary does next, and its work is linear in the family: at two sizes
/// (`fill` mapped children of the root, 40 and 160) the work of the whole walk grows in proportion, not with the restarts it would have taken.
/// Mutation (by hand): never switch to the scan (`RESTARTS_BEFORE_ONE_HOLD` high in `MapperWalk::next_node`) and the walk restarts a third time.
#[test]
fn a_walk_restarted_twice_from_the_vmo_goes_by_the_slots_and_ends_with_every_owner() {
    let mut works = Vec::new();
    for fill in [40u64, 160] {
        let (mut w, root) = W::new();
        let t1 = trio(&mut w, root, 10);
        let t2 = trio(&mut w, root, 20);
        let t3 = trio(&mut w, root, 30);
        let filler: Vec<VmoRef> = (0..fill)
            .map(|_| w.child(root, ChildMode::Private))
            .collect();
        for (i, n) in filler.iter().enumerate() {
            w.map(1000 + i as u64, *n);
        }
        let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).with_budget(1);
        let mut seen = w.until(&mut walk, t1.owners.2);
        // (spaces: 3 for each trio in order s, y, c: indices 0,1,2 for t1, 3,4,5 for t2, 6,7,8 for t3)
        kill_under_the_cursor(&mut w, &t1, (1, 2));
        assert_eq!(w.vmos.audit_families(true), Ok(()));
        seen.extend(w.until(&mut walk, t2.owners.2));
        assert_eq!(walk.restarts(), 1, "the first restart from the VMO");
        assert!(!walk.is_scanning());
        kill_under_the_cursor(&mut w, &t2, (4, 5));
        assert_eq!(w.vmos.audit_families(true), Ok(()));
        seen.extend(w.rest(&mut walk));
        assert_eq!(walk.restarts(), 2, "the second restart, then the slots");
        assert!(
            walk.is_scanning(),
            "the walk goes by the slots after two restarts"
        );
        assert!(walk.is_done());
        // (everything that maps a live node: the owners of what the adversary left, and the filler)
        let mut live: BTreeSet<u64> = set(&[
            t1.owners.0,
            t2.owners.0,
            t3.owners.0,
            t3.owners.1,
            t3.owners.2,
        ]);
        live.extend((0..fill).map(|i| 1000 + i));
        assert!(
            live.is_subset(&seen),
            "missed: {:?}",
            live.difference(&seen).collect::<Vec<_>>()
        );
        works.push(walk.work());
    }
    // (a walk four times the size does about four times the work: the passes before the scan are bounded by the restarts, the scan by the slots and their links)
    assert!(
        works[1] < works[0] * 6,
        "the work grew faster than the family: {works:?}"
    );
}
