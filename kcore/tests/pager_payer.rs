//! STR5: the writer pays. The pages of a pager's file VMO are charged to the job that dirtied them first (a job that grows the file pays for what it grows), move back to the server's job when
//! written back (`writeback_repay`, the second half of `pager_writeback_done`), and are credited to whoever pays when they are decommitted, cut away or the VMO is destroyed.
//! One model test: three jobs (the server's and two writers) write, append, write back, cut, reclaim, at random; a table of who pays for which page is kept by the test from the operations alone
//! (the page states are only read to know which pages exist), and **each job's usage equals the table's after every step**. The rest are the cases the model leaves out: a writer with no room,
//! a server with no room at the writeback, a second writer, a dead writer's pages (a held job), the stores of a fault.
//!
//! Mutation checks (run by hand, results in the PR): let `credit_tracked` credit the whole `gave` to the VMO's job: `the_charges_follow_a_model_of_who_pays` fails; skip the `take_payer` in `drain_dying`:
//! the same test fails at the destroy; make `pay_core` return early when the page is clean: `a_writer_pays_for_the_pages_it_dirties` fails.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{
    Access, AddressSpace, FaultError, FileAt, PageState, Put, VmoError, VmoRef, Vmos,
};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use std::collections::BTreeMap;

const PAGE: u64 = 4096;
const BASE: u64 = 0xffff_ffd0_0000_0000;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    /// The server's job, and the two writers'.
    who: [JobId; 3],
    pv: VmoRef,
    disk: BTreeMap<u64, Vec<u8>>,
}

impl W {
    fn new(limits: [Limits; 3]) -> W {
        W::made(limits, true)
    }

    /// The file made with `WRITER_PAYS` or, with `pays` false, without it (every file before ABI 27.7).
    fn made(limits: [Limits; 3], pays: bool) -> W {
        let mut jobs = Jobs::new();
        let who = [
            jobs.create(JobId::ROOT, limits[0]).unwrap(),
            jobs.create(JobId::ROOT, limits[1]).unwrap(),
            jobs.create(JobId::ROOT, limits[2]).unwrap(),
        ];
        let mut vmos = Vmos::new();
        vmos.reserve_one().unwrap();
        let pv = vmos
            .create_pager_file_in(
                &mut jobs,
                who[0],
                (7, None),
                1,
                (0, 1),
                vmos.host_uids(1),
                0,
            )
            .unwrap();
        assert!(!pays || vmos.set_writer_pays(pv.id));
        W {
            mm: Mm {
                db: FrameDb::new(4000, 200_000),
                mem: FakeMem::default(),
            },
            vmos,
            jobs,
            who,
            pv,
            disk: BTreeMap::new(),
        }
    }

    fn pages(&self, j: usize) -> u64 {
        self.jobs
            .usage(self.who[j])
            .map_or(0, |u| u.get(Resource::Pages))
    }

    fn bytes(&self, j: usize) -> u64 {
        self.jobs
            .usage(self.who[j])
            .unwrap()
            .get(Resource::KernelBytes)
    }

    fn state(&self, p: u64) -> Option<PageState> {
        self.vmos.page_state(self.pv.id, p)
    }

    fn end(&self) -> u64 {
        self.vmos.file_end_pages(self.pv.id).unwrap()
    }

    fn content(&self) -> u64 {
        self.vmos.file_content(self.pv.id).unwrap().0
    }

    /// Supply the run the last refusal asked for, from the disk.
    fn serve(&mut self) {
        let need = self.vmos.take_need().expect("a refusal posts its need");
        for p in need.page..need.page + u64::from(need.pages) {
            if self.state(p).is_some() {
                continue;
            }
            let bytes = self
                .disk
                .get(&p)
                .cloned()
                .unwrap_or_else(|| vec![0u8; PAGE as usize]);
            let src = self.vmos.create(&mut self.jobs, 1).id;
            self.vmos
                .write(&mut self.mm, &mut self.jobs, src, 0, &bytes)
                .unwrap();
            assert_eq!(
                self.vmos
                    .supply(&mut self.mm, &mut self.jobs, self.pv.id, p, 1, src, 0),
                Ok(1)
            );
        }
    }

    /// A stream write by job `j` (`off` None: an append).
    fn put(&mut self, j: usize, off: Option<u64>, data: &[u8]) -> Result<(usize, u64), VmoError> {
        let mut at = FileAt::NEW;
        at.set_actor(self.who[j]);
        loop {
            match self.vmos.file_write_step(
                &mut self.mm,
                &mut self.jobs,
                self.pv.id,
                Put {
                    off,
                    data,
                    now: 5,
                    more: 0,
                },
                &mut at,
            ) {
                Ok(Some(x)) => return Ok(x),
                Ok(None) => {}
                Err(VmoError::NeedPager) => self.serve(),
                Err(e) => return Err(e),
            }
        }
    }

    /// The pager's writeback of everything dirty, and the repay that ends it: `(cleaned, unpaid)`.
    fn writeback(&mut self) -> (u64, u64) {
        let end = self.end();
        let mut out = [(0u64, 0u64); 64];
        let (n, _) = self
            .vmos
            .dirty_query(self.pv.id, 0, end.max(1), &mut out)
            .unwrap();
        let (mut cleaned, mut unpaid) = (0, 0);
        for &(first, count) in out.iter().take(n) {
            self.vmos.writeback_begin(self.pv.id, first, count).unwrap();
            for p in first..first + count {
                let mut page = vec![0u8; PAGE as usize];
                self.vmos
                    .read(&mut self.mm, self.pv.id, p * PAGE, &mut page)
                    .unwrap();
                self.disk.insert(p, page);
            }
            // (the call's pieces: `pager_writeback_done` works at most `REPAY_PAGES` pages in a section)
            let mut at = first;
            while at < first + count {
                let n = (first + count - at).min(kcore::aspace::REPAY_PAGES);
                cleaned += self.vmos.writeback_done(self.pv.id, at, n).unwrap();
                unpaid += self
                    .vmos
                    .writeback_repay(&mut self.jobs, self.pv.id, at, n)
                    .unwrap();
                at += n;
            }
        }
        (cleaned, unpaid)
    }
}

