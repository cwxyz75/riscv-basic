//! VID4 re-review A1 and B2: a walk that is made to walk a node it has passed again and again (SNAPSHOT of the walked sibling, then close of the cursor's node) reaches the scan of
//! the slots and ends; the scan's climbs are counted in `MapperWalk::work`.
mod common;
use common::FakeMem;
use kcore::aspace::{AddressSpace, ChildMode, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::mapwalk::{MapperWalk, WalkStep};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const BASE: u64 = 0x10_0000_0000;
const PAGES: u64 = 4;

pub struct W {
    pub mm: Mm<FakeMem>,
    pub vmos: Vmos,
    pub jobs: Jobs,
    pub job: JobId,
    pub spaces: Vec<(u64, AddressSpace)>,
}
impl W {
    pub fn new() -> (W, VmoRef) {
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
    pub fn child(&mut self, src: VmoRef, mode: ChildMode) -> VmoRef {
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
    pub fn map(&mut self, owner: u64, vmo: VmoRef) -> usize {
        let mut a = AddressSpace::new(PageTable::new(&mut self.mm).unwrap());
        a.set_owner_fresh(owner);
        a.map_region(&mut self.vmos, BASE, PAGES, vmo, 0, Perms::R)
            .unwrap();
        self.spaces.push((owner, a));
        self.spaces.len() - 1
    }
    pub fn kill(&mut self, i: usize, n: VmoRef) {
        let (_, sp) = &mut self.spaces[i];
        sp.unmap_region(&mut self.mm, &mut self.vmos, &mut self.jobs, BASE)
            .unwrap();
        self.vmos
            .release(&mut self.mm, &mut self.jobs, n.id)
            .unwrap();
    }
}

#[test]
fn a_snapshot_of_the_walked_sibling_and_the_close_of_the_cursors_node_again_and_again_ends_in_the_scan(
) {
    let (mut w, root) = W::new();
    let o = w.child(root, ChildMode::Private);
    w.map(1, o);
    for i in 0..20u64 {
        let k = w.child(o, ChildMode::Private);
        w.map(1000 + i, k);
    }
    let tail = w.child(root, ChildMode::Private);
    w.map(9, tail);
    w.vmos.write(&mut w.mm, &mut w.jobs, o.id, 0, &[1]).unwrap();
    let mut s = w.child(o, ChildMode::Snapshot);
    let mut si = w.map(100, s);
    let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).with_budget(1);
    let mut o_visits = 0;
    let mut rounds = 0;
    let mut cur_owner = 100;
    let mut tail_seen = false;
    for _ in 0..200_000 {
        match walk.next(&w.vmos) {
            WalkStep::Visit(v) => {
                if v.owner == 1 {
                    o_visits += 1;
                }
                if v.owner == 9 {
                    tail_seen = true;
                }
                if v.owner == cur_owner && rounds < 300 {
                    w.vmos
                        .write(&mut w.mm, &mut w.jobs, o.id, 0, &[rounds as u8])
                        .unwrap();
                    let s2 = w.child(o, ChildMode::Snapshot);
                    cur_owner += 1;
                    let si2 = w.map(cur_owner, s2);
                    w.kill(si, s);
                    assert_eq!(w.vmos.audit_families(true), Ok(()));
                    s = s2;
                    si = si2;
                    rounds += 1;
                }
            }
            WalkStep::NotYet => {}
            WalkStep::Done => break,
        }
    }
    eprintln!("rounds={rounds} o_visits={o_visits} tail={tail_seen} restarts={} scanning={} work={} done={}", walk.restarts(), walk.is_scanning(), walk.work(), walk.is_done());
    assert!(walk.is_done(), "the walk did not end in {rounds} rounds");
    assert!(
        o_visits <= 4,
        "o walked {o_visits} times with {} restarts",
        walk.restarts()
    );
}

#[test]
fn the_scans_climbs_are_counted_as_work() {
    let mut works = Vec::new();
    for d in [100u64, 400] {
        let (mut w, root) = W::new();
        let mut n = root;
        for i in 0..d {
            n = w.child(n, ChildMode::Private);
            w.map(10 + i, n);
        }
        let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).scanning();
        let mut maxstep = 0;
        let mut visits = 0;
        loop {
            let b = walk.work();
            match walk.next(&w.vmos) {
                WalkStep::Visit(_) => visits += 1,
                WalkStep::NotYet => {}
                WalkStep::Done => break,
            }
            maxstep = maxstep.max(walk.work() - b);
        }
        eprintln!(
            "depth {d}: visits {visits} work {} max step {maxstep}",
            walk.work()
        );
        works.push(walk.work());
        // (every node mapped: the climbs sum to about d^2 / 2 links, and a step does at most the budget and one climb)
        assert!(
            walk.work() >= d * (d + 1) / 2,
            "depth {d}: work {} does not count the climbs",
            walk.work()
        );
        assert!(maxstep <= 128 + d + 2, "depth {d}: a step did {maxstep}");
    }
    assert!(
        works[1] > works[0] * 10,
        "quadratic in the depth: {works:?}"
    );
}

#[test]
fn a_scan_whose_root_has_gone_ends_at_once() {
    let (mut w, root) = W::new();
    let mut kids = Vec::new();
    for i in 0..50u64 {
        let k = w.child(root, ChildMode::Private);
        kids.push((w.map(100 + i, k), k));
    }
    let mut walk = MapperWalk::new(&w.vmos, root.id, 0, PAGES).scanning();
    for (i, k) in kids {
        w.kill(i, k);
    }
    w.vmos.release(&mut w.mm, &mut w.jobs, root.id).unwrap();
    let mut units = 0;
    for _ in 0..4 {
        let before = walk.work();
        let r = walk.next(&w.vmos);
        units += walk.work() - before;
        if r == WalkStep::Done {
            break;
        }
    }
    assert!(walk.is_done(), "the scan of a gone root went on");
    assert!(units <= 4, "{units} units for a root that has gone");
}
