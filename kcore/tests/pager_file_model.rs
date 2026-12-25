//! STR3, STR16: a file VMO a pager made (FILE) against a byte vector, under random operations: positional writes and appends (past the end too: the gap reads zeros), reads, growths by size, cuts
//! (`set_content_size_step` and the drop of the pages past the new end, dirty ones too, **inside a page too**), the pager's writeback of dirty pages (a run or a page at a time, in any order, some
//! left dirty), the kernel's reclaim and the server's decommit of pages, **stores by fault** (a touch of a hole is a page the kernel makes), and a pager that supplies pages **nobody asked for**.
//!
//! **The pager is adversarial** (STR16): it never truncates its disk at a cut, so its store keeps the old bytes of every page it ever wrote back (the bytes past a cut inside a page too); a page it
//! never wrote back is **poison**, 0xA5 in every byte. It supplies what is on its disk, whatever the kernel's contents are meant to be. After every operation the length equals the model's and
//! every byte read equals the model's: the kernel zeroes in its own what the amendment calls zeros. And **every request names a page the pager holds** (written back since its last cut: `holds`):
//! the kernel asks only for what the pager has, and a supply of any other page is not taken. **A job is charged exactly for the pages the VMO holds**; and when the VMO is released every charge has come
//! back. A PRIVATE child of the file is made at the start and read at the end: what it did not write is the file's, short at the end.
//!
//! Mutation checks (run by hand on the 2026-12-21 build, all ten fail this model; number 7 only since the pager ends some writebacks with one call over the whole file, `wide_done`):
//! 1. `need_of` ignores the watermark (STR3 as built: delete its `zero_filled` test): a request for a page the pager does not hold.
//! 2. `held` not lowered at a growth or a cut (`Vmo::move_content`): stale bytes after a cut and a regrowth.
//! 3. a supply above the watermark taken (`supply_page`'s `zero_filled` test): a poisoned or stale page shows.
//! 4. no zeroing from the watermark or `z` at a supply (`supply_page`'s `from`): the stale bytes of a cut inside a page show.
//! 5. `PAGER_HAS` not set at `writeback_done` (`pager_holds_more`'s `set_mark`): a reclaimed written-back page above a hole reads zeros.
//! 6. `Owed` kept across a cut (`clear_span_run`: a cut leaves an owed page): a regrowth asks for a page the pager does not hold.
//! 7. the rise passing over an absent page, or over a page whose `z` is below 4096 (`pager_holds_more`'s stop rule): a hole is asked for, or stale bytes show.
//! 8. a supply into an owed page not given the mark (`supply_page`'s `put_marked`): data lost at the second reclaim.
//! 9. `z` dropped when an owed page comes back as a frame (`PageMap::insert_marked`): stale bytes after a decommit of the page.
//! 10. the rise made at the dirtying instead of at `writeback_done` (`mark_written` raising the watermark): a hole is asked for.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{
    Access, AddressSpace, ChildMode, FaultError, FileAt, Put, VmoError, VmoRef, Vmos,
};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use std::collections::{BTreeSet, HashMap};

const PAGE: u64 = 4096;
const BASE: u64 = 0xffff_ffd0_0000_0000;
const TOP: u64 = 30 * PAGE;
const POISON: u8 = 0xa5;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    a: AddressSpace,
    job: JobId,
    pv: VmoRef,
    /// The pager's disk: the bytes of each page it has ever written back. **Never truncated.**
    disk: HashMap<u64, Vec<u8>>,
    /// The pages the pager holds: written back since its last cut (a cut keeps those that start below the new end).
    holds: BTreeSet<u64>,
    /// The requests the kernel made, and the pages they named.
    asked: u64,
}

impl W {
    fn new() -> W {
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut vmos = Vmos::new();
        vmos.reserve_one().unwrap();
        let pv = vmos
            .create_pager_file_in(&mut jobs, job, (7, None), 1, (0, 1), vmos.host_uids(1), 0)
            .unwrap();
        let mut mm = Mm {
            db: FrameDb::new(4000, 200_000),
            mem: FakeMem::default(),
        };
        let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        a.map_region(&mut vmos, BASE, TOP / PAGE, pv, 0, Perms::RW)
            .unwrap();
        W {
            mm,
            vmos,
            jobs,
            a,
            job,
            pv,
            disk: HashMap::new(),
            holds: BTreeSet::new(),
            asked: 0,
        }
    }