/// A model of who pays for each present page: 0 the server, 1 and 2 the writers.
type Table = BTreeMap<u64, usize>;

fn check(w: &W, t: &Table, ctx: &str) {
    for j in 0..3 {
        let want = t.values().filter(|&&x| x == j).count() as u64;
        assert_eq!(w.pages(j), want, "{ctx}: job {j} pays for its pages");
    }
    // (STR6: the count of pages a writer pays for, per job and in the root above them, and the entry of the VMO that holds them)
    for j in 1..3 {
        let want = t.values().filter(|&&x| x == j).count() as u64;
        assert_eq!(w.jobs.dirty_paid(w.who[j]), want, "{ctx}: job {j}'s count");
        let held: u64 = w.jobs.dirty_entries(w.who[j]).iter().map(|e| e.1).sum();
        assert_eq!(held, want, "{ctx}: job {j}'s entries");
    }
    assert_eq!(
        w.jobs.dirty_paid(w.who[0]),
        0,
        "{ctx}: the server's own pages are no count"
    );
    assert_eq!(
        w.jobs.dirty_paid(JobId::ROOT),
        t.values().filter(|&&x| x != 0).count() as u64,
        "{ctx}: the root's count is the sum"
    );
    let present = (0..w.end().max(1) + 8)
        .filter(|&p| w.state(p).is_some())
        .count();
    assert_eq!(present, t.len(), "{ctx}: the pages that exist");
    assert_eq!(
        w.vmos.committed_pages(w.pv.id).unwrap(),
        t.len() as u64,
        "{ctx}: committed"
    );
    let (elsewhere, blocks) = w.vmos.payer_counts(w.pv.id).unwrap();
    assert_eq!(
        elsewhere,
        t.values().filter(|&&x| x != 0).count() as u64,
        "{ctx}: the entries of payers"
    );
    assert!(blocks <= elsewhere, "{ctx}: a block has an entry");
    assert_eq!(
        (w.bytes(1) + w.bytes(2)) % kcore::pagemap::PAYER_BYTES,
        0,
        "{ctx}: the bytes the writers hold are whole blocks"
    );
    assert_eq!(
        (w.bytes(1) + w.bytes(2)) / kcore::pagemap::PAYER_BYTES,
        blocks,
        "{ctx}: one block's bytes charged for each block"
    );
}

