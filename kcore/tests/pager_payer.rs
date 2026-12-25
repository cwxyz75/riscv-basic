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
                cleaned += self
                    .vmos
                    .writeback_done(&mut self.jobs, self.pv.id, at, n)
                    .unwrap();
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
    // (STR6: the count of pages a writer pays for, per job and in the root above them: a recount of the model's table)
    for j in 1..3 {
        let want = t.values().filter(|&&x| x == j).count() as u64;
        assert_eq!(w.jobs.dirty_paid(w.who[j]), want, "{ctx}: job {j}'s count");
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

/// STR16 review F3: a page above the watermark that a writer paid for and the pager wrote back is marked (the pager holds it), and a server with no room leaves it clean and the writer's. Its
/// decommit (or a reclaim) leaves the page owed, **after** the writer is credited: the writer's pages and counts go back to 0 and no payer entry stays on a slot with no frame.
///
/// Mutation check: take `self.unpay(jobs, pg, run)` out of `clear_span_run` before `leave_owed` (call `leave_owed` first) and the writer's pages stay 1.
#[test]
fn a_writer_paid_marked_page_left_owed_by_a_decommit_credits_the_writer() {
    let mut w = W::new([Limits::UNLIMITED; 3]);
    w.put(1, Some(20 * PAGE), &[7; 100]).unwrap();
    assert_eq!((w.pages(0), w.pages(1)), (0, 1));
    // (the server has no room for a page now)
    let none = Limits {
        pages: 0,
        ..Limits::UNLIMITED
    };
    w.jobs.set_limits(w.who[0], none).unwrap();
    assert_eq!(
        w.writeback(),
        (1, 1),
        "the server has no room: the page stays the writer's, clean"
    );
    assert_eq!(w.vmos.payer_of(w.pv.id, 20), Some(w.who[1]));
    assert_eq!(w.vmos.page_owed(w.pv.id, 20), None, "it has its frame");
    assert_eq!(
        w.vmos.decommit(&mut w.mm, &mut w.jobs, w.pv.id, 20, 1),
        Ok(1)
    );
    assert_eq!(
        w.vmos.page_owed(w.pv.id, 20),
        Some(4096),
        "the pager's page is owed, in place"
    );
    assert_eq!((w.pages(0), w.pages(1)), (0, 0), "the writer is credited");
    assert_eq!(w.jobs.dirty_paid(w.who[1]), 0);
    assert_eq!(
        w.vmos.payer_counts(w.pv.id),
        Some((0, 0)),
        "no payer entry stays on a slot with no frame"
    );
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
    // (STR22: a store goes dirty only with the server's grant, which it gave for both pages)
    w.vmos.trap_grant(&mut w.jobs, w.pv.id, 7, (0, 2)).unwrap();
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

/// STR6: the count of a job's dirty pages moves with the pages (a write, a writeback, a cut) and each ancestor's with it.
#[test]
fn the_dirty_count_follows_the_pages() {
    let mut w = clean_file([Limits::UNLIMITED; 3], 4);
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 0);
    w.put(1, Some(0), &[1]).unwrap();
    w.put(2, Some(PAGE), &[1]).unwrap();
    w.put(2, Some(2 * PAGE), &[1]).unwrap();
    assert_eq!(
        (w.jobs.dirty_paid(w.who[1]), w.jobs.dirty_paid(w.who[2])),
        (1, 2)
    );
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 3);
    assert_eq!(
        w.jobs.dirty_paid(w.who[0]),
        0,
        "the server has none under it"
    );
    // written back: the pages go back to the server, and the counts go
    w.writeback();
    for j in 0..3 {
        assert_eq!(
            w.jobs.dirty_paid(w.who[j]),
            0,
            "job {j} after the writeback"
        );
    }
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 0);
}

