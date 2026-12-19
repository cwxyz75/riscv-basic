//! VID4 (OD418 (3), KW1): the climb up a copy-on-write chain is sliced, and what a slice may not do is miss a change made between two of them. A deterministic
//! interleaving harness: a walk up a chain of 300 is stopped after each slice (`WALK_BUDGET` = 128 links), **one mover** changes the family at every position in
//! it, and the walk goes on; the answer must be what an unsliced climb says of the family as the mover left it. The family's shape counter is what makes that
//! so (the walk resumes from its cursor only if the shape did not move), and a debug build also compares every resumed walk with a fresh one, so a change that was
//! not counted fails twice.
//!
//! Part 1, the chain walk, with a mover that changes what the walk passed or stands on: a **COW insert** in a node the walk has passed (`Vmos::write`); a
//! **decommit** of such a node's page (an explicit hole); a **SNAPSHOT** of a node on the chain; a **merge** (the close of a hidden node's other child, which folds
//! it into the one that is left: every position of a chain of hidden nodes, the one the cursor stands on included).
//! Part 2, the takeover scan (a write that takes over an inherited frame looks at the hidden node's 300 children a slice at a time, with what the climb found held
//! meanwhile): a **new reader** of the frame (a SNAPSHOT of the node's other child), a **swap-out** of the frame, a **decommit** of it.
//! Part 3, a family that keeps changing: after two restarts the walk finishes in one hold, and a step cap makes a walk that never would fail.
//!
//! Mutation checks (run by hand, results in the PR): take the shape bump out of each mover's helper in `kcore/src/aspace.rs` (`PageMap::changed`, `place`,
//! `end_slot`, the `parent`/`inherit` compare of `VmoMut`), and set `RESTARTS_BEFORE_ONE_HOLD` high.
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, FaultError, Resume, Shows, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::mapwalk::WALK_BUDGET;
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const PAGE: u64 = 4096;
const BASE: u64 = 0x10_0000_0000;
/// The chain's length: three slices of the budget.
const N: usize = 300;
/// The slice boundaries a mover is tried after (the first and the second slice's end).
const STOPS: [u64; 2] = [1, 2];

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
}

impl W {
    fn new() -> W {
        let mm = Mm {
            db: FrameDb::new(4000, 60_000),
            mem: FakeMem::default(),
        };
        let jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        W {
            mm,
            vmos: Vmos::new(),
            jobs,
            job,
        }
    }