/// The table after an operation, given the page states before it and the pages `covered` that a write by `actor` reached.
fn settle(
    w: &W,
    t: &mut Table,
    before: &BTreeMap<u64, PageState>,
    covered: Option<(u64, u64, usize)>,
) {
    let top = w.end().max(before.keys().next_back().map_or(0, |p| p + 1)) + 8;
    for p in 0..top {
        let now = w.state(p);
        match (before.get(&p), now) {
            (_, None) => {
                t.remove(&p);
            }
            (b, Some(_)) => {
                let written = covered.filter(|&(f, l, _)| (f..=l).contains(&p));
                match (b, written) {
                    // a page a write reached: a clean or absent one is the writer's now, a dirty or an in-transit one keeps its payer
                    (None, Some((_, _, a))) | (Some(PageState::Clean), Some((_, _, a))) => {
                        t.insert(p, a);
                    }
                    (None, None) => {
                        t.insert(p, 0);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn snapshot(w: &W) -> BTreeMap<u64, PageState> {
    let top = w.end() + 8;
    (0..top)
        .filter_map(|p| w.state(p).map(|s| (p, s)))
        .collect()
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut w = W::new([Limits::UNLIMITED; 3]);
    let mut t = Table::new();
    for step in 0..120 {
        let ctx = format!("seed {seed} step {step}");
        let before = snapshot(&w);
        let mut covered = None;
        match rng.below(10) {
            0..=3 => {
                // a positional write within the file
                let c = w.content();
                if c > 0 {
                    let actor = rng.below(3) as usize;
                    let off = rng.below(c);
                    let n = 1 + rng.below(6000).min(c - off - 1 + 1);
                    let n = n.min(c - off);
                    let data = vec![0x5a; n as usize];
                    let got = w.put(actor, Some(off), &data).unwrap();
                    assert_eq!(got.0 as u64, n, "{ctx}");
                    covered = Some((off / PAGE, (off + n - 1) / PAGE, actor));
                }
            }
            4 | 5 => {
                // an append
                let actor = rng.below(3) as usize;
                let c = w.content();
                let n = 1 + rng.below(9000);
                let data = vec![0x6b; n as usize];
                let got = w.put(actor, None, &data).unwrap();
                assert_eq!(got, (n as usize, c), "{ctx}");
                covered = Some((c / PAGE, (c + n - 1) / PAGE, actor));
            }
            6 => {
                let (cleaned, unpaid) = w.writeback();
                let _ = cleaned;
                assert_eq!(unpaid, 0, "{ctx}: the server has room");
                for (p, who) in t.iter_mut() {
                    if w.state(*p) == Some(PageState::Clean) {
                        *who = 0;
                    }
                }
            }
            7 | 8 => {
                // reclaim of a page
                let end = w.end();
                if end > 0 {
                    let p = rng.below(end);
                    let _ = w.vmos.decommit(&mut w.mm, &mut w.jobs, w.pv.id, p, 1);
                }
            }
            _ => {
                // a cut (the server's), with the drop of what it leaves
                let c = w.content();
                let size = rng.below(c + 1);
                let mut at = FileAt::NEW;
                while !w
                    .vmos
                    .set_content_size_step(&mut w.mm, &mut w.jobs, w.pv.id, size, 6, &mut at)
                    .unwrap()
                {}
                if at.cut_range().is_some() {
                    w.vmos
                        .file_cut_run(&mut w.mm, &mut w.jobs, w.pv.id)
                        .unwrap();
                }
                w.disk.retain(|&p, _| p * PAGE < size);
            }
        }
        settle(&w, &mut t, &before, covered);
        check(&w, &t, &ctx);
    }
    // the VMO goes: every job's usage is zero, bytes too
    w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    for j in 0..3 {
        assert_eq!(w.pages(j), 0, "seed {seed}: job {j}'s pages came back");
        assert_eq!(w.bytes(j), 0, "seed {seed}: job {j}'s bytes came back");
    }
}

#[test]
fn the_charges_follow_a_model_of_who_pays() {
    for seed in 0..SEEDS.min(120) {
        run(seed);
    }
}

/// A file of `pages` pages of content all written back (clean, the server's), for the cases below.
fn clean_file(limits: [Limits; 3], pages: u64) -> W {
    let mut w = W::new(limits);
    let data = vec![1u8; (pages * PAGE) as usize];
    w.put(0, None, &data).unwrap();
    w.writeback();
    for p in 0..pages {
        assert_eq!(w.state(p), Some(PageState::Clean));
    }
    assert_eq!(w.pages(0), pages);
    w
}

/// A file made without WRITER_PAYS is the server's to pay for whoever writes: no page moves, a writer with no room is not refused, no block of payers is made.
#[test]
fn a_file_made_without_the_flag_is_paid_by_the_server() {
    let mut w = W::made(
        [
            Limits::UNLIMITED,
            Limits {
                pages: 0,
                ..Limits::UNLIMITED
            },
            Limits::UNLIMITED,
        ],
        false,
    );
    let data = vec![1u8; 4 * PAGE as usize];
    w.put(0, None, &data).unwrap();
    w.writeback();
    w.put(1, Some(PAGE + 5), &[9; 10]).unwrap();
    w.put(2, Some(2 * PAGE), &[9; 10]).unwrap();
    assert_eq!((w.pages(0), w.pages(1), w.pages(2)), (4, 0, 0));
    assert_eq!(
        w.vmos.payer_of(w.pv.id, 1),
        Some(w.who[0]),
        "the server's own"
    );
    assert_eq!(w.vmos.payer_counts(w.pv.id), Some((0, 0)));
    assert_eq!(w.bytes(1), 0);
    w.put(1, Some(4 * PAGE), &[9; 10]).unwrap();
    assert_eq!((w.pages(0), w.pages(1)), (5, 0), "a grown page too");
}

#[test]
fn a_writer_pays_for_the_pages_it_dirties() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 4);
    w.put(1, Some(PAGE + 5), &[9; 10]).unwrap();
    assert_eq!((w.pages(0), w.pages(1)), (3, 1), "page 1 is the writer's");
    assert_eq!(w.vmos.payer_of(w.pv.id, 1), Some(w.who[1]));
    assert_eq!(
        w.bytes(1),
        kcore::pagemap::PAYER_BYTES,
        "and the block that says so"
    );
    w.put(2, Some(2 * PAGE), &[9; 10]).unwrap();
    assert_eq!((w.pages(0), w.pages(1), w.pages(2)), (2, 1, 1));
    // the server's own write of a page the first writer made dirty: the first dirtier still pays
    w.put(0, Some(PAGE), &[7]).unwrap();
    assert_eq!((w.pages(0), w.pages(1), w.pages(2)), (2, 1, 1));
    // a clean page the writer pays for (an unpaid one) is the server's again when the server dirties it
    w.writeback();
    assert_eq!((w.pages(0), w.pages(1), w.pages(2)), (4, 0, 0));
    w.put(1, Some(0), &[1]).unwrap();
    w.jobs
        .set_limits(
            w.who[0],
            Limits {
                pages: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    assert_eq!(w.writeback(), (1, 1));
    w.jobs.set_limits(w.who[0], Limits::UNLIMITED).unwrap();
    w.put(0, Some(0), &[7]).unwrap();
    assert_eq!(
        (w.pages(0), w.pages(1)),
        (4, 0),
        "the unpaid page is the server's again"
    );
}

#[test]
fn a_second_writer_of_a_dirty_page_pays_nothing() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 2);
    w.put(1, Some(0), &[1]).unwrap();
    let before = (w.pages(0), w.pages(1), w.pages(2), w.bytes(2));
    w.put(2, Some(0), &[2]).unwrap();
    assert_eq!(
        (w.pages(0), w.pages(1), w.pages(2), w.bytes(2)),
        before,
        "the first dirtier still pays"
    );
}

#[test]
fn a_clean_page_is_the_servers_again() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 2);
    w.put(1, Some(0), &[1]).unwrap();
    w.put(2, Some(PAGE), &[1]).unwrap();
    assert_eq!((w.pages(0), w.pages(1), w.pages(2)), (0, 1, 1));
    assert_eq!(w.writeback(), (2, 0));
    assert_eq!((w.pages(0), w.pages(1), w.pages(2)), (2, 0, 0));
    assert_eq!(
        (w.bytes(1), w.bytes(2)),
        (0, 0),
        "the block went with its last entry"
    );
    assert_eq!(w.vmos.payer_counts(w.pv.id), Some((0, 0)));
}

#[test]
fn a_writer_with_no_room_is_refused_and_the_file_is_as_it_was() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 3);
    let tight = Limits {
        pages: 0,
        ..Limits::UNLIMITED
    };
    w.jobs.set_limits(w.who[1], tight).unwrap();
    assert_eq!(w.put(1, Some(0), &[1]), Err(VmoError::Quota));
    assert_eq!(w.state(0), Some(PageState::Clean), "the page stayed clean");
    assert_eq!(w.vmos.payer_of(w.pv.id, 0), Some(w.who[0]));
    assert_eq!((w.pages(0), w.pages(1), w.bytes(1)), (3, 0, 0));
    // growth: the writer is charged for the page it adds, and refused
    assert_eq!(w.put(1, None, &[1; 5000]), Err(VmoError::Quota));
    assert_eq!(w.content(), 3 * PAGE, "the file did not grow");
    assert_eq!((w.pages(0), w.pages(1)), (3, 0));
}