    /// What the pager has for page `p`: what it wrote back (stale bytes included), else poison.
    fn pager_bytes(&self, p: u64) -> Vec<u8> {
        self.disk
            .get(&p)
            .cloned()
            .unwrap_or_else(|| vec![POISON; PAGE as usize])
    }

    /// Supply page `p` with `bytes` from a source VMO of its own (released after: a supply that is not taken leaves the source its page). Returns whether the pager's page was taken.
    fn supply_bytes(&mut self, p: u64, bytes: &[u8]) -> bool {
        let src = self.vmos.create(&mut self.jobs, 1).id;
        self.vmos
            .write(&mut self.mm, &mut self.jobs, src, 0, bytes)
            .unwrap();
        let before = self.vmos.committed_pages(self.pv.id).unwrap();
        let r = self
            .vmos
            .supply(&mut self.mm, &mut self.jobs, self.pv.id, p, 1, src, 0);
        assert_eq!(r, Ok(1));
        let taken = self.vmos.committed_pages(self.pv.id).unwrap() > before;
        let _ = self.vmos.release(&mut self.mm, &mut self.jobs, src);
        taken
    }

    /// The pager answers the need the last refusal posted: every page of the run that is still absent is supplied from the disk. **Every page it is asked for is a page it holds.**
    fn serve(&mut self) {
        let need = self.vmos.take_need().expect("a refusal posts its need");
        assert_eq!(need.vmo, self.pv, "the need names the file");
        let end = self.vmos.file_end_pages(self.pv.id).unwrap();
        assert!(
            need.page < end,
            "a page at or past the end of the file is never asked for"
        );
        assert!(
            need.page + u64::from(need.pages) <= end,
            "a run never extends past the end of the file"
        );
        self.asked += 1;
        for p in need.page..need.page + u64::from(need.pages) {
            if self.vmos.page_state(self.pv.id, p).is_some() {
                continue;
            }
            assert!(
                self.holds.contains(&p),
                "the kernel asked for page {p}, which the pager does not hold (holds {:?})",
                self.holds
            );
            let bytes = self.pager_bytes(p);
            assert!(
                self.supply_bytes(p, &bytes),
                "a page the pager holds is taken"
            );
        }
    }

