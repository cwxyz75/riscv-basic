//! LGS1 (OD313, OD340): the job ledger as atomic counters with a per-hart stock (`kcore::ledger`) against today's ledger (`kcore::job::Jobs`) as the
//! reference. Random job creations and deaths, charges and credits of every resource on random harts, limit changes (lowered below usage too), device
//! charges and stock drains, over four simulated harts, in a tree up to four levels deep. After every step:
//! - every refusal of the new ledger is a refusal of the reference, and every success of the reference is a success here (the same answer, always);
//! - the reported usage of every live job (`Ledger::usage`) equals the reference's, device usage too;
//! - no counter is above its limit unless no stock is held below it (a limit lowered below usage).
//!
//! Twice: with the kernel's batches and cells, and with small batches and three cells per hart (so cells are evicted and refusals drain often). Both
//! charge a batch to three batches now and then (the exact path), and amounts below a batch otherwise.
//! Negative controls (`make os-models-ledger`): `fault-ledger-no-drain` (a refusal of the counters answered without draining the stock: a false QUOTA)
//! and `fault-ledger-report-no-stock` (a report that forgets the stock) must each fail this file.
//!
//! Also the host count of the acceptance: 10,000 charges and credits of one job on one hart walk the shared counters at most 10,000 / batch × 2
//! times (a charge of `unit` counts `unit` towards the batch).
mod common;
use common::{Rng, SEEDS, STEPS};
use kcore::job::{IoResource, JobError, JobId, Jobs, Limits, Resource, JOB_CHUNK, UNLIMITED};
use kcore::jobhead::JobHeads;
use kcore::ledger::{stock_index, Config, Ledger, BATCH, STOCKED_RESOURCES};

const HARTS: usize = 4;
const MAX_LIVE: usize = 9;
const MAX_DEPTH: usize = 4;

const ALL: [Resource; 8] = [
    Resource::Processes,
    Resource::Threads,
    Resource::Pages,
    Resource::Jobs,
    Resource::Objects,
    Resource::IpcBytes,
    Resource::KernelBytes,
    Resource::LargePages,
];
const IO: [IoResource; 2] = [IoResource::MappedPages, IoResource::Vectors];

#[derive(Clone, Copy, Debug)]
enum Kind {
    R(Resource),
    Io(IoResource),
}

/// The unit of a resource's charges in a config: a byte resource is charged in pieces of 1/64 of its batch (so a batch covers tens of charges).
fn unit(config: &Config, r: Resource) -> u64 {
    match stock_index(r) {
        Some(s) if config.batch[s] > 1024 => config.batch[s] / 64,
        _ => 1,
    }
}

struct World {
    config: Config,
    reference: Jobs,
    ledger: Ledger,
    /// Live jobs other than the root, with their parents.
    jobs: Vec<(JobId, JobId)>,
    /// Charges made and not yet credited.
    held: Vec<(JobId, Kind, u64)>,
    rng: Rng,
}

impl World {
    fn new(seed: u64, config: Config) -> World {
        World {
            config,
            reference: Jobs::new(),
            ledger: Ledger::new(HARTS, config),
            jobs: Vec::new(),
            held: Vec::new(),
            rng: Rng::new(seed),
        }
    }

    fn hart(&mut self) -> usize {
        self.rng.below(HARTS as u64) as usize
    }

    fn live(&self) -> Vec<JobId> {
        let mut v = vec![JobId::ROOT];
        v.extend(self.jobs.iter().map(|&(j, _)| j));
        v
    }

    fn pick_job(&mut self) -> JobId {
        let live = self.live();
        live[self.rng.below(live.len() as u64) as usize]
    }

    fn depth(&self, mut j: JobId) -> usize {
        let mut d = 0;
        while let Some(p) = self.reference.parent(j) {
            d += 1;
            j = p;
        }
        d
    }

    /// A limit on a resource: none, or a small number of units around what charges take (0 too).
    fn limit(&mut self, unit: u64, scale: u64) -> u64 {
        if self.rng.chance(35) {
            UNLIMITED
        } else {
            self.rng.below(scale + 1) * unit
        }
    }