#[test]
fn a_server_at_its_limit_leaves_clean_pages_with_their_payer_and_drops_them() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 3);
    for p in 0..3 {
        w.put(1, Some(p * PAGE), &[1]).unwrap();
    }
    assert_eq!((w.pages(0), w.pages(1)), (0, 3));
    // the server has room for one page only
    let one = Limits {
        pages: 1,
        ..Limits::UNLIMITED
    };
    w.jobs.set_limits(w.who[0], one).unwrap();
    let (cleaned, unpaid) = w.writeback();
    assert_eq!((cleaned, unpaid), (3, 2));
    assert_eq!((w.pages(0), w.pages(1)), (1, 2));
    for p in 0..3 {
        assert_eq!(w.state(p), Some(PageState::Clean), "page {p} is clean");
    }
    // the server drops what it could not take: the writer is credited
    let mut dropped = 0;
    for p in 0..3 {
        if w.vmos.payer_of(w.pv.id, p) == Some(w.who[1]) {
            assert_eq!(
                w.vmos.decommit(&mut w.mm, &mut w.jobs, w.pv.id, p, 1),
                Ok(1)
            );
            dropped += 1;
        }
    }
    assert_eq!(dropped, 2);
    assert_eq!((w.pages(0), w.pages(1)), (1, 0));
    assert_eq!(w.bytes(1), 0);
    assert_eq!(w.vmos.payer_counts(w.pv.id), Some((0, 0)));
}

#[test]
fn a_dead_writers_pages_are_credited_when_they_are_written_back() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 2);
    w.put(1, Some(0), &[1]).unwrap();
    // the writer's own use of its job goes (nothing holds the job but the page's entry): the entry's use keeps its record
    let dead = w.who[1];
    w.jobs.release(dead);
    assert!(w.jobs.usage(dead).is_some(), "its pages keep its record");
    assert_eq!(w.pages(1), 1);
    assert_eq!(w.writeback(), (1, 0));
    assert_eq!(w.pages(0), 2);
    assert!(
        w.jobs.usage(dead).is_none(),
        "and the record goes with the last page"
    );
}

#[test]
fn an_unpaid_page_dirtied_by_a_second_job_leaves_the_first() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 2);
    w.put(1, Some(0), &[1]).unwrap();
    let one = Limits {
        pages: 0,
        ..Limits::UNLIMITED
    };
    w.jobs.set_limits(w.who[0], one).unwrap();
    assert_eq!(w.writeback(), (1, 1), "unpaid: the server has no room");
    assert_eq!((w.pages(0), w.pages(1)), (1, 1));
    // the clean page the first writer pays for is dirtied by the second: it moves to the second
    w.put(2, Some(0), &[2]).unwrap();
    assert_eq!((w.pages(1), w.pages(2)), (0, 1));
    assert_eq!(w.vmos.payer_of(w.pv.id, 0), Some(w.who[2]));
}

#[test]
fn a_store_through_a_mapping_is_paid_by_the_job_of_the_space() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 2);
    let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    a.map_region(&mut w.vmos, BASE, 2, w.pv, 0, Perms::RW)
        .unwrap();
    // (a metered space has its tables built when its regions are made: read both pages first, then meter the space)
    for p in 0..2 {
        a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + p * PAGE,
            Access::Read,
        )
        .unwrap();
    }
    a.set_meter(w.who[2]);
    a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Write)
        .unwrap();
    assert_eq!(w.state(0), Some(PageState::Dirty));
    assert_eq!((w.pages(0), w.pages(2)), (1, 1));
    // and a store of a space with no room is the quota's refusal, the page clean
    let tight = Limits {
        pages: 0,
        ..Limits::UNLIMITED
    };
    w.jobs.set_limits(w.who[2], tight).unwrap();
    assert_eq!(
        a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + PAGE,
            Access::Write
        ),
        Err(FaultError::Quota)
    );
    assert_eq!(w.state(1), Some(PageState::Clean));
    assert_eq!((w.pages(0), w.pages(2)), (1, 1));
}

#[test]
fn a_big_file_that_goes_gives_each_page_back_to_its_payer_in_batches() {
    // (more than a step of pages: the VMO dies in batches, `drain_dying`, not at once)
    let pages = kcore::aspace::RANGE_STEP as u64 * 3;
    let mut w = W::new([Limits::UNLIMITED; 3]);
    w.put(1, None, &vec![1u8; (pages * PAGE) as usize]).unwrap();
    // page 5 is dirtied by the second writer after a writeback, so that one is clean (the server's) and some pages are dirty by the first
    assert_eq!((w.pages(0), w.pages(1)), (0, pages));
    w.writeback();
    assert_eq!((w.pages(0), w.pages(1)), (pages, 0));
    for p in (0..pages).step_by(3) {
        w.put(1 + (p / 3 % 2) as usize, Some(p * PAGE), &[2])
            .unwrap();
    }
    let (a, b) = (w.pages(1), w.pages(2));
    assert_eq!(a + b + w.pages(0), pages);
    assert!(a > 0 && b > 0);
    w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    while w
        .vmos
        .drain_dying(&mut w.mm, &mut w.jobs, kcore::aspace::RANGE_STEP)
    {}
    for j in 0..3 {
        assert_eq!(w.pages(j), 0, "job {j}'s pages came back");
        assert_eq!(w.bytes(j), 0, "job {j}'s bytes came back");
    }
}

