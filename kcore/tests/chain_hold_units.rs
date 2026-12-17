//! VID4 (OD418 (3), KW1, the plan/apply split): what the largest hold of the family's lock costs, **measured on the largest single section** (`Gapped::most_in_a_section`: the
//! climbing and scanning units, `HOLD_UNITS`, between a section's open and its end), for a write, a commit and a takeover driven the way the kernel drives them (`write_step`,
//! `commit_step`: the plan sliced, the section ended between slices, the apply in the section where the plan ended). **The bound does not grow with the chain's depth or with the
//! hidden node's children**: a section does at most `WALK_BUDGET` units (the plan's share) and the apply none, at depth 10 and at depth 1000, with 30 and with 300 children.
//! The work itself is still done (the sum of the sections is at least the pages times the links), in more sections the deeper the chain.
//!
//! The counter is the process's, so the tests of this file take turns (`TURN`). Mutation checks (run by hand, results in the PR): put a climb back in the apply (`page_make`'s
//! caller climbs: `plan_make` calls `lookup_hit`) and the depth-1000 bound fails.
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, PlanAt, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::mapwalk::WALK_BUDGET;
use kcore::vmofam::{Gapped, MemAccess};
use kcore::Mm;

const PAGE: usize = 4096;
/// The pages of the VMOs of this file: a commit of 1024 pages is the largest `vmo_commit` takes (`MAX_COMMIT_PAGES`).
const PAGES: u64 = 1024;

/// The counter is the process's: the tests of this file take turns.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct World {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
}

impl World {
    fn new() -> World {
        let jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        World {
            mm: Mm {
                db: FrameDb::new(8000, 60_000),
                mem: FakeMem::default(),
            },
            vmos: Vmos::new(),
            jobs,
            job,
        }
    }
    fn root(&mut self) -> VmoRef {
        self.vmos.reserve_one().unwrap();
        self.vmos
            .create_in(&mut self.jobs, PAGES, self.job, self.vmos.host_uids(1))
            .unwrap()
    }
    fn child(&mut self, src: VmoRef, mode: ChildMode) -> VmoRef {
        self.vmos.reserve_n(2).unwrap();
        let c = self
            .vmos
            .child_prepare(
                &mut self.jobs,
                src.id,
                0,
                PAGES,
                self.job,
                mode,
                self.vmos.host_uids(2),
            )
            .unwrap();
        self.vmos
            .child_attach(&mut self.jobs, c.id, src.id, 0, PAGES, mode);
        c
    }
    /// A private chain of `depth` links under a root that holds `PAGES` pages; the VMO at the bottom.
    fn chain(&mut self, depth: usize) -> VmoRef {
        let root = self.root();
        let mut bottom = root;
        for _ in 0..depth {
            bottom = self.child(bottom, ChildMode::Private);
        }
        bottom
    }
}

/// What a sliced call did: the sections it ended, the units of its largest section, and the units in all.
#[derive(Debug)]
struct Cost {
    sections: u32,
    most: u64,
    total: u64,
}

fn units() -> u64 {
    kcore::aspace::HOLD_UNITS.load(std::sync::atomic::Ordering::Relaxed)
}

/// `vmo_write` of `pages` pages from page 0 of `id`, sliced as the kernel does it.
fn write_cost(w: &mut World, id: VmoRef, pages: usize) -> Cost {
    let data = vec![1u8; pages * PAGE];
    let before = units();
    let mut mem = Gapped::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let mut at = PlanAt::NEW;
    loop {
        let f = mem.fam(id);
        if f.vmos
            .write_step(f.mm, f.jobs, id.id, 0, &data, &mut at)
            .unwrap()
        {
            break;
        }
        mem.end();
    }
    mem.end();
    assert_eq!(mem.held_over, 0, "a slice that did not end its section");
    Cost {
        sections: mem.ends,
        most: mem.most_in_a_section,
        total: units() - before,
    }
}

/// `vmo_commit` of `pages` pages from page 0 of `id`, sliced as the kernel does it.
fn commit_cost(w: &mut World, id: VmoRef, pages: u64) -> Cost {
    let before = units();
    let mut mem = Gapped::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let mut at = PlanAt::NEW;
    loop {
        let f = mem.fam(id);
        if f.vmos
            .commit_step(f.mm, f.jobs, id.id, (0, pages), false, &mut at)
            .unwrap()
        {
            break;
        }
        mem.end();
    }
    mem.end();
    assert_eq!(mem.held_over, 0, "a slice that did not end its section");
    Cost {
        sections: mem.ends,
        most: mem.most_in_a_section,
        total: units() - before,
    }
}

#[test]
fn a_write_of_sixteen_pages_holds_the_lock_for_a_budget_at_any_depth() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let (mut costs, mut depths) = (Vec::new(), Vec::new());
    for depth in [10usize, 1000] {
        let mut w = World::new();
        let bottom = w.chain(depth);
        let c = write_cost(&mut w, bottom, 16);
        eprintln!("write 16 pages, depth {depth}: {c:?}");
        assert!(
            c.most <= WALK_BUDGET,
            "depth {depth}: a section did {} units, more than the budget",
            c.most
        );
        assert!(
            c.total >= 16 * depth as u64,
            "depth {depth}: {} units in all: the plan did not climb",
            c.total
        );
        costs.push(c);
        depths.push(depth);
    }
    assert!(
        costs[1].sections > costs[0].sections,
        "the deeper chain is more sections: {costs:?}"
    );
}