    fn root(&mut self, pages: u64) -> VmoRef {
        self.vmos.reserve_one().unwrap();
        self.vmos
            .create_in(&mut self.jobs, pages, self.job, self.vmos.host_uids(1))
            .unwrap()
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

    fn write(&mut self, v: VmoRef, page: u64, byte: u8) {
        self.vmos
            .write(&mut self.mm, &mut self.jobs, v.id, page * PAGE, &[byte])
            .unwrap();
    }

    fn byte(&mut self, v: VmoRef, page: u64) -> u8 {
        let mut b = [0u8; 1];
        self.vmos
            .read(&mut self.mm, v.id, page * PAGE, &mut b)
            .unwrap();
        b[0]
    }
}

/// A private chain: the root (page 0 written) and `N` children, each of the one before. `nodes[0]` is the root, `nodes[N]` the bottom.
fn private_chain() -> (W, Vec<VmoRef>) {
    let mut w = W::new();
    let root = w.root(4);
    w.write(root, 0, 7);
    let mut nodes = vec![root];
    for _ in 0..N {
        let c = w.child(*nodes.last().unwrap(), 4, ChildMode::Private);
        nodes.push(c);
    }
    (w, nodes)
}

/// A chain of hidden nodes: each step writes the current node and takes a SNAPSHOT of it, and the node the step started from stays as the leaf
/// beside its hidden node. `leaves[i]` is the node step `i` started from; the bottom is the last child. A mover that closes `leaves[i]` folds its hidden node away.
fn hidden_chain(strip: bool) -> (W, Vec<VmoRef>, VmoRef) {
    let mut w = W::new();
    let root = w.root(4);
    w.write(root, 0, 7);
    let mut leaves = Vec::new();
    let mut cur = root;
    for i in 0..N {
        w.write(cur, 1, i as u8);
        let next = w.child(cur, 4, ChildMode::Snapshot);
        leaves.push(cur);
        cur = next;
    }
    if strip {
        // (the hidden nodes of every step but the first give up what they hold: a merge that folds one has no entry to move, and only the structure tells)
        for leaf in &leaves[1..] {
            let hidden = w.vmos.parent_of(leaf.id).unwrap();
            w.vmos
                .decommit(&mut w.mm, &mut w.jobs, hidden, 1, 1)
                .unwrap();
        }
    }
    (w, leaves, cur)
}

/// Run the walk for `page` of `bottom` to `stop` slices, apply `mover`, and finish it a slice at a time: `(answer, restarts, slices)`.
fn walk(w: &mut W, bottom: VmoRef, stop: u64, mover: &mut dyn FnMut(&mut W)) -> (Shows, u8, u64) {
    let mut rs = Resume::NEW;
    let mut slices = 0u64;
    let mut moved = false;
    loop {
        slices += 1;
        assert!(slices < 32, "a walk that does not end");
        match w.vmos.shows_step(bottom.id, 0, &mut rs) {
            Some(a) => return (a, rs.restarts(), slices),
            None => {
                if slices == stop && !moved {
                    moved = true;
                    mover(w);
                }
            }
        }
    }
}

#[test]
fn a_walk_with_no_change_between_its_slices_goes_on_from_its_cursor() {
    let (mut w, nodes) = private_chain();
    let bottom = *nodes.last().unwrap();
    let (a, restarts, slices) = walk(&mut w, bottom, 1, &mut |_| {});
    assert_eq!(
        slices,
        (N as u64) / WALK_BUDGET + 1,
        "{N} links in slices of {WALK_BUDGET}"
    );
    assert_eq!(restarts, 0);
    assert_eq!(a, w.vmos.shows(bottom.id, 0));
    assert!(
        matches!(a, Shows::Frame(_, false)),
        "the root's page, inherited: {a:?}"
    );
    // (a debug build compared the resumed walk with a fresh one at its end: no assertion fired)
}

/// The depths (links from the bottom) a mover is tried at: the walk has passed `0 ..= 128 * stop`, and stands at `128 * stop`.
fn depths(stop: u64) -> Vec<usize> {
    let cursor = (WALK_BUDGET * stop) as usize;
    let mut v = vec![
        0,
        1,
        2,
        63,
        cursor - 2,
        cursor - 1,
        cursor,
        cursor + 1,
        cursor + 2,
        N - 1,
    ];
    v.retain(|&d| d < N);
    v.sort_unstable();
    v.dedup();
    v
}

#[test]
fn a_cow_insert_in_a_node_the_walk_passed_is_seen() {
    for stop in STOPS {
        for d in depths(stop) {
            let (mut w, nodes) = private_chain();
            let bottom = *nodes.last().unwrap();
            let node = nodes[N - d];
            let (a, _, _) = walk(&mut w, bottom, stop, &mut |w| w.write(node, 0, 9));
            assert_eq!(a, w.vmos.shows(bottom.id, 0), "stop {stop}, depth {d}");
            assert_eq!(
                w.byte(bottom, 0),
                9,
                "stop {stop}, depth {d}: the insert is what the bottom reads"
            );
        }
    }
}

#[test]
fn a_decommit_of_a_node_the_walk_passed_is_seen() {
    for stop in STOPS {
        for d in depths(stop) {
            let (mut w, nodes) = private_chain();
            let bottom = *nodes.last().unwrap();
            let node = nodes[N - d];
            let (a, _, _) = walk(&mut w, bottom, stop, &mut |w| {
                // (the node has nothing of its own for page 0, and inherits it: a decommit makes the page an explicit hole)
                w.vmos
                    .decommit(&mut w.mm, &mut w.jobs, node.id, 0, 1)
                    .unwrap();
            });
            assert_eq!(a, w.vmos.shows(bottom.id, 0), "stop {stop}, depth {d}");
            assert_eq!(
                a,
                Shows::Hole,
                "stop {stop}, depth {d}: the hole is what the bottom sees"
            );
        }
    }
}

/// A shrink of a node on the chain cuts the window it inherits through (`inherit`): the walk that passed it, or stands on it, goes by the new window. The bottom is
/// the node shrunk here (a leaf: a node with children cannot be), at every slice boundary, and what the walk says must be what a fresh one says of the shrunk node.
/// The one mover that changes nothing but a link or window (no node made or freed, no entry changed): the mutation that leaves out the `note_changed` of `Vmo::set_inherit` in the
/// shrink fails it.
#[test]
fn a_shrink_of_the_bottom_that_cuts_its_window_is_seen() {
    for stop in STOPS {
        let (mut w, nodes) = private_chain();
        let bottom = *nodes.last().unwrap();
        let (a, _, _) = walk(&mut w, bottom, stop, &mut |w| {
            w.vmos.set_resizable(bottom.id);
            w.vmos
                .set_size(&mut w.mm, &mut w.jobs, bottom.id, 0)
                .unwrap();
        });
        assert_eq!(a, w.vmos.shows(bottom.id, 0), "stop {stop}");
        assert!(
            !matches!(a, Shows::Frame(..)),
            "stop {stop}: page 0 is past the shrunk end, not the root's frame: {a:?}"
        );
    }
}

/// A regression test of the structure, not a check of the shape counter: a SNAPSHOT changes nothing the walk has passed (the hidden node it makes takes the entries the
/// node had, none of which the walk saw, and is the node's new parent, above the cursor or on it), so the walk is right with or without a count (it survives
/// the mutation that never bumps the shape).
#[test]
fn a_snapshot_of_a_node_on_the_chain_is_seen() {
    for stop in STOPS {
        for d in depths(stop) {
            let (mut w, nodes) = private_chain();
            let bottom = *nodes.last().unwrap();
            let node = nodes[N - d];
            let before = w.vmos.count();
            let (a, _, _) = walk(&mut w, bottom, stop, &mut |w| {
                // (a hidden node between the node and its parent, which takes its entries; the node and the snapshot hang under it)
                w.write(node, 1, 3);
                let _ = w.child(node, 4, ChildMode::Snapshot);
            });
            assert!(w.vmos.count() > before, "the snapshot was made");
            assert_eq!(a, w.vmos.shows(bottom.id, 0), "stop {stop}, depth {d}");
        }
    }
}

/// Every position: the hidden node of step `i` is `N - i` links above the bottom; the cursor stands on one of them at each stop. With `strip`, the folded node holds
/// nothing to move.
fn merges(strip: bool) {
    for stop in STOPS {
        for d in depths(stop) {
            if d == 0 || d >= N - 1 {
                continue;
            }
            let (mut w, leaves, bottom) = hidden_chain(strip);
            let leaf = leaves[N - d];
            let before = w.vmos.count();
            let (a, _, _) = walk(&mut w, bottom, stop, &mut |w| {
                w.vmos.release(&mut w.mm, &mut w.jobs, leaf.id).unwrap();
            });
            assert!(
                w.vmos.count() < before,
                "stop {stop}, depth {d}: the close left a hidden node with one child, and it was folded"
            );
            assert_eq!(a, w.vmos.shows(bottom.id, 0), "stop {stop}, depth {d}");
            assert!(
                matches!(a, Shows::Frame(..)),
                "stop {stop}, depth {d}: {a:?}"
            );
        }
    }
}

#[test]
fn a_merge_that_folds_a_hidden_node_of_the_chain_away_is_seen() {
    merges(false);
}

#[test]
fn a_merge_that_moves_no_entry_is_seen_too() {
    merges(true);
}

#[test]
fn a_family_that_keeps_changing_finishes_in_one_hold_after_two_restarts() {
    let (mut w, nodes) = private_chain();
    let bottom = *nodes.last().unwrap();
    let mut rs = Resume::NEW;
    let mut slices = 0u64;
    let answer = loop {
        slices += 1;
        // (the step cap: a walk that restarts without end does not get here)
        assert!(
            slices <= 6,
            "{slices} slices: the walk keeps restarting; it is to hold after {} restarts",
            rs.restarts()
        );
        match w.vmos.shows_step(bottom.id, 0, &mut rs) {
            Some(a) => break a,
            None => {
                // (every slice ends with a change behind the cursor: a node made)
                let _ = w.child(bottom, 4, ChildMode::Private);
            }
        }
    };
    assert_eq!(rs.restarts(), 2);
    assert_eq!(
        slices, 3,
        "slice; restart 1 and a slice; restart 2 and the hold"
    );
    assert_eq!(answer, w.vmos.shows(bottom.id, 0));
}

/// Part 2: a hidden node `H` with the page 0 frame, a node `R` under it that is about to write it, and 300 other children, each with a page 0 of its own (so that the
/// takeover is allowed when nobody else reads it). `R` is mapped at `BASE`.
struct Scan {
    w: W,
    space: AddressSpace,
    r: VmoRef,
    hidden: u64,
    others: Vec<VmoRef>,
}

fn scan_family() -> Scan {
    let mut w = W::new();
    let r = w.root(2);
    w.write(r, 0, 7);
    let first = w.child(r, 2, ChildMode::Snapshot);
    let mut others = vec![first];
    for _ in 1..N {
        // (R has nothing of its own now: the snapshot hangs under the same hidden node)
        let c = w.child(r, 2, ChildMode::Snapshot);
        others.push(c);
    }
    for &c in &others {
        w.write(c, 0, 1);
    }
    let hidden = w.vmos.parent_of(r.id).unwrap();
    let mut space = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    space.set_owner_fresh(10);
    space
        .map_region(&mut w.vmos, BASE, 2, r, 0, Perms::RW)
        .unwrap();
    Scan {
        w,
        space,
        r,
        hidden,
        others,
    }
}

/// The write fault of `R`'s page 0, a slice at a time, with `mover` after the first slice: how it ended (`Ok` or the error).
fn scan_fault(s: &mut Scan, mover: &mut dyn FnMut(&mut Scan)) -> Result<(), FaultError> {
    let mut rs = Resume::NEW;
    let mut slices = 0u64;
    let mut moved = false;
    loop {
        slices += 1;
        assert!(slices < 32, "a fault that does not end");
        let (w, space) = (&mut s.w, &mut s.space);
        match space.handle_fault_sliced(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE,
            Access::Write,
            &mut rs,
        ) {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {
                if !moved {
                    moved = true;
                    mover(s);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// The same family with the mover done first, the fault in one hold: what the sliced fault must end as.
fn control(mover: &mut dyn FnMut(&mut Scan)) -> (Result<(), FaultError>, Scan) {
    let mut s = scan_family();
    mover(&mut s);
    let (w, space) = (&mut s.w, &mut s.space);
    let r = space
        .handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Write)
        .map(|_| ());
    (r, s)
}

/// A regression test of the structure, not a check of the shape counter: a child's seat in its parent's set is its uid, which is never reused and only grows, so
/// a child made between two slices is always past the scan's cursor and the scan meets it either way (it survives the mutation that never bumps the shape).
#[test]
fn a_fault_that_scans_the_children_a_slice_at_a_time_misses_no_new_reader() {
    let mut mover = |s: &mut Scan| {
        // (a new child that reads page 0 through the hidden node: it must see 7, whatever R writes)
        let c = s.w.child(s.r, 2, ChildMode::Snapshot);
        s.others.push(c);
    };
    let mut s = scan_family();
    let before = s.w.vmos.count();
    let r = scan_fault(&mut s, &mut mover);
    assert!(
        s.w.vmos.count() > before,
        "the mover ran between two slices"
    );
    let (want, _) = control(&mut mover);
    assert_eq!(r, want);
    let reader = *s.others.last().unwrap();
    s.w.write(s.r, 0, 9);
    assert_eq!(s.w.byte(s.r, 0), 9);
    assert_eq!(
        s.w.byte(reader, 0),
        7,
        "the new reader still sees the old byte: the frame was copied, not taken over"
    );
}

#[test]
fn a_fault_that_scans_the_children_a_slice_at_a_time_sees_a_swap_out_of_the_frame() {
    let mut mover = |s: &mut Scan| {
        let hidden = s.hidden;
        let pfn =
            s.w.vmos
                .swap_out_page(hidden, 0, 5, &|f| s.w.mm.db.is_pinned(f))
                .expect("the frame of the hidden node goes out");
        s.w.mm.db.dec(pfn).unwrap();
    };
    let mut s = scan_family();
    let r = scan_fault(&mut s, &mut mover);
    let (want, _) = control(&mut mover);
    // (the uids of the two worlds differ: the need's page is what is compared)
    let page = |r: &Result<(), FaultError>| match r {
        Err(FaultError::NeedPager(n)) => Some((n.pager, n.page)),
        _ => None,
    };
    assert_eq!(page(&r), page(&want));
    assert!(page(&r).is_some(), "{r:?}: a page out on swap is asked for");
}

#[test]
fn a_fault_that_scans_the_children_a_slice_at_a_time_sees_a_decommit_of_the_frame() {
    let mut mover = |s: &mut Scan| {
        let hidden = s.hidden;
        s.w.vmos
            .decommit(&mut s.w.mm, &mut s.w.jobs, hidden, 0, 1)
            .unwrap();
    };
    let mut s = scan_family();
    let r = scan_fault(&mut s, &mut mover);
    let (want, mut c) = control(&mut mover);
    assert_eq!(r, want);
    assert_eq!(s.w.byte(s.r, 0), c.w.byte(c.r, 0));
    s.w.mm.db.audit().unwrap();
}

/// VID4 (review M1): the fault's slices end the family's section between them (`MemAccess::end`; the kernel's session goes on with a section of the same family that is
/// still open, so a loop that only asks again holds the lock throughout). `Gapped` counts sections asked for while one was open: the takeover scan's slices make
/// no such ask, and both forms of the fault (`handle_fault_mapped_in`, `handle_fault_flushed_in`) end a section for each slice but the last.
#[test]
fn the_faults_slices_end_the_section_between_them() {
    for flushed in [false, true] {
        let mut s = scan_family();
        let (w, space) = (&mut s.w, &mut s.space);
        let mut mem = kcore::vmofam::Gapped::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let r = if flushed {
            space
                .handle_fault_flushed_in(&mut mem, BASE, Access::Write, &mut |_| {})
                .map(|_| ())
        } else {
            space
                .handle_fault_mapped_in(&mut mem, BASE, Access::Write)
                .map(|_| ())
        };
        r.unwrap();
        assert_eq!(mem.held_over, 0, "flushed: {flushed}");
        assert!(
            mem.ends >= 2,
            "the 300 children are three slices: the sections ended between them ({} ends), flushed: {flushed}",
            mem.ends
        );
    }
}

/// VID4 (review S1): freeing a chain (`Vmos::release`) is not a climb of a lookup and is one hold, with no depth limit: every handle but the bottom's closed, and the
/// bottom's close frees all 300 nodes (a node freed a step, the object quota the bound; KW1 names it).
#[test]
fn closing_the_bottom_of_a_chain_frees_every_node_with_no_depth_limit() {
    let (mut w, nodes) = private_chain();
    for n in &nodes[..N] {
        w.vmos.release(&mut w.mm, &mut w.jobs, n.id).unwrap();
    }
    assert_eq!(w.vmos.count(), N + 1, "each node is held by its child");
    w.vmos.release(&mut w.mm, &mut w.jobs, nodes[N].id).unwrap();
    assert_eq!(w.vmos.count(), 0, "the bottom's close frees the chain");
}

/// VID4 (review S2): the restarts are counted for each page of a read, not for the whole read. A family that changes after every slice makes the first page's climb
/// start over twice and finish in one hold (three slices); the second and third pages' are three slices each, not one hold each from the start (nine slices in all).
/// Mutation (by hand): leave `at.rs` as it is between pages in `read_step`, and the later pages take one slice each.
#[test]
fn a_read_counts_its_restarts_for_each_page() {
    let (mut w, nodes) = private_chain();
    let bottom = *nodes.last().unwrap();
    let mut at = kcore::aspace::ReadAt::NEW;
    let mut buf = vec![0xffu8; 3 * PAGE as usize];
    let mut slices = 0u32;
    loop {
        slices += 1;
        assert!(slices < 64, "a read that does not end");
        if w.vmos
            .read_step(&mut w.mm, bottom.id, 0, &mut buf, &mut at)
            .unwrap()
        {
            break;
        }
        // (a change behind the cursor after every slice that did not end the read: a node made)
        let _ = w.child(bottom, 4, ChildMode::Private);
    }
    assert_eq!(slices, 9, "three slices for each of the three pages");
    assert_eq!(buf[0], 7, "page 0 is the root's");
    assert!(buf[PAGE as usize..].iter().all(|&b| b == 0));
}

/// VID4 (review S5): the other sliced walks of the primitive meet the same movers: a **read** (`read_step`) and the fork's **gap look** (`uncommitted_prefix_step`)
/// stopped after each of the first two slices, a COW insert in a node the walk passed, and the answer is what a fresh walk says of the family as it was left.
#[test]
fn a_sliced_read_and_a_gap_look_see_a_change_made_between_slices() {
    for stop in STOPS {
        for d in depths(stop) {
            // the read
            let (mut w, nodes) = private_chain();
            let bottom = *nodes.last().unwrap();
            let node = nodes[N - d];
            let mut at = kcore::aspace::ReadAt::NEW;
            let mut buf = [0u8; 4];
            let mut slices = 0u64;
            loop {
                slices += 1;
                if w.vmos
                    .read_step(&mut w.mm, bottom.id, 0, &mut buf, &mut at)
                    .unwrap()
                {
                    break;
                }
                if slices == stop {
                    w.write(node, 0, 9);
                }
            }
            assert_eq!(buf[0], 9, "the read: stop {stop}, depth {d}");
            assert_eq!(buf[0], w.byte(bottom, 0));
            // the gap look at pages 1 and 2: the chain has nothing there until the mover writes page 1 of a node the walk passed
            let (mut w, nodes) = private_chain();
            let bottom = *nodes.last().unwrap();
            let node = nodes[N - d];
            let mut rs = Resume::NEW;
            let mut slices = 0u64;
            let gap = loop {
                slices += 1;
                if let Some(g) = w.vmos.uncommitted_prefix_step(bottom.id, 1, 2, &mut rs) {
                    break g;
                }
                if slices == stop {
                    w.write(node, 1, 9);
                }
            };
            assert_eq!(
                gap, 0,
                "the gap look sees page 1 held: stop {stop}, depth {d}"
            );
            assert_eq!(
                gap,
                w.vmos.uncommitted_prefix(bottom.id, 1, 2),
                "the gap look: stop {stop}, depth {d}"
            );
        }
    }
}