    fn limits(&mut self) -> Limits {
        let c = self.config;
        Limits {
            processes: self.limit(1, 6),
            threads: self.limit(1, 8),
            pages: self.limit(unit(&c, Resource::Pages), 300),
            jobs: self.limit(1, 5),
            objects: self.limit(unit(&c, Resource::Objects), 300),
            ipc_bytes: self.limit(unit(&c, Resource::IpcBytes), 300),
            // (half the time the default, an eighth of the page limit in bytes)
            kernel_bytes: if self.rng.chance(50) {
                0
            } else {
                self.limit(unit(&c, Resource::KernelBytes), 300).max(1)
            },
            large_pages: self.limit(1, 20),
            io_pages: self.limit(1, 20),
            io_vectors: self.limit(1, 6),
            ..Limits::UNLIMITED
        }
    }

    fn amount(&mut self, r: Resource) -> u64 {
        let u = unit(&self.config, r);
        match stock_index(r) {
            // now and then a batch to three batches, which is charged exactly and takes more than a cell holds
            Some(s) if self.rng.chance(5) => {
                let b = self.config.batch[s];
                b + self.rng.below(2 * b + 1)
            }
            Some(_) => (1 + self.rng.below(40)) * u,
            None => 1 + self.rng.below(3),
        }
    }

    fn create(&mut self) {
        if self.jobs.len() + 1 >= MAX_LIVE {
            return;
        }
        let parent = self.pick_job();
        if self.depth(parent) + 1 >= MAX_DEPTH {
            return;
        }
        let limits = self.limits();
        let h = self.hart();
        match self.reference.create(parent, limits) {
            Ok(id) => {
                assert_eq!(
                    self.ledger.create(h, id, parent, &limits),
                    Ok(()),
                    "the reference made job {id:?} under {parent:?}; the ledger refused"
                );
                self.jobs.push((id, parent));
            }
            Err(e) => {
                // (any slot the model knows is free: the ledger must refuse before it fills one)
                let live = self.live();
                let free = (1..JOB_CHUNK)
                    .map(JobId::from_index)
                    .find(|j| !live.contains(j))
                    .unwrap();
                assert_eq!(
                    self.ledger.create(h, free, parent, &limits),
                    Err(e),
                    "the reference refused a job under {parent:?}"
                );
            }
        }
    }

    fn credit(&mut self, i: usize) {
        let (j, kind, n) = self.held.swap_remove(i);
        let h = self.hart();
        match kind {
            Kind::R(r) => {
                self.reference.credit(j, r, n);
                self.ledger.credit(h, j, r, n);
            }
            Kind::Io(r) => {
                self.reference.credit_io(j, r, n);
                self.ledger.credit_io(j, r, n);
            }
        }
    }

    /// A job with no child dies: everything charged to it is credited (its holders went), then its last use goes.
    fn free(&mut self) {
        let leaves: Vec<JobId> = self
            .jobs
            .iter()
            .map(|&(j, _)| j)
            .filter(|&j| !self.jobs.iter().any(|&(_, p)| p == j))
            .collect();
        if leaves.is_empty() {
            return;
        }
        let j = leaves[self.rng.below(leaves.len() as u64) as usize];
        while let Some(i) = self.held.iter().position(|&(hj, _, _)| hj == j) {
            self.credit(i);
        }
        self.reference.release(j);
        assert!(!self.reference.exists(j));
        // (the collector's unlink: the slot goes back and the parent's use with it, as the ledger's records are reused at once)
        assert_eq!(self.reference.unlink_pending(usize::MAX), 1);
        let h = self.hart();
        self.ledger.free(h, j, None);
        self.jobs.retain(|&(x, _)| x != j);
    }

    fn charge(&mut self) {
        let j = self.pick_job();
        let r = ALL[self.rng.below(ALL.len() as u64) as usize];
        let n = if self.rng.chance(3) {
            0
        } else {
            self.amount(r)
        };
        let h = self.hart();
        let want = self.reference.charge(j, r, n);
        let got = self.ledger.charge(h, j, r, n);
        assert_eq!(
            got, want,
            "a charge of {n} {r:?} to {j:?} on hart {h}: the ledger answered {got:?}, the reference {want:?}"
        );
        if got.is_ok() && n > 0 {
            self.held.push((j, Kind::R(r), n));
        }
    }