#[test]
fn a_write_refused_at_its_second_run_leaves_the_ledger_as_it_was() {
    // pages 0 and 2 are clean and the server's, page 1 is dirty: two runs move; the writer has room for one page
    let mut w = clean_file([Limits::UNLIMITED; 3], 3);
    w.put(0, Some(PAGE), &[1]).unwrap();
    w.jobs
        .set_limits(
            w.who[1],
            Limits {
                pages: 1,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let before = (w.pages(0), w.pages(1), w.bytes(1));
    assert_eq!(
        w.put(1, Some(0), &vec![9u8; 3 * PAGE as usize]),
        Err(VmoError::Quota)
    );
    assert_eq!((w.pages(0), w.pages(1), w.bytes(1)), before);
    assert_eq!(w.vmos.payer_counts(w.pv.id), Some((0, 0)));
    assert_eq!(w.vmos.payer_of(w.pv.id, 0), Some(w.who[0]));
}

/// STR6: the count of a job's dirty pages moves with the pages (a write, a writeback, a cut), the entry of the VMO goes with the last page, and a search of the job's subtree finds what is left.
#[test]
fn the_dirty_count_follows_the_pages_and_the_entry_goes_with_the_last() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 4);
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 0);
    assert_eq!(w.jobs.dirty_pick(JobId::ROOT, &[]), None);
    w.put(1, Some(0), &[1]).unwrap();
    w.put(2, Some(PAGE), &[1]).unwrap();
    w.put(2, Some(2 * PAGE), &[1]).unwrap();
    assert_eq!(
        (w.jobs.dirty_paid(w.who[1]), w.jobs.dirty_paid(w.who[2])),
        (1, 2)
    );
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 3);
    // a wait at the root finds a VMO below it, in either sibling
    let (place, uid) = w
        .jobs
        .dirty_pick(JobId::ROOT, &[])
        .expect("pages below the root");
    assert_eq!(place, w.pv.id);
    assert!(uid != 0);
    assert!(
        w.jobs.dirty_pick(w.who[0], &[]).is_none(),
        "the server has none under it"
    );
    assert_eq!(w.jobs.dirty_pick(w.who[1], &[]).map(|x| x.0), Some(w.pv.id));
    // written back: the pages go back to the server, the counts and entries go, the parent's list drops them
    w.writeback();
    for j in 0..3 {
        assert_eq!(
            w.jobs.dirty_paid(w.who[j]),
            0,
            "job {j} after the writeback"
        );
        assert!(
            w.jobs.dirty_entries(w.who[j]).is_empty(),
            "no entry left for {j}"
        );
    }
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 0);
    assert_eq!(
        w.jobs.dirty_pick(JobId::ROOT, &[]),
        None,
        "nothing is left to find"
    );
}

