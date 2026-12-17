//! VID4 (OD418 (3), KW1): what a call's all-or-nothing step costs the family's lock. `Vmos::write` of up to 16 pages (`write_plan`, then the apply) climbs for each page in **one hold**
//! (it cannot end its section between pages: a write is all or nothing, V2), so a hold is bounded by the 16 pages times the work of one page, which is **a link a unit of the
//! climb (the chain's depth) and, for a page whose frame a hidden node's only reader may take over, a unit for each child of the hidden node** (`takeover_source`). Both are bounded
//! by the family's nodes (the live-objects backstop), not by a constant. This file pins that bound at two sizes of each: the units a hold did (`HOLD_UNITS`, counted in debug
//! builds in a process of its own) are the pages times the depth, plus the children, and no more. It does **not** say the hold is independent of the depth: it is linear in it.
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, Vmos, HOLD_UNITS};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;
use std::sync::atomic::Ordering::Relaxed;

const PAGE: usize = 4096;

/// The counter is the process's: the tests of this file take turns.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// The most pages one write plans (`MAX_MSG_BYTES` / page: a write is at most 16 pages).
const PAGES: u64 = 16;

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
    fn child(&mut self, src: kcore::aspace::VmoRef, mode: ChildMode) -> kcore::aspace::VmoRef {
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
}

/// The units one write of `PAGES` pages at the bottom of a private chain of `depth` links does in its hold.
fn write_at_depth(depth: usize) -> u64 {
    let mut w = World::new();
    w.vmos.reserve_one().unwrap();
    let root = w
        .vmos
        .create_in(&mut w.jobs, PAGES, w.job, w.vmos.host_uids(1))
        .unwrap();
    let mut bottom = root;
    for _ in 0..depth {
        bottom = w.child(bottom, ChildMode::Private);
    }
    let before = HOLD_UNITS.load(Relaxed);
    w.vmos
        .write(
            &mut w.mm,
            &mut w.jobs,
            bottom.id,
            0,
            &vec![1u8; PAGES as usize * PAGE],
        )
        .unwrap();
    HOLD_UNITS.load(Relaxed) - before
}

/// The units the write of page 0 of a node that is the only reader of its hidden parent's frame does, with `kids` SNAPSHOT children of the hidden node (each with a page 0 of its
/// own, so the takeover is allowed).
fn takeover_with_children(kids: usize) -> u64 {
    let mut w = World::new();
    w.vmos.reserve_one().unwrap();
    let r = w
        .vmos
        .create_in(&mut w.jobs, PAGES, w.job, w.vmos.host_uids(1))
        .unwrap();
    w.vmos.write(&mut w.mm, &mut w.jobs, r.id, 0, &[7]).unwrap();
    let mut others = vec![];
    for _ in 0..kids {
        others.push(w.child(r, ChildMode::Snapshot));
    }
    for &c in &others {
        w.vmos.write(&mut w.mm, &mut w.jobs, c.id, 0, &[1]).unwrap();
    }
    let before = HOLD_UNITS.load(Relaxed);
    w.vmos.write(&mut w.mm, &mut w.jobs, r.id, 0, &[9]).unwrap();
    HOLD_UNITS.load(Relaxed) - before
}

#[test]
fn a_hold_of_sixteen_pages_costs_the_pages_times_the_depth_and_no_more() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut units = Vec::new();
    for depth in [10usize, 1000] {
        let u = write_at_depth(depth);
        eprintln!("depth {depth}: {u} units in the holds of one 16-page write");
        // (two climbs for each page, the plan's and the apply's, every one a link a unit)
        assert!(
            u >= PAGES * depth as u64,
            "depth {depth}: {u} units, fewer than the pages times the links: the climb did not run in the hold"
        );
        assert!(
            u <= 2 * PAGES * (depth as u64 + 2),
            "depth {depth}: {u} units, more than two climbs for each page (the plan's and the apply's)"
        );
        units.push(u);
    }
    // (linear in the depth: 100 times the depth is about 100 times the units, not more)
    assert!(
        units[1] <= units[0] * 110,
        "the hold's units grew faster than the depth: {units:?}"
    );
}

#[test]
fn a_takeover_costs_a_unit_for_each_child_of_the_hidden_node_and_no_more() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let (small, large) = (takeover_with_children(30), takeover_with_children(300));
    eprintln!("takeover: {small} units with 30 children, {large} with 300");
    assert!((30..=2 * 30 + 8).contains(&small), "30 children: {small}");
    assert!(
        (300..=2 * 300 + 8).contains(&large),
        "300 children: {large}"
    );
}
