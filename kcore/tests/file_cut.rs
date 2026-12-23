//! STR24: a cut of the content size of **any file's VMO** (a VMO a File was made from, `Vmos::file_mark`, with or without a maker and whatever backs it) is one thing: the length moves first, the pages past it
//! go with every mapping of them (private copies keep what they own), the VMO's size in pages stays; a touch at or past the end of the last page that holds content, through a mapping of a File or of a private
//! copy of one, is `FaultError::PastEnd` (the PAGER exception) whatever backs the file; V4 still binds a mapping of the VMO itself by a stranger and no other; and a growth afterwards reads zeros.
//!
//! The model runs an ordinary file (RESERVE, as memfsd's, and not) against a byte vector, with a File's mapping in another job and a private copy that wrote a page of its own: after every step the bytes, the
//! pages held and the job's charge are the reference's, and a touch is `PastEnd` exactly past the last page that holds content.
//!
//! Mutation checks (run by hand, the results in the PR): (1) `set_content_size_step` cuts only a pager's file (`is_filed` -> `is_pager`): every test here that cuts fails; (2) `found_past_end` judges by the VMO's
//! pages (`file_end` without `FB_FILED`): `a_touch_past_the_end...` and the model fail; (3) `cut_strangers` skipped (`cut_window` always `None`): `a_mapping_of_the_vmo_itself_by_a_stranger_binds_a_cut` fails.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{
    Access, AddressSpace, ChildMode, FaultError, FileAt, Put, VmoError, VmoRef, Vmos,
};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const PAGE: u64 = 4096;
const BASE: u64 = 0xffff_ffd0_0000_0000;
const PAGES: u64 = 16;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    /// The file server's job, which owns the VMO; the owner 7 of its own mappings.
    job: JobId,
    /// A client's job, and the owner 9 of its mappings.
    other: JobId,
    id: VmoRef,
    /// The client's space: a File's mapping of the whole VMO (`viewed`).
    b: AddressSpace,
    reserve: bool,
}