/// STR6: a writer refused at a job's limit is told which job refused (`Jobs::take_refusal`), whether that is its own job or one above it, and a descent from that job finds the dirty pages of a sibling
/// below it; with none below it, the descent finds nothing (the write then fails at once).
#[test]
fn a_refusal_names_the_level_and_the_descent_finds_a_sibling_subtree() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 4);
    w.put(2, Some(0), &[1]).unwrap();
    // the root has room for what is charged now and no more: writer 1's new page is refused at the root
    let now = w.jobs.usage(JobId::ROOT).unwrap().get(Resource::Pages);
    w.jobs
        .set_limits(
            JobId::ROOT,
            Limits {
                pages: now,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let _ = w.jobs.take_refusal();
    assert_eq!(w.put(1, None, &[1; 100]), Err(VmoError::Quota));
    assert_eq!(w.jobs.take_refusal(), Some(JobId::ROOT));
    assert_eq!(w.jobs.take_refusal(), None, "taken once");
    // the dirty page of the sibling is what a wait at the root asks to have written
    let (place, uid) = w.jobs.dirty_pick(JobId::ROOT, &[]).unwrap();
    assert_eq!(place, w.pv.id);
    // (a VMO set aside is not found again: the wait goes on to the next, and with none left fails)
    assert_eq!(w.jobs.dirty_pick(JobId::ROOT, &[uid]), None);
    // and its own limit: refused at its own job
    w.jobs.set_limits(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.jobs
        .set_limits(
            w.who[1],
            Limits {
                pages: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    assert_eq!(w.put(1, Some(PAGE), &[1]), Err(VmoError::Quota));
    assert_eq!(w.jobs.take_refusal(), Some(w.who[1]));
    assert_eq!(
        w.jobs.dirty_pick(w.who[1], &[]),
        None,
        "nothing dirty below it"
    );
    assert_eq!(w.jobs.dirty_paid(w.who[1]), 0);
    // the wait succeeds: the sibling's page is written back, its charge goes back to the server's job, the root's count falls to 0 (the writer's job's own limit is a different level: the root's use did not change, so nothing is credited there)
    let paid_before = w.jobs.dirty_paid(JobId::ROOT);
    assert!(paid_before > 0);
    let (cleaned, unpaid) = w.writeback();
    assert_eq!((cleaned > 0, unpaid), (true, 0));
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 0);
    assert_eq!(
        w.jobs.dirty_pick(JobId::ROOT, &[]),
        None,
        "nothing is left to ask for: a write now fails at once"
    );
}

/// A writer waiting (`waiting` raised, as `Level::arrive` does) at job `j`.
fn wait_at(w: &W, j: JobId) {
    w.jobs
        .dirty_with(j, |l, _| {
            l.waiting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .unwrap();
}

/// The levels on the stack of levels owed a wake (taking them off), and the pages owed a wake at `j`.
fn owed(w: &W, j: JobId) -> (u64, bool) {
    let owed = w
        .jobs
        .dirty_with(j, |l, _| l.owed.load(std::sync::atomic::Ordering::SeqCst))
        .unwrap();
    (owed, owed > 0)
}

/// STR6 re-review F1: a write-back moves a writer's charge to the server's job, both under the root. No room comes at the root (its use does not change) or above: the level is not credited
/// the pages, **but a count that reaches 0 still owes every writer a wake**, or a writer waiting there would sleep for a page that will never give it room. Below the common ancestor the
/// writer's own level is credited the page as before.
///
/// Mutation check: take the `|| now == 0` out of `dirty_sub_to` and the root assertion fails (no level is owed a wake).
#[test]
fn a_count_that_reaches_0_wakes_everyone_even_where_no_room_came() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 4);
    w.put(1, Some(PAGE + 5), &[9; 10]).unwrap();
    w.put(2, Some(2 * PAGE), &[9; 10]).unwrap();
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 2);
    assert!(!w.jobs.dirty_wake_pending());
    wait_at(&w, JobId::ROOT);
    wait_at(&w, w.who[1]);
    // (page 1 only, a partial write-back: the root's count stays above 0 and no room came there)
    w.vmos.writeback_begin(w.pv.id, 1, 1).unwrap();
    assert_eq!(w.vmos.writeback_done(w.pv.id, 1, 1).unwrap(), 1);
    w.vmos.writeback_repay(&mut w.jobs, w.pv.id, 1, 1).unwrap();
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 1);
    assert_eq!(
        owed(&w, JobId::ROOT),
        (0, false),
        "no room at the root, and pages are left: no wake"
    );
    assert_eq!(
        owed(&w, w.who[1]),
        (1, true),
        "the writer's own level reached 0: every writer there (one) is woken"
    );
    // (the last page: the root's count reaches 0, and its writer is woken though no room came)
    wait_at(&w, JobId::ROOT);
    w.vmos.writeback_begin(w.pv.id, 2, 1).unwrap();
    assert_eq!(w.vmos.writeback_done(w.pv.id, 2, 1).unwrap(), 1);
    w.vmos.writeback_repay(&mut w.jobs, w.pv.id, 2, 1).unwrap();
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 0);
    assert_eq!(
        owed(&w, JobId::ROOT),
        (2, true),
        "the count reached 0: the two writers linked at the root are woken, and find QUOTA"
    );
    assert!(w.jobs.dirty_wake_pending(), "and the level is on the stack");
}

/// STR6 second re-review F1: the credit of a VMO that **ends** (`Jobs::dirty_sub_ending`, which the drains' runs call) owes a wake to every writer linked at each level it credits, though the count
/// stays above 0: a writer that picked the VMO and was ended by its end (BAD_HANDLE) sleeps for this credit alone, and a first-come-first-served wake of fewer than the writers waiting might pass it
/// by. An ordinary credit of the same page owes one.
///
/// Mutation check: make `dirty_sub_ending` call `dirty_sub_to` and the first assertion fails.
#[test]
fn the_end_of_a_vmo_owes_a_wake_to_every_writer_waiting() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 4);
    w.put(1, Some(PAGE + 5), &[9; 10]).unwrap();
    w.put(2, Some(2 * PAGE), &[9; 10]).unwrap();
    let uid = w.jobs.dirty_entries(w.who[1])[0].0;
    wait_at(&w, JobId::ROOT);
    wait_at(&w, JobId::ROOT);
    w.jobs.dirty_sub_ending(w.who[1], uid, 1);
    assert_eq!(
        w.jobs.dirty_paid(JobId::ROOT),
        1,
        "a page is left: the count is not 0"
    );
    assert_eq!(
        owed(&w, JobId::ROOT).0,
        2,
        "the end of a VMO owes every writer linked a wake (two), not as many as pages (one), and no more than the writers linked"
    );
    while w.jobs.dirty_wake_pop().is_some() {}
    w.jobs.dirty_with(JobId::ROOT, |l, _| {
        l.owed.store(0, std::sync::atomic::Ordering::SeqCst)
    });
    // (an ordinary credit of one page, with the count staying above 0, owes one wake though two writers are linked)
    w.jobs.dirty_attach(w.who[2], 777, 0).unwrap();
    w.jobs.dirty_add(w.who[2], 777, 1);
    let uid2 = w
        .jobs
        .dirty_entries(w.who[2])
        .iter()
        .find(|e| e.0 != 777)
        .unwrap()
        .0;
    w.jobs.dirty_sub(w.who[2], uid2, 1);
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 1);
    assert_eq!(
        owed(&w, JobId::ROOT).0,
        1,
        "an ordinary credit of one page owes one wake"
    );
}

/// STR6 third re-review F1 (the wake storm): the wake an ending credit owes is **the number of writers linked when it is made**, not more, however many pages the credit has: two writers linked and a
/// credit of one page owes two; the next credit, made when no writer is linked, owes nothing.
#[test]
fn the_wake_of_an_ending_credit_is_bounded_by_the_writers_linked() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 4);
    w.put(1, Some(PAGE + 5), &[9; 10]).unwrap();
    w.put(2, Some(2 * PAGE), &[9; 10]).unwrap();
    let uid = w.jobs.dirty_entries(w.who[1])[0].0;
    for _ in 0..12 {
        wait_at(&w, JobId::ROOT);
    }
    w.jobs.dirty_sub_ending(w.who[1], uid, 1);
    assert_eq!(
        owed(&w, JobId::ROOT).0,
        12,
        "twelve linked: twelve owed, nothing like 2^40"
    );
}