    fn write(&mut self, off: Option<u64>, data: &[u8]) -> (usize, u64) {
        let mut at = FileAt::NEW;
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
                Ok(Some(x)) => return x,
                Ok(None) => {}
                Err(VmoError::NeedPager) => self.serve(),
                Err(e) => panic!("a write: {e:?}"),
            }
        }
    }

    fn read(&mut self, id: u64, off: u64, n: usize) -> Vec<u8> {
        let mut at = FileAt::NEW;
        let mut out = vec![0xeeu8; n];
        loop {
            match self
                .vmos
                .file_read_step(&mut self.mm, id, off, &mut out, &mut at)
            {
                Ok(Some(got)) => {
                    out.truncate(got);
                    return out;
                }
                Ok(None) => {}
                Err(VmoError::NeedPager) => self.serve(),
                Err(e) => panic!("a read: {e:?}"),
            }
        }
    }

    /// A touch of page `page` of the mapped file, as a thread's access: a request is served and the touch made again. `Err` for a page past the end.
    fn fault(&mut self, page: u64, write: bool) -> Result<(), FaultError> {
        let access = if write { Access::Write } else { Access::Read };
        loop {
            match self.a.handle_fault(
                &mut self.mm,
                &mut self.vmos,
                &mut self.jobs,
                BASE + page * PAGE,
                access,
            ) {
                Ok(_) => return Ok(()),
                // (STR22: a store goes dirty only with the server's grant: the pager grants the page the store named, and the store is made again)
                Err(FaultError::NeedPager(need)) if need.page >= kcore::pager::GRANT_KEY => {
                    let _ = self.vmos.take_need();
                    let page = need.page - kcore::pager::GRANT_KEY;
                    self.vmos
                        .trap_grant(&mut self.jobs, self.pv.id, 7, (page, page + 1))
                        .unwrap();
                }
                Err(FaultError::NeedPager(_)) => self.serve(),
                Err(e) => return Err(e),
            }
        }
    }

    /// `vmo_set_content_size` of the server: the sections, and the drop of what a cut leaves. **The pager's disk is not touched.**
    fn set_content(&mut self, bytes: u64) {
        let old = self.vmos.file_content(self.pv.id).unwrap().0;
        let mut at = FileAt::NEW;
        while !self
            .vmos
            .set_content_size_step(&mut self.mm, &mut self.jobs, self.pv.id, bytes, 6, &mut at)
            .unwrap_or_else(|e| panic!("set_content_size {bytes}: {e:?}"))
        {}
        if let Some((first, end)) = at.cut_range() {
            self.a
                .unmap_vmo_pages(&mut self.mm, self.pv, first, end - first);
            self.vmos
                .file_cut_run(&mut self.mm, &mut self.jobs, self.pv.id)
                .unwrap();
        }
        if bytes < old {
            // (the pager keeps its disk as it was; what it holds is what starts below the new end)
            self.holds.retain(|&p| p * PAGE < bytes);
        }
    }

    /// The pager's writeback: the dirty runs are listed; of each run, now and then, none; else begun, the frames copied to the disk, and ended whole or page by page in any order.
    fn writeback(&mut self, rng: &mut Rng, model: &mut Vec<u8>) {
        let end = self.vmos.file_end_pages(self.pv.id).unwrap();
        let mut out = [(0u64, 0u64); 64];
        let (n, _) = self
            .vmos
            .dirty_query(self.pv.id, 0, end.max(1), &mut out)
            .unwrap();
        let wide = rng.chance(30);
        for (i, &(first, count)) in out.iter().take(n).enumerate() {
            if rng.chance(25) {
                continue;
            }
            self.vmos.writeback_begin(self.pv.id, first, count).unwrap();
            // (the call takes the write permission off every mapping of the range before it answers: a store after this faults, and is seen)
            self.a
                .write_protect_vmo_range(&mut self.mm, self.pv, first, count);
            for p in first..first + count {
                let mut page = vec![0u8; PAGE as usize];
                self.vmos
                    .read(&mut self.mm, self.pv.id, p * PAGE, &mut page)
                    .unwrap();
                self.disk.insert(p, page);
                self.holds.insert(p);
            }
            // (the copy is made: a cut or a growth now leaves the pager's copy with the old bytes past it, and the end of the writeback must not take it for whole)
            if i + 1 == n && rng.chance(35) {
                // (a cut, then a regrowth: the bytes in between are zeros, whatever the pager's copy shows)
                let s = size(rng);
                self.set_content(s);
                model.resize(s as usize, 0);
                let s = s + rng.below(2 * PAGE);
                self.set_content(s);
                model.resize(s as usize, 0);
            }
            if wide {
                // (ended by one call over the whole file, below)
            } else if rng.chance(50) {
                self.vmos
                    .writeback_done(&mut self.jobs, self.pv.id, first, count)
                    .unwrap();
            } else {
                let mut order: Vec<u64> = (first..first + count).collect();
                for i in (1..order.len()).rev() {
                    order.swap(i, rng.below(i as u64 + 1) as usize);
                }
                for p in order {
                    self.vmos
                        .writeback_done(&mut self.jobs, self.pv.id, p, 1)
                        .unwrap();
                }
            }
        }
        if wide {
            self.wide_done();
        }
    }

    /// A pager that ends a window wider than what it wrote (here: the whole file): the pages of it that are not in transit are no page it holds, and the watermark must not rise over them.
    fn wide_done(&mut self) {
        let end = self.vmos.file_end_pages(self.pv.id).unwrap();
        if end > 0 {
            self.vmos
                .writeback_done(&mut self.jobs, self.pv.id, 0, end)
                .unwrap();
        }
    }

    fn content(&self) -> u64 {
        self.vmos.file_content(self.pv.id).unwrap().0
    }

    fn pages_used(&self) -> u64 {
        self.jobs.usage(self.job).unwrap().get(Resource::Pages)
    }
}