    fn charge_io(&mut self) {
        let j = self.pick_job();
        let r = IO[self.rng.below(2) as usize];
        let n = 1 + self.rng.below(4);
        let want = self.reference.charge_io(j, r, n);
        let got = self.ledger.charge_io(j, r, n);
        assert_eq!(got, want, "a device charge of {n} {r:?} to {j:?}");
        if got.is_ok() {
            self.held.push((j, Kind::Io(r), n));
        }
    }

    /// STR5: a page charge held by `from` moves to `to`. The expected answer is computed apart from the ledger's code: the levels of `to`'s side, from `to` up to the lowest job
    /// above both (not including it), each have room for the amount; a move that passes a limit there is refused and changes nothing, and any other is made, however full the
    /// common ancestor and the levels above it are (they hold the pages before and after). Skipped when a level at or above the common ancestor is over its limit already (the
    /// reference's `charge` would refuse it, which the move does not).
    fn transfer(&mut self) {
        let pages: Vec<usize> = self
            .held
            .iter()
            .enumerate()
            .filter(|(_, (_, k, _))| matches!(k, Kind::R(Resource::Pages)))
            .map(|(i, _)| i)
            .collect();
        if pages.is_empty() {
            return;
        }
        let i = pages[self.rng.below(pages.len() as u64) as usize];
        let (from, _, n) = self.held[i];
        let to = self.pick_job();
        let mut from_chain = vec![from];
        while let Some(p) = self.reference.parent(*from_chain.last().unwrap()) {
            from_chain.push(p);
        }
        let mut lca = to;
        while !from_chain.contains(&lca) {
            lca = self.reference.parent(lca).unwrap();
        }
        let over = |w: &World, c: JobId| {
            let limit = w.reference.limits(c).unwrap().effective(Resource::Pages);
            w.reference.usage(c).unwrap().pages > limit
        };
        let mut c = lca;
        loop {
            if over(self, c) {
                return;
            }
            match self.reference.parent(c) {
                Some(p) => c = p,
                None => break,
            }
        }
        let mut room = true;
        let mut c = to;
        while c != lca {
            let limit = self.reference.limits(c).unwrap().effective(Resource::Pages);
            let used = self.reference.usage(c).unwrap().pages;
            room &= limit == UNLIMITED || used + n <= limit;
            c = self.reference.parent(c).unwrap();
        }
        let want = if room || from == to {
            Ok(())
        } else {
            Err(JobError::Exceeded)
        };
        let h = self.hart();
        let got = self.ledger.transfer(h, from, to, Resource::Pages, n);
        assert_eq!(
            got, want,
            "a move of {n} pages from {from:?} to {to:?} (common ancestor {lca:?}): the ledger answered {got:?}"
        );
        if got.is_ok() {
            self.reference.credit(from, Resource::Pages, n);
            assert_eq!(self.reference.charge(to, Resource::Pages, n), Ok(()));
            self.held[i].0 = to;
        }
    }

    fn set_limits(&mut self) {
        let j = self.pick_job();
        let limits = self.limits();
        let h = self.hart();
        assert_eq!(self.reference.set_limits(j, limits), Ok(()));
        assert_eq!(self.ledger.set_limits(h, j, &limits), Ok(()));
    }

    /// OD515: on every hart, a lookup through the hint finds the cell a scan finds, for every live job and stocked resource.
    fn check_hints(&self, step: u64) {
        for h in 0..HARTS {
            for j in self.live() {
                for r in STOCKED_RESOURCES {
                    assert!(
                        self.ledger.hint_agrees(h, j, r),
                        "step {step}: hart {h}'s lookup of {r:?} for {j:?} is not what a scan finds"
                    );
                }
            }
        }
    }

    fn step(&mut self) {
        // OD515: a hint is only where to look first, so any value in it changes nothing: one entry is spoilt before most steps
        if self.rng.chance(60) {
            let h = self.hart();
            let (entry, value) = (self.rng.below(64) as usize, self.rng.below(20) as u8);
            self.ledger.scramble_hint(h, entry, value);
        }
        match self.rng.below(100) {
            0..=8 => self.create(),
            9..=12 => self.free(),
            13..=54 => self.charge(),
            55..=79 => {
                if !self.held.is_empty() {
                    let i = self.rng.below(self.held.len() as u64) as usize;
                    self.credit(i);
                }
            }
            80..=84 => self.set_limits(),
            85..=89 => self.transfer(),
            90..=95 => self.charge_io(),
            96..=97 => {
                let (h, of) = (self.hart(), self.hart());
                self.ledger.drain_hart(h, of);
            }
            _ => {
                let (h, j) = (self.hart(), self.pick_job());
                self.ledger.drain_job(h, j);
            }
        }
    }