/// A file whose `pages` pages are dirty by writer 1, another VMO's page dirty by writer 2 (so that no count reaches 0 when the file goes), and `waiters` writers linked at the root.
fn file_with_waiters(pages: u64, waiters: u64) -> W {
    let mut w = W::new([Limits::UNLIMITED; 3]);
    w.put(1, None, &vec![1u8; (pages * PAGE) as usize]).unwrap();
    w.jobs.dirty_attach(w.who[2], 999, 0).unwrap();
    w.jobs.dirty_add(w.who[2], 999, 1);
    for _ in 0..waiters {
        wait_at(&w, JobId::ROOT);
    }
    w
}

/// STR6 third re-review F3: the end of a **small** VMO (`free_committed`) owes every writer linked a wake, though the count stays above 0.
///
/// Mutation check: `DirtyRun::ending()` at `free_committed` made `DirtyRun::new()`: the assertion fails (one page, so one wake).
#[test]
fn the_end_of_a_small_vmo_wakes_every_writer_waiting() {
    let mut w = file_with_waiters(1, 5);
    w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    w.vmos.drain_all(&mut w.mm, &mut w.jobs);
    assert_eq!(
        w.jobs.dirty_paid(JobId::ROOT),
        1,
        "the other VMO's page is left"
    );
    assert_eq!(
        owed(&w, JobId::ROOT).0,
        5,
        "five linked: five owed, not one page's worth"
    );
}

/// STR6 third re-review F3: the end of a **big** VMO (`drain_dying`, in slices of `RANGE_STEP` pages, `drain_pages`) owes every writer a wake at its last slice, and the slices before it the pages
/// that came back: the wake is bounded by the writers linked and the pages.
///
/// Mutation check: `DirtyRun::ending()` at `drain_pages` made `DirtyRun::new()` (or the `set_ending` call taken out): the lower bound fails.
#[test]
fn the_end_of_a_big_vmo_wakes_every_writer_waiting() {
    let pages = kcore::aspace::RANGE_STEP as u64 * 3 + 1;
    let mut w = file_with_waiters(pages, 1000);
    w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    while w
        .vmos
        .drain_dying(&mut w.mm, &mut w.jobs, kcore::aspace::RANGE_STEP)
    {}
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 1);
    let o = owed(&w, JobId::ROOT).0;
    assert!(o >= 1000, "every writer linked is owed one: {o}");
    assert!(
        o <= 1000 + pages,
        "and no more than the writers and the pages: {o}"
    );
}

/// STR6 third re-review F1: a search that meets its step bound says so (`Capped`), and does not read as "nothing to ask".
#[test]
fn a_search_that_is_capped_says_so() {
    let w = file_with_waiters(1, 0);
    use kcore::job::Search;
    assert!(matches!(
        w.jobs.dirty_search(JobId::ROOT, &[], 1000),
        Search::Found(..)
    ));
    assert_eq!(w.jobs.dirty_search(JobId::ROOT, &[], 0), Search::Capped);
    let (_, uid) = w.jobs.dirty_pick(JobId::ROOT, &[]).unwrap();
    assert_eq!(
        w.jobs.dirty_search(
            JobId::ROOT,
            &[
                kcore::job::Aside::new(uid, None).unwrap(),
                kcore::job::Aside::new(999, None).unwrap()
            ],
            1000
        ),
        Search::None
    );
}

/// STR6 fourth re-review F1: a writer's pages all go in an **earlier slice** of a big VMO's drain, and the last slice credits nothing at that level. The slice that removes the (VMO, payer) entry is the
/// ending credit (it is the event a writer that picked the entry sleeps for): every writer linked is owed a wake there, not the one page.
///
/// Mutation check: make the slices ordinary credits (`DirtyRun::new()` in `drain_pages`): `owed` is 1. (`all` whatever `removed` says is caught by `a_payer_with_a_page_in_each_of_several_slices_wakes_each_writer_once`.)
#[test]
fn the_slice_that_removes_a_payers_entry_wakes_every_writer_waiting() {
    let pages = kcore::aspace::RANGE_STEP as u64 * 3 + 1;
    let mut w = clean_file([Limits::UNLIMITED; 3], pages);
    w.put(1, Some(0), &[7]).unwrap();
    w.jobs.dirty_attach(w.who[2], 999, 0).unwrap();
    w.jobs.dirty_add(w.who[2], 999, 1);
    for _ in 0..5 {
        wait_at(&w, JobId::ROOT);
    }
    w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    while w
        .vmos
        .drain_dying(&mut w.mm, &mut w.jobs, kcore::aspace::RANGE_STEP)
    {}
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 1, "the other entry is left");
    assert_eq!(owed(&w, JobId::ROOT).0, 5, "five linked: five owed");
}

/// STR6 fifth re-review: the search says which job's entry it found, and a writer that asked a VMO that ended checks **that entry** (`dirty_entry_held`: one lock take, no walk) before it sleeps for its
/// removal. Pick, then a repay removes the entry with an ordinary credit, then the VMO is released: the entry is gone and nothing is coming for the writer (it looks at the charge again).
#[test]
fn the_entry_a_writer_picked_is_found_gone_after_a_repay_and_the_end() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 4);
    w.put(1, Some(PAGE + 5), &[9; 10]).unwrap();
    w.put(2, Some(2 * PAGE), &[9; 10]).unwrap();
    let kcore::job::Search::Found(_, uid, job) =
        w.jobs
            .dirty_search(w.who[1], &[], kcore::job::DIRTY_SEARCH_STEPS)
    else {
        panic!("an entry");
    };
    assert_eq!(job, w.who[1], "the payer's own job");
    assert!(w.jobs.dirty_entry_held(job, uid));
    w.writeback();
    assert!(!w.jobs.dirty_entry_held(job, uid), "removed by the repay");
    w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    w.vmos.drain_all(&mut w.mm, &mut w.jobs);
    assert!(!w.jobs.dirty_entry_held(job, uid));
}