fn world(reserve: bool, content: u64, file: bool) -> W {
    let mut mm = Mm {
        db: FrameDb::new(4000, 3000),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let other = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_with(&mut jobs, PAGES, job, reserve, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    let mut node = 0;
    let mut nodes = kcore::hold::UnlinkedNodes::default();
    node = kcore::hold::HoldNodes::make(&mut nodes).unwrap_or(node);
    vmos.file_rec_ensure(id.id, &mut node).unwrap();
    if file {
        vmos.file_mark(id.id);
    }
    let mut b = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    b.set_owner_fresh(9);
    b.map_region(&mut vmos, BASE, PAGES, id, 0, Perms::RW)
        .unwrap();
    if file {
        assert!(b.set_viewed(&mut vmos, BASE));
    }
    let mut w = W {
        mm,
        vmos,
        jobs,
        job,
        other,
        id,
        b,
        reserve,
    };
    w.set_content(content).unwrap();
    w
}

impl W {
    fn job_of(&self) -> impl Fn(u64) -> Option<JobId> {
        let (job, other) = (self.job, self.other);
        move |o| match o {
            7 => Some(job),
            9 => Some(other),
            _ => None,
        }
    }
    fn charged(&self) -> u64 {
        self.jobs.usage(self.job).unwrap().get(Resource::Pages)
    }
    fn held(&self) -> u64 {
        self.vmos.committed_pages(self.id.id).unwrap()
    }
    /// `vmo_set_content_size` as the kernel runs it: V4's look for a mapping of the VMO itself (`ksys::cut_strangers`), the sections, then the drop of the pages a cut leaves, the mappings cleared first.
    fn set_content(&mut self, bytes: u64) -> Result<(), VmoError> {
        if let Some((first, pages)) = self.vmos.cut_window(self.id.id, bytes) {
            let job_of = self.job_of();
            if self
                .vmos
                .maps_other_job_plain(self.id.id, (first, pages), self.job, &job_of)
            {
                return Err(VmoError::HasChildren); // (the kernel's BAD_STATE)
            }
        }
        let mut at = FileAt::NEW;
        while !self.vmos.set_content_size_step(
            &mut self.mm,
            &mut self.jobs,
            self.id.id,
            bytes,
            5,
            &mut at,
        )? {}
        if let Some((first, end)) = at.cut_range() {
            self.b
                .unmap_vmo_pages(&mut self.mm, self.id, first, end - first);
            self.vmos
                .file_cut_run(&mut self.mm, &mut self.jobs, self.id.id)?;
        }
        Ok(())
    }
    fn len(&self) -> u64 {
        self.vmos.file_content(self.id.id).unwrap().0
    }
    /// Write `data` at `off` as memfs does: grow first (the gap is zeros), commit a RESERVE VMO's pages, write.
    fn put(&mut self, off: u64, data: &[u8]) {
        let end = off + data.len() as u64;
        if end > self.len() {
            self.set_content(end).unwrap();
        }
        if self.reserve {
            let (f, l) = (off / PAGE, end.div_ceil(PAGE));
            self.vmos
                .commit(&mut self.mm, &mut self.jobs, self.id.id, f, l - f)
                .unwrap();
        }
        self.vmos
            .write(&mut self.mm, &mut self.jobs, self.id.id, off, data)
            .unwrap();
    }
    fn read(&mut self, off: u64, n: usize) -> Vec<u8> {
        let mut out = vec![0u8; n];
        self.vmos
            .read(&mut self.mm, self.id.id, off, &mut out)
            .unwrap();
        out
    }
    /// A touch through the client's File mapping.
    fn touch(&mut self, page: u64, access: Access) -> Result<(), FaultError> {
        self.b
            .handle_fault(
                &mut self.mm,
                &mut self.vmos,
                &mut self.jobs,
                BASE + page * PAGE,
                access,
            )
            .map(|_| ())
    }
}

#[test]
fn a_touch_past_the_end_of_a_file_is_one_fault_whatever_backs_it() {
    for reserve in [false, true] {
        let mut w = world(reserve, 5000, true);
        w.put(0, &[7u8; 5000]);
        // the page that holds the end, and the one before it, are the file's; a page past the last one that holds content is a fault, read or write
        assert_eq!(w.touch(1, Access::Read), Ok(()), "reserve {reserve}");
        for access in [Access::Read, Access::Write] {
            for p in [2, 3, PAGES - 1] {
                assert_eq!(
                    w.touch(p, access),
                    Err(FaultError::PastEnd),
                    "page {p}, reserve {reserve}"
                );
            }
        }
        // the file grows into the page: it is the file's, zeros
        w.set_content(3 * PAGE).unwrap();
        if !reserve {
            assert_eq!(w.touch(2, Access::Read), Ok(()));
        }
        // a VMO no File was made from reads zeros to the end of its pages, as it did
        let mut v = world(reserve, 5000, false);
        if !reserve {
            assert_eq!(v.touch(9, Access::Read), Ok(()), "not a file's VMO");
        }
    }
}

#[test]
fn a_cut_of_a_file_takes_the_pages_past_it_under_a_mapping_through_a_file() {
    for reserve in [false, true] {
        let mut w = world(reserve, 0, true);
        let data: Vec<u8> = (0..8 * PAGE as usize + 100)
            .map(|i| (i % 251) as u8)
            .collect();
        w.put(0, &data);
        for p in 0..9 {
            if !reserve || w.vmos.committed_pages(w.id.id).unwrap() > p {
                w.touch(p, Access::Read).unwrap();
            }
        }
        let held = w.held();
        assert_eq!(held, 9, "reserve {reserve}");
        // the client (another job) has the whole file mapped: the cut works
        w.set_content(2 * PAGE + 10).unwrap();
        assert_eq!(w.len(), 2 * PAGE + 10);
        assert_eq!(w.held(), 3, "the pages past the new end went");
        if reserve {
            assert_eq!(w.charged(), 3, "a RESERVE VMO's charge went with them");
        }
        assert_eq!(
            w.touch(2, Access::Read),
            Ok(()),
            "the page that holds the end is the file's"
        );
        assert_eq!(w.touch(3, Access::Read), Err(FaultError::PastEnd));
        assert_eq!(w.touch(8, Access::Write), Err(FaultError::PastEnd));
        assert_eq!(
            w.vmos.pages(w.id.id),
            Some(PAGES),
            "the size in pages does not move"
        );
        // (calls on a VMO handle are as before: a filed VMO a pager did not make is bounded by its pages, not its content: `vmo_read` and `vmo_write` by handle reach the pages past the end)
        assert_eq!(w.vmos.file_end_pages(w.id.id), Some(PAGES));
        // the tail of the last page was zeroed, and a growth afterwards reads zeros over everything cut
        assert_eq!(w.read(2 * PAGE + 10, 8), vec![0u8; 8]);
        w.set_content(9 * PAGE).unwrap();
        assert_eq!(w.read(2 * PAGE + 10, 1000), vec![0u8; 1000]);
        assert_eq!(
            w.read(5 * PAGE, 64),
            vec![0u8; 64],
            "the pages it took read zeros"
        );
        assert_eq!(w.read(0, 100), data[..100].to_vec(), "what stayed");
    }
}

#[test]
fn a_mapping_of_the_vmo_itself_by_a_stranger_binds_a_cut() {
    let mut w = world(true, 0, true);
    w.put(0, &[3u8; 6 * PAGE as usize]);
    // the client maps the VMO itself (not through a File): another job's mapping of pages that would go refuses the cut, and nothing changes
    let mut c = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    c.set_owner_fresh(9);
    c.map_region(&mut w.vmos, BASE, 6, w.id, 0, Perms::R)
        .unwrap();
    let before = (w.len(), w.held());
    assert_eq!(w.set_content(PAGE), Err(VmoError::HasChildren));
    assert_eq!((w.len(), w.held()), before, "nothing changed");
    // one that maps only pages that stay does not (and the File's mapping alone, the client's `w.b` of the whole file, `viewed`, does not bind it either)
    let mut w = world(true, 0, true);
    w.put(0, &[3u8; 6 * PAGE as usize]);
    let mut d = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    d.set_owner_fresh(9);
    d.map_region(&mut w.vmos, BASE, 2, w.id, 0, Perms::R)
        .unwrap();
    assert_eq!(w.set_content(2 * PAGE), Ok(()));
    assert_eq!(w.held(), 2);
    assert_eq!(
        w.set_content(PAGE),
        Err(VmoError::HasChildren),
        "page 1 is mapped by the stranger's own mapping"
    );
}

#[test]
fn a_vmo_no_file_was_made_from_keeps_its_pages_at_a_cut_of_its_content() {
    let mut w = world(false, 0, false);
    w.put(0, &[9u8; 4 * PAGE as usize]);
    w.set_content(PAGE).unwrap();
    assert_eq!(w.len(), PAGE);
    assert_eq!(w.held(), 4, "a content size that moves a number, as before");
    assert_eq!(w.vmos.cut_window(w.id.id, 0), None, "V4 has no look at it");
}

#[test]
fn a_private_copy_keeps_the_pages_it_owns_and_fails_past_the_end() {
    for reserve in [false, true] {
        let mut w = world(reserve, 0, true);
        w.put(0, &[0x31u8; 6 * PAGE as usize]);
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                w.id.id,
                0,
                6,
                w.other,
                ChildMode::Private,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos
            .child_attach(&mut w.jobs, c.id, w.id.id, 0, 6, ChildMode::Private);
        // (the copy is a File: made by `file_copy`, counted in its file; a mapping of it is not counted, and not `viewed`)
        assert!(w.vmos.child_outside(c.id, w.id.id, false));
        let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
        a.set_owner_fresh(11);
        a.map_region(&mut w.vmos, BASE, 6, c, 0, Perms::RW).unwrap();
        w.vmos.file_copy_mark(c.id); // (what `file_copy` does)
                                     // (a stranger's mapping of the copy does not bind the cut of the file)
        assert!(!w
            .vmos
            .maps_other_job_plain(w.id.id, (2, 4), w.job, &|o| Some(if o == 11 {
                w.other
            } else {
                w.job
            })));
        // the copy writes page 4 and reads page 1
        let touch = |w: &mut W, a: &mut AddressSpace, p: u64, acc: Access| {
            a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE + p * PAGE, acc)
                .map(|_| ())
        };
        assert_eq!(touch(&mut w, &mut a, 4, Access::Write), Ok(()));
        assert_eq!(touch(&mut w, &mut a, 1, Access::Read), Ok(()));
        // the cut: with a child and the mappings of the copy and of the client, it works
        w.set_content(2 * PAGE).unwrap();
        a.unmap_vmo_pages(&mut w.mm, c, 2, 4);
        assert_eq!(
            touch(&mut w, &mut a, 1, Access::Read),
            Ok(()),
            "inside: the file's"
        );
        assert_eq!(
            touch(&mut w, &mut a, 3, Access::Read),
            Err(FaultError::PastEnd),
            "a page the copy does not own, past the end"
        );
        assert_eq!(
            touch(&mut w, &mut a, 4, Access::Read),
            Ok(()),
            "the page the copy wrote stays its own"
        );
        // the file grows again: the copy's page is still its own, and what it never wrote reads zeros
        w.set_content(6 * PAGE).unwrap();
        assert_eq!(w.read(2 * PAGE, 16), vec![0u8; 16]);
        assert_eq!(w.read(5 * PAGE, 16), vec![0u8; 16]);
    }
}

#[test]
fn a_file_cut_model() {
    for seed in 0..SEEDS {
        for reserve in [false, true] {
            let mut rng = Rng::new(seed);
            let mut w = world(reserve, 0, true);
            let mut model: Vec<u8> = Vec::new();
            let max = (PAGES - 1) * PAGE;
            for step in 0..120 {
                match rng.below(5) {
                    // a write, past the end too (the gap is zeros)
                    0 | 1 => {
                        let off = rng.below(max - 600);
                        let n = 1 + rng.below(600) as usize;
                        let fill = 1 + rng.below(250) as u8;
                        let data = vec![fill; n];
                        w.put(off, &data);
                        let end = off as usize + n;
                        if model.len() < end {
                            model.resize(end, 0);
                        }
                        model[off as usize..end].copy_from_slice(&data);
                    }
                    // a cut, inside a page or on one
                    2 => {
                        let to = rng.below(model.len() as u64 + 1);
                        w.set_content(to).unwrap();
                        model.truncate(to as usize);
                    }
                    // a growth by size alone
                    3 => {
                        let to = (model.len() as u64 + rng.below(3 * PAGE)).min(max);
                        w.set_content(to).unwrap();
                        model.resize(to as usize, 0);
                    }
                    // a touch of any page through the File
                    _ => {
                        let p = rng.below(PAGES);
                        let inside = p < (model.len() as u64).div_ceil(PAGE);
                        let r = w.touch(p, Access::Read);
                        if inside {
                            assert!(
                                r == Ok(()) || (reserve && r == Err(FaultError::Uncommitted)),
                                "seed {seed} step {step}: page {p} is inside: {r:?}"
                            );
                        } else {
                            assert_eq!(
                                r,
                                Err(FaultError::PastEnd),
                                "seed {seed} step {step}: page {p} is past the end"
                            );
                        }
                    }
                }
                assert_eq!(
                    w.len(),
                    model.len() as u64,
                    "seed {seed} step {step}: the length"
                );
                assert_eq!(
                    w.read(0, model.len()),
                    model,
                    "seed {seed} step {step} reserve {reserve}: the bytes"
                );
                assert!(
                    w.held() <= (model.len() as u64).div_ceil(PAGE),
                    "seed {seed} step {step}: a page past the end is held ({} pages for {} bytes)",
                    w.held(),
                    model.len()
                );
                if reserve {
                    assert_eq!(w.charged(), w.held(), "seed {seed} step {step}: the charge");
                }
            }
            // the end: everything comes back
            let W {
                mut mm,
                mut vmos,
                mut jobs,
                job,
                id,
                b,
                ..
            } = w;
            b.destroy(&mut mm, &mut vmos, &mut jobs);
            let _ = vmos.release(&mut mm, &mut jobs, id.id);
            assert_eq!(
                jobs.usage(job).unwrap().get(Resource::Pages),
                0,
                "seed {seed}"
            );
        }
    }
}

/// STR24 (review): a stream write that grows the file while a cut's drop is under way (between its sections) is held off, for an ordinary file as for a pager's: it must not be acknowledged and then lose its bytes
/// to the cut's later slices.
#[test]
fn a_growing_write_is_held_off_while_a_cut_runs() {
    for reserve in [false, true] {
        let mut w = world(reserve, 0, true);
        w.put(0, &[7u8; 6 * PAGE as usize]);
        let mut at = FileAt::NEW;
        w.vmos
            .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, PAGE, 2, &mut at)
            .unwrap();
        assert!(
            at.cut_range().is_some(),
            "the cut's first section is done and its drop is still to run"
        );
        let mut wa = FileAt::NEW;
        let r = w.vmos.file_write_step(
            &mut w.mm,
            &mut w.jobs,
            w.id.id,
            Put {
                off: None,
                data: &[9u8; 3 * PAGE as usize],
                now: 3,
                more: 0,
            },
            &mut wa,
        );
        assert_eq!(
            r.err(),
            Some(VmoError::Busy),
            "reserve {reserve}: the write waits for the hold"
        );
        // a growth by size alone waits too
        let mut ga = FileAt::NEW;
        assert_eq!(
            w.vmos
                .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, 8 * PAGE, 2, &mut ga),
            Err(VmoError::Busy),
            "reserve {reserve}: a growth by size waits for the hold"
        );
        w.vmos
            .file_cut_run(&mut w.mm, &mut w.jobs, w.id.id)
            .unwrap();
        assert_eq!(w.len(), PAGE);
    }
}