    /// KLIM9: `pages_in_force`, `pages_room` and `depth` of `j` against a naive walk of this world's own parent list.
    fn check_chain(&self, j: JobId, step: u64) {
        let (mut in_force, mut room, mut depth) = (UNLIMITED, UNLIMITED, 0u64);
        let mut cur = Some(j);
        while let Some(c) = cur {
            depth += 1;
            let limit = self.reference.limits(c).unwrap().pages;
            in_force = in_force.min(limit);
            if limit != UNLIMITED {
                let used = self.reference.usage(c).unwrap().pages;
                room = room.min(limit.saturating_sub(used));
            }
            cur = self.jobs.iter().find(|(id, _)| *id == c).map(|(_, p)| *p);
        }
        assert_eq!(
            self.reference.pages_in_force(j),
            in_force,
            "step {step}: pages in force for {j:?}"
        );
        assert_eq!(
            self.reference.pages_room(j),
            room,
            "step {step}: pages room for {j:?}"
        );
        assert_eq!(
            self.reference.depth(j),
            depth,
            "step {step}: depth of {j:?}"
        );
    }

    /// The report equals the reference's for every live job; no counter is above its limit while stock is held below it.
    fn check(&self, step: u64) {
        for j in self.live() {
            assert_eq!(
                self.ledger.usage(j),
                self.reference.usage(j),
                "step {step}: the reported usage of {j:?}"
            );
            for r in IO {
                assert_eq!(
                    self.ledger.io_usage(j, r),
                    self.reference.io_usage(j, r),
                    "step {step}: device usage {r:?} of {j:?}"
                );
            }
            self.check_chain(j, step);
            let limits = self.reference.limits(j).unwrap();
            for r in ALL {
                let counted = self.ledger.counted(j, r);
                let used = self.reference.usage(j).unwrap().get(r);
                let stock = self.ledger.stocked(j, r);
                assert_eq!(
                    counted,
                    used + stock,
                    "step {step}: {r:?} of {j:?} is usage plus stock"
                );
                let limit = limits.effective(r);
                assert!(
                    counted <= limit || stock == 0,
                    "step {step}: {r:?} of {j:?} counts {counted} over its limit {limit} with {stock} in stock"
                );
                if stock_index(r).is_none() {
                    assert_eq!(stock, 0, "step {step}: {r:?} is never stocked");
                }
            }
        }
    }
}

fn run(config: Config) {
    for seed in 0..SEEDS {
        let mut w = World::new(seed, config);
        for step in 0..STEPS * 2 {
            w.step();
            w.check(step);
            // (not after every step: a lookup that scans rewrites the hint, and stale ones are what is to be met)
            if step % 7 == 0 {
                w.check_hints(step);
            }
        }
        // everything credited and every job dead: nothing is left, stock included
        while !w.jobs.is_empty() {
            w.free();
        }
        while !w.held.is_empty() {
            w.credit(0);
        }
        w.check(u64::MAX);
        for r in ALL {
            assert_eq!(
                w.ledger.counted(JobId::ROOT, r) - w.ledger.stocked(JobId::ROOT, r),
                0
            );
        }
        for h in 0..HARTS {
            w.ledger.drain_hart(0, h);
        }
        for r in ALL {
            assert_eq!(
                w.ledger.counted(JobId::ROOT, r),
                0,
                "seed {seed}: {r:?} left on the counters"
            );
        }
    }
}

#[test]
fn the_ledger_answers_and_reports_as_the_reference_with_the_kernels_batches() {
    run(Config::KERNEL);
}

#[test]
fn the_ledger_answers_and_reports_as_the_reference_with_small_batches_and_few_cells() {
    run(Config {
        cells: 3,
        batch: [4, 4, 4096, 4096],
    });
}