/// A size near a page boundary or anywhere, so that cuts and growths land inside pages as often as on them.
fn size(rng: &mut Rng) -> u64 {
    match rng.below(3) {
        0 => rng.below(TOP),
        1 => (rng.below(30) * PAGE + rng.below(5)).min(TOP),
        _ => (rng.below(30) * PAGE).saturating_sub(rng.below(5)),
    }
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut w = W::new();
    let mut model: Vec<u8> = Vec::new();
    let mut child: Option<(VmoRef, Vec<u8>)> = None;
    // (a child is charged its whole size when it is made, and holds it until it is released)
    let mut child_paid = 0u64;
    for step in 0..300 {
        let ctx = format!("seed {seed} step {step}");
        let op = rng.below(16);

        match op {
            0..=2 => {
                let off = rng.below(TOP);
                let n = 1 + rng.below(9000) as usize;
                let d: Vec<u8> = (0..n).map(|_| 1 + rng.below(255) as u8).collect();
                let (got, at) = w.write(Some(off), &d);
                assert_eq!((got, at), (n, off), "{ctx}: write");
                let end = off as usize + n;
                if model.len() < end {
                    model.resize(end, 0);
                }
                model[off as usize..end].copy_from_slice(&d);
            }
            3 => {
                let n = 1 + rng.below(5000) as usize;
                let d: Vec<u8> = (0..n).map(|_| 1 + rng.below(255) as u8).collect();
                let at = model.len() as u64;
                assert_eq!(w.write(None, &d), (n, at), "{ctx}: append");
                model.extend_from_slice(&d);
            }
            4 | 5 => {
                let off = rng.below(TOP);
                let n = 1 + rng.below(9000) as usize;
                let from = (off as usize).min(model.len());
                let to = (off as usize + n).min(model.len());
                let got = w.read(w.pv.id, off, n);
                let want = &model[from..to];
                let bad = (0..got.len().max(want.len())).find(|&i| got.get(i) != want.get(i));
                assert!(
                    bad.is_none(),
                    "{ctx}: read at {off} of {n}: first difference at byte {} (file byte {}): got {:?}, want {:?}",
                    bad.unwrap_or(0),
                    off + bad.unwrap_or(0) as u64,
                    bad.and_then(|i| got.get(i)),
                    bad.and_then(|i| want.get(i))
                );
            }
            6 | 7 => {
                // a cut or a growth by size (the same call), on a page or inside one
                let s = size(&mut rng);
                w.set_content(s);
                model.resize(s as usize, 0);
            }
            8 => {
                w.writeback(&mut rng, &mut model);
            }
            9 => {
                // the kernel's reclaim and the server's decommit of pages (a dirty page is kept: BAD_STATE in the call)
                let end = w.vmos.file_end_pages(w.pv.id).unwrap();
                if end > 0 {
                    let p = rng.below(end);
                    let n = 1 + rng.below(3).min(end - p - 1);
                    w.a.unmap_vmo_pages(&mut w.mm, w.pv, p, n);
                    let _ = w.vmos.decommit(&mut w.mm, &mut w.jobs, w.pv.id, p, n);
                }
            }
            10 => {
                // the pager supplies a page nobody asked for, with what its store has (stale bytes, or poison for a page it never wrote): a page it does not hold is not taken
                let p = rng.below(31);
                let bytes = w.pager_bytes(p);
                let present = w.vmos.page_state(w.pv.id, p).is_some();
                let taken = w.supply_bytes(p, &bytes);
                let end = w.vmos.file_end_pages(w.pv.id).unwrap();
                assert!(
                    !taken || (!present && p < end && w.holds.contains(&p)),
                    "{ctx}: a supply of page {p} the pager does not hold was taken"
                );
            }
            11 | 12 => {
                // a store by fault: a hole is a page the kernel makes; the byte is stored through the frame, as the access that faulted
                let end = w.vmos.file_end_pages(w.pv.id).unwrap().min(TOP / PAGE);
                if end > 0 {
                    let p = rng.below(end);
                    assert_eq!(
                        w.fault(p, true),
                        Ok(()),
                        "{ctx}: the store's fault at page {p} of {end}, content {}",
                        w.content()
                    );
                    let at = p * PAGE + rng.below(PAGE);
                    if (at as usize) < model.len() {
                        let v = 1 + rng.below(255) as u8;
                        let (pfn, own) = w.vmos.frame_info(w.pv.id, p).expect("the page is there");
                        assert!(own, "{ctx}: a page stored to is writable: page {p} state {:?} content {} end {}", w.vmos.page_state(w.pv.id, p), w.content(), end);
                        use kcore::pagetable::PhysMem;
                        w.mm.mem.write_bytes((pfn << 12) + at % PAGE, &[v]);
                        model[at as usize] = v;
                    }
                }
            }
            13 => {
                // a read fault: a hole is a clean zero page, charged to the job
                let end = w.vmos.file_end_pages(w.pv.id).unwrap().min(TOP / PAGE);
                if end > 0 {
                    let p = rng.below(end);
                    assert_eq!(w.fault(p, false), Ok(()), "{ctx}: the load's fault");
                }
            }
            _ => {
                if child.is_none() && !model.is_empty() {
                    // a PRIVATE child of the file at this moment, as long as the file now is
                    let pages = (model.len() as u64).div_ceil(PAGE);
                    let c = w
                        .vmos
                        .child_prepare(
                            &mut w.jobs,
                            w.pv.id,
                            0,
                            pages,
                            w.job,
                            ChildMode::Private,
                            w.vmos.host_uids(2),
                        )
                        .unwrap();
                    w.vmos
                        .child_attach(&mut w.jobs, c.id, w.pv.id, 0, pages, ChildMode::Private);
                    child = Some((c, model.clone()));
                    child_paid = pages;
                }
            }
        }
        assert_eq!(w.content(), model.len() as u64, "{ctx}: the length");
        // (the job pays for exactly the pages the file holds, and the child's own pages: none here, the child wrote nothing)
        assert_eq!(
            w.pages_used(),
            w.vmos.committed_pages(w.pv.id).unwrap() + child_paid,
            "{ctx}: the charge is the pages the file holds, and the child's size"
        );
    }
    // the whole file reads as the model's
    let all = w.read(w.pv.id, 0, model.len().max(1) + 100);
    let bad = (0..all.len().max(model.len())).find(|&i| all.get(i) != model.get(i));
    assert!(
        bad.is_none(),
        "seed {seed}: the whole file differs at byte {bad:?}: got {:?}, want {:?}",
        bad.and_then(|i| all.get(i)),
        bad.and_then(|i| model.get(i))
    );
    // the child shows the file as it was where the file still is the same, and nothing past the end of the file now
    if let Some((c, then)) = child {
        let end = (model.len() as u64).div_ceil(PAGE) * PAGE;
        let size = (then.len() as u64).div_ceil(PAGE) * PAGE;
        for off in (0..size.min(end)).step_by(PAGE as usize) {
            // (the file may have changed since: only the shape is checked, that a read inside the file works and one past it is refused)
            let mut buf = [0u8; 4];
            let r = w.vmos.read(&mut w.mm, c.id, off, &mut buf);
            assert!(
                matches!(r, Ok(()) | Err(VmoError::NeedPager)),
                "seed {seed}: the child's read of a page inside the file: {r:?}"
            );
            if r.is_err() {
                w.vmos.take_need();
            }
        }
        if end < size {
            let mut buf = [0u8; 4];
            assert_eq!(
                w.vmos.read(&mut w.mm, c.id, end, &mut buf),
                Err(VmoError::OutOfRange),
                "seed {seed}: the child past the end of the file"
            );
            assert_eq!(w.vmos.take_need(), None);
        }
        let _ = w.vmos.release(&mut w.mm, &mut w.jobs, c.id);
    }
    // everything the file held goes back
    w.a.unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE)
        .unwrap();
    let _ = w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id);
    assert_eq!(w.pages_used(), 0, "seed {seed}: every charge came back");
}

#[test]
fn a_file_vmo_follows_a_byte_vector_under_cuts_and_growths() {
    for seed in 0..SEEDS {
        run(seed);
    }
}