/// STR24 (review): a File made of a child of a pager's VMO still asks the pager for a page it has not supplied (the climb notes the pager's node, not the filed child's).
#[test]
fn a_file_made_of_a_child_of_a_pagers_vmo_still_asks_the_pager() {
    let mut w = world(false, 0, false);
    w.vmos.reserve_one().unwrap();
    let p = w
        .vmos
        .create_pager_file_in(
            &mut w.jobs,
            w.job,
            (9, None),
            1,
            (8 * PAGE, 1),
            w.vmos.host_uids(3),
            0,
        )
        .unwrap();
    let c = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            p.id,
            0,
            8,
            w.job,
            ChildMode::Private,
            w.vmos.host_uids(4),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, c.id, p.id, 0, 8, ChildMode::Private);
    let mut node = 0;
    let mut nodes = kcore::hold::UnlinkedNodes::default();
    node = kcore::hold::HoldNodes::make(&mut nodes).unwrap_or(node);
    w.vmos.file_rec_ensure(c.id, &mut node).unwrap();
    w.vmos.file_mark(c.id);
    let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    a.set_owner_fresh(7);
    a.map_region(&mut w.vmos, BASE, 8, c, 0, Perms::RW).unwrap();
    let r = a.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        BASE + 2 * PAGE,
        Access::Read,
    );
    assert!(
        matches!(r, Err(FaultError::NeedPager { .. })),
        "the pager is asked, not zeros: {r:?}"
    );
}