/// A refusal is exact with a sibling's stock on another hart: the parent's limit is what refuses, and the stock that fills it is the sibling's.
#[test]
fn a_refusal_drains_a_siblings_stock_on_another_hart() {
    let l = Ledger::new(2, Config::KERNEL);
    let reference = Jobs::new();
    let parent_limits = Limits {
        objects: 100,
        ..Limits::UNLIMITED
    };
    let p = reference.create(JobId::ROOT, parent_limits).unwrap();
    l.create(0, p, JobId::ROOT, &parent_limits).unwrap();
    let a = reference.create(p, Limits::UNLIMITED).unwrap();
    l.create(0, a, p, &Limits::UNLIMITED).unwrap();
    let b = reference.create(p, Limits::UNLIMITED).unwrap();
    l.create(0, b, p, &Limits::UNLIMITED).unwrap();
    // one object of A on hart 0 takes a batch with it
    assert_eq!(l.charge(0, a, Resource::Objects, 1), Ok(()));
    assert_eq!(l.counted(p, Resource::Objects), 1 + BATCH[1]);
    // 99 objects of B fit the parent's limit exactly: only after A's stock is drained
    assert_eq!(l.charge(1, b, Resource::Objects, 99), Ok(()));
    assert_eq!(l.stocked(p, Resource::Objects), 0);
    assert_eq!(l.usage(p).unwrap().objects, 100);
    // and the next is refused, after a drain that finds nothing
    assert_eq!(
        l.charge(1, b, Resource::Objects, 1),
        Err(JobError::Exceeded)
    );
    assert_eq!(
        l.charge(0, a, Resource::Objects, 1),
        Err(JobError::Exceeded)
    );
    l.credit(0, a, Resource::Objects, 1);
    assert_eq!(l.usage(p).unwrap().objects, 99);
}

