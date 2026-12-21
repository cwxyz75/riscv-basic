//! STR3: a file VMO a pager made (FILE) against a byte vector, under random operations: positional writes and appends (past the end too: the gap reads zeros), reads, growths and **cuts**
//! (`set_content_size_step` and the drop of the pages past the new end, dirty ones too), the pager's writeback of dirty pages to its own "disk", and the kernel's reclaim of clean pages. The
//! pager is emulated: it answers a request for a page from its disk (zeros for a page it never wrote), cleans the disk past a cut as a server does (`truncate`), and keeps whatever it
//! wrote back. After every operation the length equals the model's and every byte read equals the model's; **a job is charged exactly for the pages the VMO holds**; and when the VMO is
//! released every charge has come back. A PRIVATE child of the file is made at the start and read at the end: what it did not write is the file's, short at the end.
//!
//! Mutation check (run by hand, result in the PR): skip the zeroing of the page that holds the new end in `cut_begin` and of the old tail in `gap_cleared`: a cut then growth shows the old bytes.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{ChildMode, FileAt, Put, VmoError, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::Mm;
use std::collections::HashMap;

const PAGE: u64 = 4096;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
    pv: VmoRef,
    /// The pager's disk: the bytes of each page it has written back (a page it never wrote is zeros).
    disk: HashMap<u64, Vec<u8>>,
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
        W {
            mm: Mm {
                db: FrameDb::new(4000, 200_000),
                mem: FakeMem::default(),
            },
            vmos,
            jobs,
            job,
            pv,
            disk: HashMap::new(),
        }
    }

    /// The pager answers the need the last refusal posted: every page of the run that is still absent is supplied from the disk.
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
        for p in need.page..need.page + u64::from(need.pages) {
            if self.vmos.page_state(self.pv.id, p).is_some() {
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
            let r = self
                .vmos
                .supply(&mut self.mm, &mut self.jobs, self.pv.id, p, 1, src, 0);
            assert_eq!(r, Ok(1));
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

    /// `vmo_set_content_size` of the server: the sections, the drop of what a cut leaves, and the server's own cleaning of what is past the new end of its disk.
    fn set_content(&mut self, bytes: u64) {
        let old = self.vmos.file_content(self.pv.id).unwrap().0;
        let mut at = FileAt::NEW;
        while !self
            .vmos
            .set_content_size_step(&mut self.mm, &mut self.jobs, self.pv.id, bytes, 6, &mut at)
            .unwrap_or_else(|e| panic!("set_content_size {bytes}: {e:?}"))
        {}
        if at.cut_range().is_some() {
            self.vmos
                .file_cut_run(&mut self.mm, &mut self.jobs, self.pv.id)
                .unwrap();
        }
        if bytes < old {
            // (truncate: the disk keeps nothing past the new end, the partial last page cleaned past it)
            self.disk.retain(|&p, _| p * PAGE < bytes);
            if let Some(page) = self.disk.get_mut(&(bytes / PAGE)) {
                for b in page.iter_mut().skip((bytes % PAGE) as usize) {
                    *b = 0;
                }
            }
        }
    }

    /// The pager's writeback: every dirty run is begun, its frames copied to the disk, and ended.
    fn writeback(&mut self) {
        let end = self.vmos.file_end_pages(self.pv.id).unwrap();
        let mut out = [(0u64, 0u64); 64];
        let (n, _) = self
            .vmos
            .dirty_query(self.pv.id, 0, end.max(1), &mut out)
            .unwrap();
        for &(first, count) in out.iter().take(n) {
            self.vmos.writeback_begin(self.pv.id, first, count).unwrap();
            for p in first..first + count {
                let mut page = vec![0u8; PAGE as usize];
                self.vmos
                    .read(&mut self.mm, self.pv.id, p * PAGE, &mut page)
                    .unwrap();
                self.disk.insert(p, page);
            }
            self.vmos.writeback_done(self.pv.id, first, count).unwrap();
        }
    }

    fn content(&self) -> u64 {
        self.vmos.file_content(self.pv.id).unwrap().0
    }

    fn pages_used(&self) -> u64 {
        self.jobs.usage(self.job).unwrap().get(Resource::Pages)
    }
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut w = W::new();
    let mut model: Vec<u8> = Vec::new();
    let top = 30 * PAGE;
    let mut child: Option<(VmoRef, Vec<u8>)> = None;
    // (a child is charged its whole size when it is made, and holds it until it is released)
    let mut child_paid = 0u64;
    for step in 0..250 {
        let ctx = format!("seed {seed} step {step}");
        let op = rng.below(10);

        match op {
            0..=2 => {
                let off = rng.below(top);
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
                let off = rng.below(top);
                let n = 1 + rng.below(9000) as usize;
                let from = (off as usize).min(model.len());
                let to = (off as usize + n).min(model.len());
                assert_eq!(
                    w.read(w.pv.id, off, n),
                    model[from..to].to_vec(),
                    "{ctx}: read at {off} of {n}"
                );
            }
            6 => {
                // a cut (or a growth: the same call)
                let size = rng.below(top);
                w.set_content(size);
                model.resize(size as usize, 0);
            }
            7 => w.writeback(),
            8 => {
                // the kernel reclaims a clean page (a dirty one is kept: BAD_STATE in the call)
                let end = w.vmos.file_end_pages(w.pv.id).unwrap();
                if end > 0 {
                    let p = rng.below(end);
                    let _ = w.vmos.decommit(&mut w.mm, &mut w.jobs, w.pv.id, p, 1);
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
    assert_eq!(all, model, "seed {seed}: the whole file");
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
    let _ = w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id);
    assert_eq!(w.pages_used(), 0, "seed {seed}: every charge came back");
}

#[test]
fn a_file_vmo_follows_a_byte_vector_under_cuts_and_growths() {
    for seed in 0..SEEDS.min(120) {
        run(seed);
    }
}