/// STR24 (review B1): a copy of a copy of a File (`file_copy` takes a copy as its source) and a SNAPSHOT of a copy are made through a File though they are counted in no file: a stranger's mapping of one
/// does not hold off the cut (it would be a denial of every truncate), and a touch through one past the end is the PAGER exception.
#[test]
fn a_copy_of_a_copy_and_a_snapshot_of_one_are_made_through_a_file() {
    for snapshot in [false, true] {
        let mut w = world(true, 0, true);
        w.put(0, &[0x31u8; 6 * PAGE as usize]);
        let mk = |w: &mut W, src: u64, mode: ChildMode, uid: u64| {
            let c = w
                .vmos
                .child_prepare(&mut w.jobs, src, 0, 6, w.other, mode, w.vmos.host_uids(uid))
                .unwrap();
            w.vmos.child_attach(&mut w.jobs, c.id, src, 0, 6, mode);
            c
        };
        let fid = w.id.id;
        let c1 = mk(&mut w, fid, ChildMode::Private, 2);
        assert!(w.vmos.child_outside(c1.id, w.id.id, false));
        w.vmos.file_copy_mark(c1.id); // (what `file_copy` does)
                                      // a copy of the copy: counted in nothing (its source is no File `file_create` made)
        let c2 = if snapshot {
            mk(&mut w, c1.id, ChildMode::Snapshot, 3)
        } else {
            let c = mk(&mut w, c1.id, ChildMode::Private, 3);
            w.vmos.file_copy_mark(c.id);
            c
        };
        let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
        a.set_owner_fresh(11);
        a.map_region(&mut w.vmos, BASE, 6, c2, 0, Perms::RW)
            .unwrap();
        let (j, o) = (w.job, w.other);
        let job_of = move |x: u64| Some(if x == 11 { o } else { j });
        assert!(
            !w.vmos.maps_other_job_plain(w.id.id, (1, 5), w.job, &job_of),
            "snapshot {snapshot}: a stranger's mapping of a copy of a copy holds nothing off"
        );
        w.set_content(PAGE + 10).unwrap();
        let r = a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + 3 * PAGE,
            Access::Read,
        );
        assert_eq!(
            r.map(|_| ()),
            Err(FaultError::PastEnd),
            "snapshot {snapshot}"
        );
    }
}