/// A limit lowered below usage refuses further charges, also from stock, and a credit while it is over goes to the counters, not to stock.
#[test]
fn a_lowered_limit_refuses_charges_the_stock_would_cover() {
    let l = Ledger::new(1, Config::KERNEL);
    let j = JobId::from_index(1);
    l.create(0, j, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    for _ in 0..10 {
        l.charge(0, j, Resource::Pages, 1).unwrap();
    }
    assert!(l.stocked(j, Resource::Pages) > 0);
    let low = Limits {
        pages: 5,
        ..Limits::UNLIMITED
    };
    l.set_limits(0, j, &low).unwrap();
    assert_eq!(
        l.stocked(j, Resource::Pages),
        0,
        "the lowering drained the stock"
    );
    assert_eq!(l.charge(0, j, Resource::Pages, 1), Err(JobError::Exceeded));
    // a credit while over: to the counters, so the next charge is still refused
    l.credit(0, j, Resource::Pages, 1);
    assert_eq!(l.stocked(j, Resource::Pages), 0);
    assert_eq!(l.counted(j, Resource::Pages), 9);
    assert_eq!(l.charge(0, j, Resource::Pages, 1), Err(JobError::Exceeded));
    for _ in 0..4 {
        l.credit(0, j, Resource::Pages, 1);
    }
    // back within: charges and stock again
    assert_eq!(l.usage(j).unwrap().pages, 5);
    assert_eq!(l.charge(0, j, Resource::Pages, 1), Err(JobError::Exceeded));
    l.credit(0, j, Resource::Pages, 1);
    assert_eq!(l.charge(0, j, Resource::Pages, 1), Ok(()));
    l.credit(0, j, Resource::Pages, 1);
    l.credit(0, j, Resource::Pages, 1);
    assert_eq!(l.usage(j).unwrap().pages, 3);
    assert!(
        l.stocked(j, Resource::Pages) > 0,
        "within the limit, credits are stocked again"
    );
}

/// A credit evicts nothing: with the hart's one cell another job's, it goes to the counters and the other job's stock stays.
#[test]
fn a_credit_evicts_no_other_jobs_cell() {
    let l = Ledger::new(
        1,
        Config {
            cells: 1,
            batch: [4; 4],
        },
    );
    let (a, b) = (JobId::from_index(1), JobId::from_index(2));
    l.create(0, a, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    l.create(0, b, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    // a batch of B is charged exactly: no cell
    l.charge(0, b, Resource::Objects, 4).unwrap();
    assert_eq!(l.stocked(b, Resource::Objects), 0);
    // A's miss takes the cell, and A's credit merges into it
    l.charge(0, a, Resource::Objects, 1).unwrap();
    l.credit(0, a, Resource::Objects, 1);
    assert_eq!(l.stocked(a, Resource::Objects), 5);
    let before = l.touches(0);
    l.credit(0, b, Resource::Objects, 1);
    assert_eq!(
        l.stocked(a, Resource::Objects),
        5,
        "B's credit evicted A's cell"
    );
    assert_eq!(l.stocked(b, Resource::Objects), 0);
    assert_eq!(l.counted(b, Resource::Objects), 3);
    assert_eq!(l.touches(0) - before, 1, "one walk of the counters, B's");
}

/// A job's death empties its cells on every hart, credits its parent's jobs and resets its head (JBO1) in the same step.
#[test]
fn a_freed_job_leaves_no_stock_and_resets_its_head() {
    let reference = Jobs::new();
    let heads: std::sync::Arc<JobHeads> = reference.heads_shared().clone();
    let l = Ledger::new(3, Config::KERNEL);
    let j = reference.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    l.create(0, j, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    assert_eq!(heads.parent(j), Some(JobId::ROOT));
    for h in 0..3 {
        l.charge(h, j, Resource::Objects, 2).unwrap();
        l.credit(h, j, Resource::Objects, 2);
    }
    assert!(l.stocked(j, Resource::Objects) > 0);
    assert_eq!(l.usage(JobId::ROOT).unwrap().jobs, 1);
    l.free(1, j, Some(&heads));
    assert!(!l.exists(j));
    assert_eq!(heads.parent(j), None, "the head was reset with the record");
    assert_eq!(l.counted(JobId::ROOT, Resource::Objects), 0);
    assert_eq!(l.usage(JobId::ROOT).unwrap().jobs, 0);
    reference.release(j);
}

/// OD515: a lookup costs one look wherever the cell is, once it has been found; a spoilt hint costs one scan and is put right. Jobs eight slots apart
/// (a client and its server) in one block of 64 slots do not share a hint entry.
#[test]
fn a_cell_is_found_at_one_look_wherever_it_is() {
    let l = Ledger::new(1, Config::KERNEL);
    let jobs: Vec<JobId> = [1, 2, 3, 9].map(JobId::from_index).to_vec();
    for &j in &jobs {
        l.create(0, j, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    }
    // (four jobs' four resources fill the 16 cells: the last job's last resource is in the last cell)
    for &j in &jobs {
        for r in STOCKED_RESOURCES {
            l.charge(0, j, r, 1).unwrap();
        }
    }
    let (last, r) = (jobs[3], STOCKED_RESOURCES[3]);
    // (the fill remembers nothing: the first lookup scans, and the next ones do not)
    assert!(l.looks(0, last, r).unwrap() > 1);
    assert_eq!(l.looks(0, last, r), Some(1));
    for e in 0..64 {
        l.scramble_hint(0, e, 0);
    }
    assert_eq!(
        l.looks(0, last, r),
        Some(17),
        "one probe and the whole stock"
    );
    assert_eq!(l.looks(0, last, r), Some(1));
    // jobs 1 and 9, in turn
    for _ in 0..3 {
        for j in [jobs[0], jobs[3]] {
            l.looks(0, j, r);
        }
    }
    assert_eq!(l.looks(0, jobs[0], r), Some(1));
    assert_eq!(l.looks(0, jobs[3], r), Some(1));
}

/// The host count: 10,000 charges and credits of one job on one hart walk the shared counters at most 10,000 × unit / batch × 2 times, for each
/// stocked resource and three patterns (alternating, all charges then all credits, a random walk).
#[test]
fn stock_touches_the_shared_counters_once_per_batch() {
    const OPS: u64 = 10_000;
    for (s, r) in STOCKED_RESOURCES.into_iter().enumerate() {
        let u = unit(&Config::KERNEL, r);
        let bound = OPS * u * 2 / BATCH[s];
        for pattern in 0..3 {
            let l = Ledger::new(1, Config::KERNEL);
            let j = JobId::from_index(1);
            l.create(0, j, JobId::ROOT, &Limits::UNLIMITED).unwrap();
            let before = l.touches(0);
            let mut held = 0u64;
            let mut rng = Rng::new(pattern);
            for op in 0..OPS {
                let charge = match pattern {
                    0 => op % 2 == 0,
                    1 => op < OPS / 2,
                    _ => held == 0 || rng.chance(50),
                };
                if charge {
                    l.charge(0, j, r, u).unwrap();
                    held += 1;
                } else if held > 0 {
                    l.credit(0, j, r, u);
                    held -= 1;
                }
            }
            let touches = l.touches(0) - before;
            assert!(
                touches <= bound,
                "{r:?}, pattern {pattern}: {touches} walks of the counters, bound {bound}"
            );
            assert_eq!(l.usage(j).unwrap().get(r), held * u);
        }
    }
}

/// STR5: a move of a page charge counts the jobs below the common ancestor and nothing else. Siblings under a full parent exchange pages (a charge and then a credit would
/// pass the parent's limit for a moment and be refused); a refusal at the receiver's own limit changes nothing; a move to an ancestor or from one touches one side only.
#[test]
fn a_move_counts_no_shared_ancestor_twice_and_refuses_only_at_the_receiver() {
    let lim = |pages| Limits {
        pages,
        ..Limits::UNLIMITED
    };
    let l = Ledger::new(2, Config::KERNEL);
    let (p, a, b) = (
        JobId::from_index(1),
        JobId::from_index(2),
        JobId::from_index(3),
    );
    l.create(0, p, JobId::ROOT, &lim(10)).unwrap();
    l.create(0, a, p, &lim(UNLIMITED)).unwrap();
    l.create(0, b, p, &lim(5)).unwrap();
    // (the batches would put stock on the counters: the exact path, so the counters are the charges)
    assert_eq!(l.charge(0, a, Resource::Pages, 10), Ok(()));
    l.drain_job(0, p);
    assert_eq!(l.usage(p).unwrap().pages, 10);
    // the parent is full: a charge to b is refused, a move of five pages is not
    assert_eq!(l.charge(1, b, Resource::Pages, 5), Err(JobError::Exceeded));
    assert_eq!(l.transfer(1, a, b, Resource::Pages, 5), Ok(()));
    assert_eq!(
        l.usage(p).unwrap().pages,
        10,
        "the parent holds them before and after"
    );
    assert_eq!(l.usage(a).unwrap().pages, 5);
    assert_eq!(l.usage(b).unwrap().pages, 5);
    assert_eq!(l.usage(JobId::ROOT).unwrap().pages, 10);
    // the receiver's own limit refuses, and nothing moved
    assert_eq!(
        l.transfer(1, a, b, Resource::Pages, 1),
        Err(JobError::Exceeded)
    );
    assert_eq!(l.usage(a).unwrap().pages, 5);
    assert_eq!(l.usage(b).unwrap().pages, 5);
    // to an ancestor: only the sender's side is credited; from it: only the receiver's side is charged
    assert_eq!(l.transfer(0, b, p, Resource::Pages, 2), Ok(()));
    assert_eq!(l.usage(b).unwrap().pages, 3);
    assert_eq!(
        l.usage(p).unwrap().pages,
        10,
        "the parent's use includes what is below it"
    );
    assert_eq!(l.transfer(0, p, a, Resource::Pages, 2), Ok(()));
    assert_eq!(l.usage(p).unwrap().pages, 10);
    assert_eq!(l.usage(a).unwrap().pages, 7);
    // a job that is gone, a move of nothing, a move to oneself
    assert_eq!(
        l.transfer(0, a, JobId::from_index(9), Resource::Pages, 1),
        Err(JobError::NoSuchJob)
    );
    assert_eq!(l.transfer(0, a, b, Resource::Pages, 0), Ok(()));
    assert_eq!(l.transfer(0, a, a, Resource::Pages, 3), Ok(()));
    assert_eq!(l.usage(a).unwrap().pages, 7);
    // a grandchild: the levels below the common ancestor are its own and its parent's, and the parent's limit counts it
    let c = JobId::from_index(4);
    l.create(0, c, b, &lim(UNLIMITED)).unwrap();
    assert_eq!(l.transfer(1, a, c, Resource::Pages, 2), Ok(()));
    assert_eq!(l.usage(b).unwrap().pages, 5);
    assert_eq!(
        l.transfer(1, a, c, Resource::Pages, 1),
        Err(JobError::Exceeded)
    );
    assert_eq!(l.usage(a).unwrap().pages, 5);
    assert_eq!(l.usage(c).unwrap().pages, 2);
    assert_eq!(l.usage(p).unwrap().pages, 10);
}
