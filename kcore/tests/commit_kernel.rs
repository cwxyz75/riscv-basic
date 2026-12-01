//! T255 (OD216; KERNEL-V1-SPEC 4.7, the amendment of 2026-11-30 (3)): the machine's commit with the kernel's own charge. The kernel heap grows by
//! charging its frames to the kernel's own account (`Jobs::charge_own`, no job's usage, no limit but the commit limit) before it takes them, and
//! gives the charge back when it frees them; jobs commit pages that a later touch takes a frame for. A random sequence of commits, touches,
//! releases, heap growths, headroom top-ups taken by slabs (OD225) and returns, over a frame database of `FRAMES` frames whose commit limit leaves the kernel's reserve
//! out, and the kernel's own uncharged use of that reserve (its tables) up to the reserve. After every step: what is committed (jobs' pages and
//! the heap's frames) never passes the limit; the heap holds exactly what it is charged; every page committed and not yet touched has a free
//! frame waiting (L4 as an identity, not a report); and **no touch of committed memory and no charged growth ever finds the database empty**.
//! The mutation (a growth that takes its frames without the charge) must break one of those within the same sequences.
use kcore::frame::{FrameDb, Pfn};
use kcore::job::{JobError, JobId, Jobs, Own, Resource};

mod common;
use common::{Rng, SEEDS};

const FRAMES: usize = 600;
const RESERVE: u64 = 40;
const LIMIT: u64 = FRAMES as u64 - RESERVE;

struct World {
    db: FrameDb,
    jobs: Jobs,
    /// pages committed and not yet touched
    unbacked: u64,
    /// frames backing touched pages
    touched: Vec<Pfn>,
    /// the heap's frames (grown pages and slabs alike)
    heap: Vec<Pfn>,
    /// the kernel's own uncharged frames (its tables): at most the reserve
    tables: Vec<Pfn>,
    /// the growth skips its charge (the mutation)
    skip_charge: bool,
}

impl World {
    fn new(skip_charge: bool) -> World {
        let mut jobs = Jobs::new();
        jobs.set_commit_limit(LIMIT);
        World {
            db: FrameDb::new(0, FRAMES),
            jobs,
            unbacked: 0,
            touched: vec![],
            heap: vec![],
            tables: vec![],
            skip_charge,
        }
    }

    /// `heap::grow`: the charge first, under `JOBS`, then the frames; a growth the commit refuses takes nothing.
    fn grow(&mut self, n: u64) -> Result<(), String> {
        if !self.skip_charge {
            match self.jobs.charge_own(Own::Heap, n) {
                Ok(()) => {}
                Err(JobError::NoCommit) => return Ok(()),
                Err(e) => return Err(format!("{e:?}")),
            }
        }
        for _ in 0..n {
            let f = self.db.alloc().ok_or("a charged growth found no frame")?;
            self.heap.push(f);
        }
        Ok(())
    }

    /// `heap::rebalance_headroom` and the inline refills it stands ahead of: as much as the commit allows, each unit then a slab's frame.
    fn stock(&mut self, n: u64) -> Result<(), String> {
        let got = if self.skip_charge {
            n
        } else {
            self.jobs.charge_own_upto(Own::Heap, n)
        };
        for _ in 0..got {
            let f = self
                .db
                .alloc()
                .ok_or("a charged headroom frame found no frame")?;
            self.heap.push(f);
        }
        Ok(())
    }

    fn shrink(&mut self, n: u64) {
        for _ in 0..n {
            let Some(f) = self.heap.pop() else { return };
            self.db.dec(f).unwrap();
            if !self.skip_charge {
                self.jobs.credit_own(Own::Heap, 1);
            }
        }
    }

    fn commit(&mut self, n: u64) {
        if self.jobs.charge(JobId::ROOT, Resource::Pages, n).is_ok() {
            self.unbacked += n;
        }
    }

    fn touch(&mut self) -> Result<(), String> {
        if self.unbacked == 0 {
            return Ok(());
        }
        let f = self
            .db
            .alloc()
            .ok_or("a touch of committed memory found no frame")?;
        self.touched.push(f);
        self.unbacked -= 1;
        Ok(())
    }

    fn release(&mut self, n: u64) {
        for _ in 0..n {
            if let Some(f) = self.touched.pop() {
                self.db.dec(f).unwrap();
            } else if self.unbacked > 0 {
                self.unbacked -= 1;
            } else {
                return;
            }
            self.jobs.credit(JobId::ROOT, Resource::Pages, 1);
        }
    }

    /// The kernel's tables: outside the commit, from the reserve, never more than it.
    fn table(&mut self) {
        if (self.tables.len() as u64) < RESERVE {
            let f = self
                .db
                .alloc()
                .expect("the reserve has a frame for the kernel's table");
            self.tables.push(f);
        }
    }

    fn check(&self) -> Result<(), String> {
        let committed = self.jobs.committed();
        if committed > LIMIT {
            return Err(format!("committed {committed} past the limit {LIMIT}"));
        }
        // (the mutation is to be caught by what it breaks, not by this bookkeeping)
        if !self.skip_charge && self.jobs.own(Own::Heap) != self.heap.len() as u64 {
            return Err(format!(
                "the heap holds {} frames and is charged {}",
                self.heap.len(),
                self.jobs.own(Own::Heap)
            ));
        }
        // L4: every committed page not yet backed has a free frame, and the reserve's unused part is still free too
        let free = self.db.free_count() as u64;
        let reserve_left = RESERVE - self.tables.len() as u64;
        if self.unbacked + reserve_left > free {
            return Err(format!(
                "{} pages committed and untouched, {reserve_left} of the reserve unused, {free} frames free",
                self.unbacked
            ));
        }
        Ok(())
    }
}

/// One random run; the first step whose property fails, if any.
fn run(seed: u64, skip_charge: bool) -> Result<(), String> {
    let mut w = World::new(skip_charge);
    let mut rng = Rng(seed);
    for step in 0..3000 {
        let n = 1 + rng.below(40);
        let r = match rng.below(9) {
            0 | 1 => {
                w.commit(n);
                Ok(())
            }
            2 | 3 => (0..n).try_for_each(|_| w.touch()),
            4 => {
                w.release(n);
                Ok(())
            }
            5 => w.grow(n.min(16)),
            6 => w.stock(n),
            7 => {
                w.shrink(n);
                Ok(())
            }
            _ => {
                w.table();
                Ok(())
            }
        };
        r.and_then(|()| w.check())
            .map_err(|e| format!("seed {seed} step {step}: {e}"))?;
    }
    // everything given back: nothing is charged, every frame but the tables is free
    w.release(u64::MAX);
    let h = w.heap.len() as u64;
    w.shrink(h);
    if !skip_charge {
        assert_eq!(w.jobs.committed(), 0, "seed {seed}");
    }
    assert_eq!(w.db.free_count(), FRAMES - w.tables.len(), "seed {seed}");
    Ok(())
}

#[test]
fn growths_and_commits_never_promise_the_same_frame() {
    for seed in 1..=SEEDS {
        run(seed, false).unwrap();
    }
}

/// The mutation: a growth that takes its frames without the charge. The same sequences must catch it by what it breaks (a touch of committed
/// memory finds no frame, or L4 does not hold), not by the heap's own bookkeeping.
#[test]
fn a_growth_that_skips_its_charge_is_caught() {
    let caught = (1..=SEEDS).filter(|&s| run(s, true).is_err()).count() as u64;
    assert_eq!(caught, SEEDS, "every seed catches the uncharged growth");
}