/// STR6 fourth re-review F3: one ending that settles more than once (the pages alternate between two writers: a run per change of payer) owes **at most the writers linked**, not the sum.
#[test]
fn an_ending_that_settles_many_times_owes_no_more_than_the_writers_linked() {
    for waiters in [5u64, 12] {
        let mut w = W::new([Limits::UNLIMITED; 3]);
        for p in 0..8u64 {
            w.put(1 + (p % 2) as usize, Some(p * PAGE), &[1]).unwrap();
        }
        w.jobs.dirty_attach(w.who[2], 999, 0).unwrap();
        w.jobs.dirty_add(w.who[2], 999, 1);
        for _ in 0..waiters {
            wait_at(&w, JobId::ROOT);
        }
        w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
        w.vmos.drain_all(&mut w.mm, &mut w.jobs);
        assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 1);
        assert_eq!(
            owed(&w, JobId::ROOT).0,
            waiters,
            "{waiters} linked: that many owed"
        );
    }
}

/// STR6 fifth re-review F3: one payer with a page in **each of several slices** of a big VMO's drain, `W` writers linked, and between the slices the wake run with the woken writers linked again at the back
/// (so `W` are always linked): the wakes made are no more than `W` for the one entry that is removed, plus the one page each earlier slice credited.
///
/// Mutation check: make `dirty_sub_core` apply `all` whether or not it removed the entry (`let all = all;`): every slice owes everyone and the total is `3 W`.
#[test]
fn a_payer_with_a_page_in_each_of_several_slices_wakes_each_writer_once() {
    let step = kcore::aspace::RANGE_STEP as u64;
    let waiters = 12usize;
    let mut w = clean_file([Limits::UNLIMITED; 3], step * 3);
    for p in 0..3 {
        w.put(1, Some(p * step * PAGE), &[7]).unwrap();
    }
    w.jobs.dirty_attach(w.who[2], 999, 0).unwrap();
    w.jobs.dirty_add(w.who[2], 999, 1);
    for _ in 0..waiters {
        wait_at(&w, JobId::ROOT);
    }
    w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    let mut wakes = 0usize;
    loop {
        let more = w
            .vmos
            .drain_dying(&mut w.mm, &mut w.jobs, kcore::aspace::RANGE_STEP);
        // (the memory worker: the wake owed, in batches of eight, and each woken writer linked again at the back, so that `waiters` are linked again when the next slice credits)
        wakes += w
            .jobs
            .dirty_with(JobId::ROOT, |l, _| {
                let mut q = kcore::dirty::VecDQueue::default();
                for i in 0..waiters {
                    q.name(i, i as u64 + 1);
                    q.nodes.push((i, i as u64 + 1));
                }
                let mut woke = 0usize;
                loop {
                    let mut out = [0u64; 8];
                    let (n, more) = l.wake(&mut q, &mut out);
                    woke += n;
                    for t in out.iter().take(n) {
                        let id = usize::try_from(*t).unwrap() - 1;
                        q.rearm(id);
                        q.nodes.push((id, *t));
                        l.waiting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    if !more {
                        break;
                    }
                }
                woke
            })
            .unwrap();
        while w.jobs.dirty_wake_pop().is_some() {}
        if !more {
            break;
        }
    }
    assert!(
        wakes <= waiters + 2,
        "the removal owes everyone once, the two earlier slices a page each: {wakes}"
    );
    assert!(
        wakes >= waiters,
        "every writer is woken for the removal: {wakes}"
    );
}

/// STR6 sixth re-review: the search finds the entry of a VMO that is **dying** (released, its drain not yet done), names the payer job, and `any_entry_held` of the set-aside VMO that ended is true until the
/// drain removes the entry; a VMO set aside that did not end (no job recorded) never counts; a uid that does not fit [`kcore::job::Aside`] is refused.
#[test]
fn an_ended_vmos_entry_is_held_until_its_drain_removes_it() {
    use kcore::job::{Aside, Search};
    let pages = kcore::aspace::RANGE_STEP as u64 * 2;
    let mut w = W::new([Limits::UNLIMITED; 3]);
    w.put(1, None, &vec![1u8; (pages * PAGE) as usize]).unwrap();
    w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    // (dying: a slice of the drain taken, the rest still there)
    assert!(w
        .vmos
        .drain_dying(&mut w.mm, &mut w.jobs, kcore::aspace::RANGE_STEP));
    let Search::Found(_, uid, job) =
        w.jobs
            .dirty_search(w.who[1], &[], kcore::job::DIRTY_SEARCH_STEPS)
    else {
        panic!("the dying VMO's entry is found");
    };
    assert_eq!(job, w.who[1]);
    let ended = Aside::new(uid, Some(job)).unwrap();
    let plain = Aside::new(uid, None).unwrap();
    assert!(w.jobs.any_entry_held(&[ended]));
    assert!(
        !w.jobs.any_entry_held(&[plain]),
        "a VMO that did not end is not a reason to sleep"
    );
    assert!(!w.jobs.any_entry_held(&[]));
    w.vmos.drain_all(&mut w.mm, &mut w.jobs);
    assert!(
        !w.jobs.any_entry_held(&[ended]),
        "the drain removed the entry"
    );
    assert_eq!((ended.uid(), ended.ended_job()), (uid, Some(job.index())));
    assert_eq!((plain.uid(), plain.ended_job()), (uid, None));
    assert!(Aside::new(1 << Aside::UID_BITS, None).is_none());
}