#[test]
fn a_commit_of_a_thousand_pages_holds_the_lock_for_a_budget_at_any_depth() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    for depth in [10usize, 1000] {
        let mut w = World::new();
        let bottom = w.chain(depth);
        let c = commit_cost(&mut w, bottom, PAGES);
        eprintln!("commit {PAGES} pages, depth {depth}: {c:?}");
        assert!(
            c.most <= WALK_BUDGET,
            "depth {depth}: a section did {} units, more than the budget",
            c.most
        );
        assert!(c.total >= PAGES * depth as u64, "depth {depth}: {c:?}");
    }
}

/// The write of page 0 of a node that is the only reader of its hidden parent's frame, with `kids` SNAPSHOT children of the hidden node (each with a page 0 of its own, so
/// the takeover is allowed).
fn takeover_cost(kids: usize) -> Cost {
    let mut w = World::new();
    let r = w.root();
    w.vmos.write(&mut w.mm, &mut w.jobs, r.id, 0, &[7]).unwrap();
    let mut others = vec![];
    for _ in 0..kids {
        others.push(w.child(r, ChildMode::Snapshot));
    }
    for &c in &others {
        w.vmos.write(&mut w.mm, &mut w.jobs, c.id, 0, &[1]).unwrap();
    }
    let data = [9u8];
    let before = units();
    let mut mem = Gapped::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let mut at = PlanAt::NEW;
    loop {
        let f = mem.fam(r);
        if f.vmos
            .write_step(f.mm, f.jobs, r.id, 0, &data, &mut at)
            .unwrap()
        {
            break;
        }
        mem.end();
    }
    mem.end();
    Cost {
        sections: mem.ends,
        most: mem.most_in_a_section,
        total: units() - before,
    }
}

#[test]
fn a_takeover_holds_the_lock_for_a_budget_whatever_the_hidden_nodes_children() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let (small, large) = (takeover_cost(30), takeover_cost(300));
    eprintln!("takeover: 30 children {small:?}, 300 children {large:?}");
    for (kids, c) in [(30u64, &small), (300, &large)] {
        assert!(
            c.most <= WALK_BUDGET,
            "{kids} children: a section did {} units",
            c.most
        );
        assert!(
            c.total >= kids,
            "{kids} children: {c:?}: the scan did not run"
        );
    }
    assert!(large.sections > small.sections, "{small:?} {large:?}");
}

/// A RESERVE VMO under `depth` hidden nodes (a stack forked `depth` times) with every page of it committed: the VMO, and its job.
fn reserve_under(w: &mut World, depth: usize) -> VmoRef {
    w.vmos.reserve_one().unwrap();
    let r = w
        .vmos
        .create_with(&mut w.jobs, PAGES, w.job, true, w.vmos.host_uids(1))
        .unwrap();
    w.vmos.commit(&mut w.mm, &mut w.jobs, r.id, 0, 64).unwrap();
    w.vmos.set_resizable(r.id);
    for _ in 0..depth {
        w.vmos.write(&mut w.mm, &mut w.jobs, r.id, 0, &[1]).unwrap();
        let _ = w.child(r, ChildMode::Snapshot);
    }
    r
}

/// One decommit or shrink step of `r` (pages 0 to 64, or the whole VMO cut to 0), planned a slice at a time as the kernel does (`range_plan`, then `range_step_planned` in the
/// section where the plan ended): the cost of its sections and what the job was credited.
fn range_cost(w: &mut World, r: VmoRef, shrink: bool) -> (Cost, u64) {
    let before = units();
    let pages_before = w.jobs.usage(w.job).unwrap().pages;
    let (first, end, to) = if shrink {
        (0, PAGES, Some(0))
    } else {
        (0, 64, None)
    };
    assert!(w
        .vmos
        .range_begin(&mut w.jobs, r.id, first, end, to)
        .unwrap());
    let mut mem = Gapped::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let mut plan = kcore::aspace::StepPlan::EMPTY;
    let mut frames = [0u64; kcore::aspace::RANGE_STEP];
    loop {
        let f = mem.fam(r);
        if !f.vmos.range_plan(r.id, frames.len(), &mut plan).unwrap() {
            mem.end();
            continue;
        }
        let st = f
            .vmos
            .range_step_planned(f.jobs, r.id, &mut frames, &|_, _| false, Some(&plan))
            .unwrap();
        plan.clear();
        f.vmos.range_free(f.mm, &frames[..st.n]);
        if st.done {
            break;
        }
        mem.end();
    }
    mem.end();
    let c = Cost {
        sections: mem.ends,
        most: mem.most_in_a_section,
        total: units() - before,
    };
    let credited = pages_before - w.jobs.usage(w.job).unwrap().pages;
    w.vmos.range_end(&mut w.mm, &mut w.jobs, r.id, true);
    (c, credited)
}

#[test]
fn a_decommit_or_shrink_step_holds_the_lock_for_a_budget_at_any_depth() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    for shrink in [false, true] {
        let mut credited = Vec::new();
        for depth in [10usize, 1000] {
            let mut w = World::new();
            let r = reserve_under(&mut w, depth);
            let (c, got) = range_cost(&mut w, r, shrink);
            eprintln!("range step (shrink {shrink}), depth {depth}: {c:?}, credited {got}");
            assert!(
                c.most <= WALK_BUDGET,
                "shrink {shrink}, depth {depth}: a section did {} units",
                c.most
            );
            assert!(
                c.total >= 64 * depth as u64 / 2,
                "{c:?}: the plan did not climb"
            );
            credited.push(got);
        }
        // (the credit does not depend on the depth: the same pages were committed)
        assert_eq!(credited[0], credited[1], "shrink {shrink}");
    }
}