/// STR25: a write refused at a job's limit is told which job refused (`Jobs::take_refusal`), whether that is its own job or one above it, and the count of that job (the pages of its whole subtree, a
/// sibling's too) is what the answer's `a2` says: above 0 while the sibling's page is not written back, 0 for a job with none below it and after the write-back.
#[test]
fn a_refusal_names_the_level_and_its_count_is_the_answer() {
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
    assert!(
        w.jobs.dirty_paid(JobId::ROOT) > 0,
        "the sibling's dirty page is below the job that refused"
    );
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
        w.jobs.dirty_paid(w.who[1]),
        0,
        "nothing dirty at or below it"
    );
    // the sibling's page is written back: its charge goes back to the server's job, the root's count falls to 0
    let (cleaned, unpaid) = w.writeback();
    assert_eq!((cleaned > 0, unpaid), (true, 0));
    assert_eq!(w.jobs.dirty_paid(JobId::ROOT), 0);
}

// STR16: a store into a hole is a page the kernel makes, charged to the storer; a store into a read-faulted zero page moves the page's charge to the storer; both are the server's again at the writeback.
#[test]
fn a_store_into_a_hole_is_paid_by_the_storer_and_goes_back_at_the_writeback() {
    let mut w = W::new([Limits::UNLIMITED; 3]);
    {
        let mut at = FileAt::NEW;
        while !w
            .vmos
            .set_content_size_step(&mut w.mm, &mut w.jobs, w.pv.id, 8 * PAGE, 5, &mut at)
            .unwrap()
        {}
    }
    let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    a.map_region(&mut w.vmos, BASE, 8, w.pv, 0, Perms::RW)
        .unwrap();
    // (the load of page 1 by the space of job 0, the server's: a clean zero page, the VMO's job's)
    a.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        BASE + PAGE,
        Access::Read,
    )
    .unwrap();
    assert_eq!((w.pages(0), w.pages(1), w.pages(2)), (1, 0, 0));
    a.set_meter(w.who[2]);
    // (STR22: the server grants both pages the stores below go dirty in)
    for p in [1, 3] {
        w.vmos
            .trap_grant(&mut w.jobs, w.pv.id, 7, (p, p + 1))
            .unwrap();
    }
    // a store to the absent hole page 3: made by the kernel, charged to the storer, dirty, listed
    a.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        BASE + 3 * PAGE,
        Access::Write,
    )
    .unwrap();
    assert_eq!(w.state(3), Some(PageState::Dirty));
    assert_eq!((w.pages(0), w.pages(2)), (1, 1), "the page is the storer's");
    assert_eq!(w.vmos.take_need(), None);
    // a store to the clean zero page 1 (a transfer): the charge moves from the server to the storer
    a.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        BASE + PAGE,
        Access::Write,
    )
    .unwrap();
    assert_eq!(w.state(1), Some(PageState::Dirty));
    assert_eq!((w.pages(0), w.pages(2)), (0, 2));
    assert_eq!(w.vmos.payer_of(w.pv.id, 1), Some(w.who[2]));
    assert_eq!(w.vmos.payer_of(w.pv.id, 3), Some(w.who[2]));
    let mut out = [(0u64, 0u64); 8];
    assert_eq!(w.vmos.dirty_query(w.pv.id, 0, 8, &mut out), Ok((2, 2)));
    // the writeback gives both pages back to the server's job
    let (cleaned, _) = w.writeback();
    assert_eq!(cleaned, 2);
    assert_eq!(
        (w.pages(0), w.pages(2)),
        (2, 0),
        "the charge is the server's again"
    );
    // a store with no room is the quota's refusal, at once and with no request: nothing changed (the page is granted: the grant is the server's, the room the storer's)
    w.vmos.trap_grant(&mut w.jobs, w.pv.id, 7, (5, 6)).unwrap();
    w.jobs
        .set_limits(
            w.who[2],
            Limits {
                pages: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    assert_eq!(
        a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + 5 * PAGE,
            Access::Write
        ),
        Err(FaultError::Quota)
    );
    assert_eq!(w.state(5), None);
    assert_eq!((w.pages(0), w.pages(2)), (2, 0));
    assert_eq!(w.vmos.take_need(), None);
    a.unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE)
        .unwrap();
    w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    while w
        .vmos
        .drain_dying(&mut w.mm, &mut w.jobs, kcore::aspace::RANGE_STEP)
    {}
    for j in 0..3 {
        assert_eq!(w.pages(j), 0, "job {j}");
    }
}