/// STR24 (review S4): a mapping of the VMO itself reads zeros past the end of a file's VMO (it is judged by the VMO's pages, as before), a page a store through it left past the end is dropped by the
/// next cut (`cut_reach`), and what was stored past the end, in the last page or beyond, reads zeros after a growth.
#[test]
fn a_mapping_of_the_vmo_itself_is_not_judged_by_the_end_and_what_it_stores_past_it_is_cut() {
    let mut w = world(false, 0, true);
    w.put(0, &[5u8; 2 * PAGE as usize]);
    let mut d = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    d.set_owner_fresh(7);
    d.map_region(&mut w.vmos, BASE, PAGES, w.id, 0, Perms::RW)
        .unwrap();
    w.set_content(PAGE + 10).unwrap();
    // (a mapping of the VMO itself: not a File's, so a page past the end is zeros, and a store makes it)
    for p in [4u64, 9] {
        let r = d.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + p * PAGE,
            Access::Write,
        );
        assert_eq!(r.map(|_| ()), Ok(()), "page {p} of the VMO itself");
    }
    // (the stores themselves, at the level of a kernel copy: bytes past the end in the last page and in a page past it)
    w.vmos
        .write(&mut w.mm, &mut w.jobs, w.id.id, PAGE + 100, &[0xAB; 50])
        .unwrap();
    w.vmos
        .write(&mut w.mm, &mut w.jobs, w.id.id, 4 * PAGE + 7, &[0xCD; 20])
        .unwrap();
    assert!(w.held() >= 3, "pages past the end are held: {}", w.held());
    // the next cut takes every one of them (the range reaches the last page the VMO holds)
    w.set_content(PAGE - 5).unwrap();
    assert_eq!(w.held(), 1, "nothing is held past the new end");
    w.set_content(8 * PAGE).unwrap();
    assert_eq!(
        w.read(PAGE - 5, 5 * PAGE as usize)[..],
        vec![0u8; 5 * PAGE as usize][..]
    );
    assert_eq!(w.read(4 * PAGE, 64), vec![0u8; 64]);
}
