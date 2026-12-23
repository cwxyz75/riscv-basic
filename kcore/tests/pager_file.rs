//! STR3: a file VMO a pager made with FILE (`Vmos::create_pager_file_in`): the largest size, a content size, and the end-of-file rules: a touch at or past the end of the last page that
//! holds content asks the pager for nothing and fails; a write past it makes zero pages of its own and asks only for the old tail page; a cut works with children and mappings and
//! drops the pages past the new end, dirty ones too; the work of the dirty query does not depend on the size of the VMO.
//!
//! Mutation checks (run by hand, results in the PR): send the request past `last` (drop the `found_past_end` test in `plan_hit` and `need_of`'s file test: `a_touch_past_the_end...` fails);
//! skip the zero tail on a cut then growth (`cut_begin`'s zeroing and `gap_cleared`'s: `cut_then_grow_reads_zeros` and the model fail); let a write grow while a cut's hold is up
//! (`write_prepare`'s test of `holder.range`: `a_write_that_grows_waits_for_a_cut_to_end` fails).
mod common;
use common::FakeMem;
use kcore::aspace::{
    Access, AddressSpace, ChildMode, FaultError, FileAt, PageState, PagerNeed, Put, VmoError,
    VmoRef, Vmos,
};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const PAGE: u64 = 4096;
const BASE: u64 = 0xffff_ffd0_0000_0000;
const TOP_PAGES: u64 = abi::user::TOP / PAGE;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    a: AddressSpace,
    job: JobId,
    pv: VmoRef,
}

/// A file VMO of `content` bytes, its pager number 7, in a job of its own, mapped read-write at `BASE` over its first `map` pages.
fn world(content: u64, map: u64) -> W {
    let mut mm = Mm {
        db: FrameDb::new(4000, 3000),
        mem: FakeMem::default(),
    };
    let a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let pv = vmos
        .create_pager_file_in(
            &mut jobs,
            job,
            (7, None),
            0x77,
            (content, 3),
            vmos.host_uids(1),
            0,
        )
        .unwrap();
    let mut w = W {
        mm,
        vmos,
        jobs,
        a,
        job,
        pv,
    };
    if map > 0 {
        w.a.map_region(&mut w.vmos, BASE, map, pv, 0, Perms::RW)
            .unwrap();
    }
    w
}

impl W {
    fn pages_used(&self) -> u64 {
        self.jobs.usage(self.job).unwrap().get(Resource::Pages)
    }
    fn need(&self, page: u64) -> PagerNeed {
        PagerNeed {
            pager: 7,
            vmo: self.pv,
            page,
            pages: 1,
        }
    }
    /// The pager supplies page `page` of the file VMO with `fill`.
    fn supply(&mut self, page: u64, fill: u8) {
        let src = self.vmos.create(&mut self.jobs, 1).id;
        self.vmos
            .write(&mut self.mm, &mut self.jobs, src, 0, &[fill; 4096])
            .unwrap();
        assert_eq!(
            self.vmos
                .supply(&mut self.mm, &mut self.jobs, self.pv.id, page, 1, src, 0),
            Ok(1)
        );
    }
    fn read(&mut self, id: u64, off: u64, n: usize) -> Result<Vec<u8>, VmoError> {
        let mut buf = vec![0u8; n];
        self.vmos
            .read(&mut self.mm, id, off, &mut buf)
            .map(|()| buf)
    }
    /// One stream write of `data` (at `off`, or an append), run to its end: the pager's need, if one is posted, is returned.
    fn put(&mut self, off: Option<u64>, data: &[u8]) -> Result<(usize, u64), VmoError> {
        let mut at = FileAt::NEW;
        loop {
            if let Some(x) = self.vmos.file_write_step(
                &mut self.mm,
                &mut self.jobs,
                self.pv.id,
                Put {
                    off,
                    data,
                    now: 9,
                    more: 0,
                },
                &mut at,
            )? {
                return Ok(x);
            }
        }
    }
    /// `vmo_set_content_size` as the kernel runs it: the sections, then the drop of the pages a cut leaves (the mapping of this space cleared first, as part B of the call does).
    fn set_content(&mut self, bytes: u64) -> Result<(), VmoError> {
        let mut at = FileAt::NEW;
        while !self.vmos.set_content_size_step(
            &mut self.mm,
            &mut self.jobs,
            self.pv.id,
            bytes,
            11,
            &mut at,
        )? {}
        if let Some((first, end)) = at.cut_range() {
            self.a
                .unmap_vmo_pages(&mut self.mm, self.pv, first, end - first);
            self.vmos
                .file_cut_run(&mut self.mm, &mut self.jobs, self.pv.id)?;
        }
        Ok(())
    }
}

#[test]
fn a_file_vmo_has_the_largest_size_and_a_content_size() {
    let w = world(5000, 4);
    assert_eq!(w.vmos.pages(w.pv.id), Some(TOP_PAGES));
    assert_eq!(w.vmos.file_content(w.pv.id), Some((5000, 3)));
    assert_eq!(w.vmos.file_end_pages(w.pv.id), Some(2));
    assert!(w.vmos.is_pager(w.pv.id));
    assert_eq!(
        w.pages_used(),
        0,
        "nothing is charged until a page is supplied"
    );
    // (a content size above the largest size is refused, and makes nothing)
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    vmos.reserve_one().unwrap();
    assert_eq!(
        vmos.create_pager_file_in(
            &mut jobs,
            JobId::ROOT,
            (7, None),
            1,
            (abi::user::TOP + 1, 0),
            vmos.host_uids(1),
            0
        ),
        Err(VmoError::OutOfRange)
    );
}

#[test]
fn a_touch_past_the_end_fails_and_asks_the_pager_for_nothing() {
    let mut w = world(5000, 4);
    // page 1 holds the end: asked for as any page is
    assert_eq!(
        w.a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + PAGE,
            Access::Read
        ),
        Err(FaultError::NeedPager(w.need(1)))
    );
    assert_eq!(w.vmos.take_need(), Some(w.need(1)));
    // page 2 is past it: a fault fails at once, whatever the access, and no request is made
    for access in [Access::Read, Access::Write] {
        assert_eq!(
            w.a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE + 2 * PAGE, access),
            Err(FaultError::PastEnd)
        );
        assert_eq!(
            w.vmos.take_need(),
            None,
            "a touch past the end asks nothing"
        );
    }
    // a kernel copy and a commit are refused the same way
    assert_eq!(w.read(w.pv.id, 2 * PAGE, 8), Err(VmoError::OutOfRange));
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(
        w.vmos
            .write(&mut w.mm, &mut w.jobs, w.pv.id, 2 * PAGE, &[1]),
        Err(VmoError::OutOfRange),
        "a write by handle makes no page past the end either (only a stream write does, in the section that moves the length)"
    );
    assert_eq!(
        w.vmos.commit(&mut w.mm, &mut w.jobs, w.pv.id, 5, 1),
        Err(VmoError::OutOfRange)
    );
    assert_eq!(w.vmos.take_need(), None);
    // and the touch still fails
    assert_eq!(
        w.a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + 2 * PAGE,
            Access::Read
        ),
        Err(FaultError::PastEnd)
    );
}

#[test]
fn a_growing_write_asks_for_nothing() {
    // (STR16: STR3 asked for the old tail page; the kernel's zeros past the end make that unnecessary, and a server's own write past the end could not have waited for itself)
    let mut w = world(5000, 0);
    // the end is inside page 1, which nobody has supplied (reclaimed first): a write far past the end asks for nothing
    assert_eq!(w.put(Some(100_000), &[7u8; 10]), Ok((10, 100_000)));
    assert_eq!(
        w.vmos.take_need(),
        None,
        "no request: the tail is zeroed by the watermark"
    );
    assert_eq!(
        w.vmos.committed_pages(w.pv.id),
        Some(1),
        "only the page the write made"
    );
    assert_eq!(w.vmos.file_content(w.pv.id).unwrap().0, 100_010);
    // the page that holds the old end is the pager's below the old end: asked for when read, and the pager's stale bytes past the end are zeroed at the supply
    assert_eq!(w.read(w.pv.id, 5000, 8), Err(VmoError::NeedPager));
    assert_eq!(w.vmos.take_need(), Some(w.need(1)));
    w.supply(1, 0x55);
    let tail = w.read(w.pv.id, 5000, (2 * PAGE - 5000) as usize).unwrap();
    assert!(
        tail.iter().all(|&b| b == 0),
        "the old tail reads zeros whatever the pager supplied"
    );
    assert_eq!(
        w.read(w.pv.id, 4096, 8).unwrap(),
        vec![0x55; 8],
        "the bytes before the old end are the pager's"
    );
    // the write's page is the VMO's own, and the pages between are the kernel's zeros: read with no request, and nothing made
    assert_eq!(w.read(w.pv.id, 100_000, 10).unwrap(), vec![7u8; 10]);
    assert_eq!(w.vmos.page_state(w.pv.id, 24), Some(PageState::Dirty));
    assert_eq!(w.read(w.pv.id, 3 * PAGE, 8).unwrap(), vec![0u8; 8]);
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(2));
    // an append that starts inside the last page writes into it: the plan asks for that page, once (the bytes before the old end are the pager's), and not for the pages the write adds
    let mut w = world(5000, 0);
    assert_eq!(
        w.put(None, &vec![9u8; 3 * PAGE as usize]),
        Err(VmoError::NeedPager)
    );
    assert_eq!(w.vmos.take_need(), Some(w.need(1)));
}

#[test]
fn cut_then_grow_reads_zeros() {
    let mut w = world(4 * PAGE, 0);
    for p in 0..4 {
        w.supply(p, 0x77);
    }
    w.set_content(2 * PAGE + 100).unwrap();
    assert_eq!(w.vmos.file_content(w.pv.id).unwrap().0, 2 * PAGE + 100);
    assert_eq!(
        w.vmos.committed_pages(w.pv.id),
        Some(3),
        "page 3 is gone with the cut"
    );
    assert_eq!(w.pages_used(), 3, "and its charge went back to the job");
    // grow again: the bytes the cut forgot read as zeros, in the last page too; the page that was dropped is the kernel's zeros
    w.set_content(5 * PAGE).unwrap();
    let tail = w
        .read(w.pv.id, 2 * PAGE + 100, (PAGE - 100) as usize)
        .unwrap();
    assert!(
        tail.iter().all(|&b| b == 0),
        "the forgotten bytes of page 2 are zeros"
    );
    // (STR16: the page the cut dropped is the kernel's zeros: nothing is asked of the pager, whose store may keep the old bytes)
    assert_eq!(w.read(w.pv.id, 3 * PAGE, 8).unwrap(), vec![0u8; 8]);
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(
        w.read(w.pv.id, 100, 4).unwrap(),
        vec![0x77; 4],
        "what stayed is as it was"
    );
}

#[test]
fn a_file_mapped_privately_can_be_cut() {
    let mut w = world(8 * PAGE, 8);
    for p in 0..8 {
        w.supply(p, 0x11);
    }
    // dirty two pages through the stream path, and a PRIVATE child that wrote a page of its own
    w.put(Some(6 * PAGE), &[0x66; 16]).unwrap();
    w.put(Some(7 * PAGE), &[0x67; 16]).unwrap();
    assert_eq!(w.vmos.unclean_pages(w.pv.id), 2);
    let c = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            w.pv.id,
            0,
            8,
            w.job,
            ChildMode::Private,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, c.id, w.pv.id, 0, 8, ChildMode::Private);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, c.id, 5 * PAGE, &[0xcc; 8])
        .unwrap();
    assert_eq!(
        w.read(c.id, 6 * PAGE, 2).unwrap(),
        vec![0x66; 2],
        "the child sees the parent's page"
    );
    let used = w.pages_used();
    // map the file and fault page 6 in (writable: it is dirty)
    w.a.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        BASE + 6 * PAGE,
        Access::Write,
    )
    .unwrap();
    // the cut: allowed with a child and a mapping; the length is lowered at once
    w.set_content(5 * PAGE + 10).unwrap();
    assert_eq!(w.vmos.file_content(w.pv.id).unwrap().0, 5 * PAGE + 10);
    assert_eq!(
        w.vmos.unclean_pages(w.pv.id),
        0,
        "the dirty pages past the new end went with the rest"
    );
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(6));
    assert_eq!(
        w.pages_used(),
        used - 2,
        "two pages' charge came back, exactly"
    );
    // the mapping no longer reaches the dropped page, and the pager is not asked for it
    assert_eq!(
        w.a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + 6 * PAGE,
            Access::Read
        ),
        Err(FaultError::PastEnd)
    );
    assert_eq!(w.vmos.take_need(), None);
    // the child keeps the page it owns (inside the file, as it was) and faults past the new end for the rest
    assert_eq!(w.read(c.id, 5 * PAGE, 2).unwrap(), vec![0xcc; 2]);
    assert_eq!(w.read(c.id, 6 * PAGE, 2), Err(VmoError::OutOfRange));
    assert_eq!(w.vmos.take_need(), None);
    // and the file is still whole below the cut
    assert_eq!(w.read(w.pv.id, 0, 4).unwrap(), vec![0x11; 4]);
}

#[test]
fn a_write_that_grows_waits_for_a_cut_to_end() {
    let mut w = world(4 * PAGE, 0);
    for p in 0..4 {
        w.supply(p, 0x22);
    }
    // the first section of the cut: the length is lowered and the VMO is held, the pages not yet gone
    let mut at = FileAt::NEW;
    assert!(w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.pv.id, PAGE, 11, &mut at)
        .unwrap());
    assert_eq!(at.cut_range(), Some((1, 4)));
    assert!(w.vmos.is_busy(w.pv.id));
    // a write that ends past the new length is held off (the fence's need is posted), and so is a second change of the length
    assert_eq!(w.put(None, &[1; 8]), Err(VmoError::Busy));
    assert!(
        w.vmos.take_need().is_some(),
        "the writer waits by the fence"
    );
    let mut other = FileAt::NEW;
    assert_eq!(
        w.vmos
            .set_content_size_step(&mut w.mm, &mut w.jobs, w.pv.id, 3 * PAGE, 12, &mut other),
        Err(VmoError::Busy)
    );
    assert_eq!(
        w.vmos.take_need().map(|n| n.kind()),
        Some(kcore::aspace::NeedKind::Fence)
    );
    // a write inside the new length waits for nothing
    assert_eq!(w.put(Some(0), &[3; 8]), Ok((8, 0)));
    w.vmos
        .file_cut_run(&mut w.mm, &mut w.jobs, w.pv.id)
        .unwrap();
    assert!(!w.vmos.is_busy(w.pv.id));
    // the hold is gone: the write that waited goes through, at the end the cut left, and the dropped pages are not there
    assert_eq!(w.put(None, &[1; 8]), Ok((8, PAGE)));
    assert_eq!(w.vmos.file_content(w.pv.id).unwrap().0, PAGE + 8);
    assert_eq!(
        w.vmos.committed_pages(w.pv.id),
        Some(2),
        "page 0, and the page the write made"
    );
}

#[test]
fn a_wait_for_a_page_that_is_cut_is_not_needed_any_more() {
    let mut w = world(8 * PAGE, 0);
    assert_eq!(w.read(w.pv.id, 6 * PAGE, 8), Err(VmoError::NeedPager));
    let need = w.vmos.take_need().unwrap();
    assert!(w.vmos.still_needed(need));
    w.set_content(3 * PAGE).unwrap();
    assert!(
        !w.vmos.still_needed(need),
        "the page is past the end now: nothing will supply it"
    );
    assert_eq!(w.vmos.file_end_pages(w.pv.id), Some(3));
}

#[test]
fn a_query_that_reaches_the_end_of_the_file_asks_for_the_notice_again() {
    let mut w = world(300 * PAGE, 4);
    for p in 0..4 {
        w.supply(p, 1);
    }
    w.put(Some(0), &[1]).unwrap();
    assert!(
        w.vmos.take_notice().is_some(),
        "the first dirty page is announced"
    );
    w.put(Some(PAGE), &[1]).unwrap();
    assert_eq!(
        w.vmos.take_notice(),
        None,
        "and not again until the pager looks"
    );
    let mut out = [(0, 0); 4];
    // a window that stops short of the end of the file is not the pager looking
    w.vmos.dirty_query(w.pv.id, 0, 100, &mut out).unwrap();
    w.put(Some(2 * PAGE), &[1]).unwrap();
    assert_eq!(w.vmos.take_notice(), None);
    // one that reaches it is (the VMO is 2^26 pages: no window of at most 16,384 pages could reach its size)
    assert_eq!(w.vmos.dirty_query(w.pv.id, 0, 300, &mut out), Ok((1, 1)));
    w.put(Some(3 * PAGE), &[1]).unwrap();
    assert!(w.vmos.take_notice().is_some());
}

#[test]
fn a_fault_around_maps_no_frame_past_the_end_and_a_supply_past_it_is_not_taken() {
    let mut w = world(2 * PAGE + 10, 8);
    for p in 0..3 {
        w.supply(p, 0x31);
    }
    // a supply past the end is not taken: the source keeps its page and nothing is charged
    let src = w.vmos.create(&mut w.jobs, 1).id;
    w.vmos
        .write(&mut w.mm, &mut w.jobs, src, 0, &[9u8; 4096])
        .unwrap();
    let before = w.pages_used();
    // (the call answers for the pages it went over; what it took is what the charge and the page's state say)
    w.vmos
        .supply(&mut w.mm, &mut w.jobs, w.pv.id, 5, 1, src, 0)
        .unwrap();
    assert_eq!(w.pages_used(), before);
    assert_eq!(w.vmos.page_state(w.pv.id, 5), None);
    // a cut lowers the length; page 2 is a frame until the cut's slices drop it, and a fault on page 0 must not map it
    let mut at = FileAt::NEW;
    assert!(w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.pv.id, PAGE + 10, 11, &mut at)
        .unwrap());
    assert_eq!(w.vmos.page_state(w.pv.id, 2), Some(PageState::Clean));
    w.a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Read)
        .unwrap();
    assert!(
        w.a.table().translate(&w.mm, BASE + 2 * PAGE).is_none(),
        "a fault-around does not map the frame past the end"
    );
    w.vmos
        .file_cut_run(&mut w.mm, &mut w.jobs, w.pv.id)
        .unwrap();
}

#[test]
fn a_childs_fault_around_maps_no_frame_past_the_end_either() {
    let mut w = world(2 * PAGE + 10, 0);
    for p in 0..3 {
        w.supply(p, 0x31);
    }
    let c = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            w.pv.id,
            0,
            3,
            w.job,
            ChildMode::Private,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, c.id, w.pv.id, 0, 3, ChildMode::Private);
    w.a.map_region(&mut w.vmos, BASE, 3, c, 0, Perms::RW)
        .unwrap();
    let mut at = FileAt::NEW;
    assert!(w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.pv.id, PAGE + 10, 11, &mut at)
        .unwrap());
    w.a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, Access::Read)
        .unwrap();
    assert!(
        w.a.table().translate(&w.mm, BASE + 2 * PAGE).is_none(),
        "the climb's guard alone keeps the parent's frame past the end unmapped"
    );
    w.vmos
        .file_cut_run(&mut w.mm, &mut w.jobs, w.pv.id)
        .unwrap();
}

// ---------------------------------------------------------------------------------------------------------------------------------------------
// STR16: the watermark. A page above it that nobody holds is the kernel's zeros: asked of nobody, a supply of it not taken, the bytes a cut left in the pager's store never shown.
// ---------------------------------------------------------------------------------------------------------------------------------------------

impl W {
    /// Is a supply of `page` with `fill` taken? (the pages the VMO holds before and after; the source gives its page back to its job either way)
    fn supply_taken(&mut self, page: u64, fill: u8) -> bool {
        let before = self.vmos.committed_pages(self.pv.id).unwrap();
        let used = self.pages_used();
        self.supply(page, fill);
        let after = self.vmos.committed_pages(self.pv.id).unwrap();
        let taken = after > before;
        assert_eq!(
            self.pages_used(),
            used + u64::from(taken),
            "the job pays for a page the VMO took, and not for one it did not"
        );
        taken
    }
    /// The pager's writeback of the page `p`: begin, the mappings' write permission taken away, done.
    fn clean(&mut self, p: u64) {
        self.vmos.writeback_begin(self.pv.id, p, 1).unwrap();
        self.a.write_protect_vmo_range(&mut self.mm, self.pv, p, 1);
        self.vmos
            .writeback_done(&mut self.jobs, self.pv.id, p, 1)
            .unwrap();
    }
    fn decommit(&mut self, first: u64, n: u64) -> Result<u64, VmoError> {
        self.a.unmap_vmo_pages(&mut self.mm, self.pv, first, n);
        self.vmos
            .decommit(&mut self.mm, &mut self.jobs, self.pv.id, first, n)
    }
    /// A stream write, the pager answering what it is asked with 0x77 (its stale store), and asked for no page past `most`.
    fn put_served(&mut self, off: Option<u64>, data: &[u8], most: u64) {
        loop {
            match self.put(off, data) {
                Ok(_) => return,
                Err(VmoError::NeedPager) => {
                    let need = self.vmos.take_need().unwrap();
                    assert!(
                        need.page <= most,
                        "the pager is asked for page {}, which holds nothing of the file",
                        need.page
                    );
                    self.supply(need.page, 0x77);
                }
                Err(e) => panic!("a write: {e:?}"),
            }
        }
    }
    fn zeros(&mut self, off: u64, n: usize) -> bool {
        self.read(self.pv.id, off, n)
            .unwrap()
            .iter()
            .all(|&b| b == 0)
    }
}

#[test]
fn a_page_above_the_watermark_reads_zeros_and_asks_nothing() {
    let mut w = world(5000, 8);
    w.set_content(100 * PAGE).unwrap();
    // a kernel copy of a hole: zeros, no request, and nothing made
    assert!(w.zeros(10 * PAGE, 10 * PAGE as usize));
    assert!(w.zeros(99 * PAGE, PAGE as usize));
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(0));
    // a mapped load of one: a page made, read-only, charged one page to the VMO's job, no request
    assert_eq!(
        w.a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + 5 * PAGE,
            Access::Read
        ),
        Ok(())
    );
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(1));
    assert_eq!(w.pages_used(), 1);
    assert_eq!(w.vmos.page_state(w.pv.id, 5), Some(PageState::Clean));
    // the page that holds the old end is below the watermark: the pager's, asked for
    assert_eq!(w.read(w.pv.id, 4096, 8), Err(VmoError::NeedPager));
    assert_eq!(w.vmos.take_need(), Some(w.need(1)));
    // a store through a mapping into another hole: the kernel makes the page, dirty, and the pager is asked nothing for its contents (the server has granted the page: STR22, the dirty trap)
    w.vmos.trap_grant(&mut w.jobs, w.pv.id, 7, (6, 7)).unwrap();
    assert_eq!(
        w.a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + 6 * PAGE,
            Access::Write
        ),
        Ok(())
    );
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(w.vmos.page_state(w.pv.id, 6), Some(PageState::Dirty));
    // and the clean zero page nobody stored to is reclaimed and reads zero again, with no request
    w.decommit(5, 1).unwrap();
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(1));
    assert_eq!(w.pages_used(), 1, "the zero page's charge went back");
    assert!(w.zeros(5 * PAGE, PAGE as usize));
    assert_eq!(w.vmos.take_need(), None);
}

#[test]
fn a_zero_page_never_stored_to_is_reclaimed_and_reads_zero_again() {
    let mut w = world(PAGE, 8);
    w.set_content(8 * PAGE).unwrap();
    for p in 1..8 {
        assert_eq!(
            w.a.handle_fault(
                &mut w.mm,
                &mut w.vmos,
                &mut w.jobs,
                BASE + p * PAGE,
                Access::Read
            ),
            Ok(())
        );
    }
    assert_eq!(w.pages_used(), 7);
    assert_eq!(w.decommit(1, 7), Ok(7));
    assert_eq!(w.pages_used(), 0);
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(0));
    assert_eq!(
        w.vmos.page_owed(w.pv.id, 3),
        None,
        "a zero page the pager never held leaves nothing"
    );
    assert!(w.zeros(PAGE, 7 * PAGE as usize));
    assert_eq!(w.vmos.take_need(), None);
}

#[test]
fn a_supply_above_the_watermark_is_not_taken() {
    let mut w = world(5000, 0);
    w.set_content(100_000).unwrap();
    // pages 2 and 10 are above the watermark (5000) and absent: a supply of them is not taken, and the source keeps its page (charged to its job still)
    assert!(!w.supply_taken(10, 0x55));
    assert!(!w.supply_taken(2, 0x55));
    assert!(w.zeros(2 * PAGE, 4096));
    // page 1 holds the watermark: taken, its bytes from the watermark on are zeros
    assert!(w.supply_taken(1, 0x55));
    let page = w.read(w.pv.id, PAGE, PAGE as usize).unwrap();
    assert!(page[..904].iter().all(|&b| b == 0x55));
    assert!(page[904..].iter().all(|&b| b == 0));
    // a supply of a page past the end of the file is not taken either
    w.set_content(5000).unwrap();
    assert!(!w.supply_taken(5, 0x55));
}

#[test]
fn a_pager_that_keeps_the_old_bytes_cannot_show_them_after_a_cut_and_regrowth() {
    // three regrowths: by size, by an append, by a pwrite with a gap; with the tail page resident and absent
    for how in 0..3 {
        for resident in [true, false] {
            let mut w = world(4 * PAGE, 0);
            for p in 0..4 {
                w.supply(p, 0x77);
            }
            w.set_content(2 * PAGE + 100).unwrap();
            if !resident {
                w.decommit(2, 1).unwrap();
            }
            match how {
                0 => w.set_content(6 * PAGE).unwrap(),
                1 => {
                    w.put_served(None, &[9u8; 10], 2);
                }
                _ => {
                    w.put_served(Some(5 * PAGE + 7), &[9u8; 10], 2);
                }
            }
            // the pager's store still has 0x77 everywhere; it supplies it again, unasked, over the old range
            for p in [2, 3, 4] {
                let _ = w.supply_taken(p, 0x77);
            }
            let end = w.vmos.file_content(w.pv.id).unwrap().0;
            let mut want = vec![0u8; end as usize];
            want[..100 + 2 * PAGE as usize].fill(0x77);
            if how == 1 {
                want[(2 * PAGE + 100) as usize..][..10].fill(9);
            }
            if how == 2 {
                want[(5 * PAGE + 7) as usize..][..10].fill(9);
            }
            // page 2 may need the pager (its bytes below 100): serve it as the pager would, from its stale store
            let mut got = Vec::new();
            for page in 0..end.div_ceil(PAGE) {
                let off = page * PAGE;
                let n = (end - off).min(PAGE) as usize;
                let mut r = w.read(w.pv.id, off, n);
                while r == Err(VmoError::NeedPager) {
                    let need = w.vmos.take_need().unwrap();
                    assert!(
                        need.page <= 2,
                        "how {how} resident {resident}: the pager is asked for page {} which it holds no bytes of",
                        need.page
                    );
                    w.supply(need.page, 0x77);
                    r = w.read(w.pv.id, off, n);
                }
                got.extend(r.unwrap());
            }
            assert_eq!(got, want, "how {how} resident {resident}");
        }
    }
}

/// A file of 10 pages of nothing but holes, whose page 5 the pager holds above the watermark: written, written back (an island), reclaimed (owed, `z` 4096).
fn island() -> W {
    let mut w = world(0, 0);
    w.set_content(10 * PAGE).unwrap();
    w.put(Some(5 * PAGE), &[7u8; 4]).unwrap();
    w.clean(5);
    w.decommit(5, 1).unwrap();
    assert_eq!(w.vmos.page_owed(w.pv.id, 5), Some(4096));
    assert_eq!(w.vmos.file_held(w.pv.id), Some(0));
    w
}

#[test]
fn the_kernel_zeroes_a_supplied_tail_at_every_supply_until_it_is_written_back() {
    let mut w = island();
    // a cut inside the island's page: the bytes past it are zeros, in the pager's store as well as it knows, and the page stays the pager's: owed from byte 100
    w.set_content(5 * PAGE + 100).unwrap();
    assert_eq!(w.vmos.page_owed(w.pv.id, 5), Some(100));
    w.set_content(10 * PAGE).unwrap();
    assert_eq!(w.vmos.page_owed(w.pv.id, 5), Some(100));
    // a read asks the pager, which answers with its stale bytes: zeroed from 100, at this supply and at every later one
    for round in 0..3u8 {
        assert_eq!(
            w.read(w.pv.id, 5 * PAGE, 8),
            Err(VmoError::NeedPager),
            "round {round}"
        );
        assert_eq!(w.vmos.take_need(), Some(w.need(5)));
        assert!(w.supply_taken(5, 0x66));
        let page = w.read(w.pv.id, 5 * PAGE, PAGE as usize).unwrap();
        assert!(
            page[..100].iter().all(|&b| b == 0x66),
            "round {round}: before the cut: the pager's"
        );
        assert!(
            page[100..].iter().all(|&b| b == 0),
            "round {round}: past the cut: zeros"
        );
        w.decommit(5, 1).unwrap();
        assert_eq!(w.vmos.page_owed(w.pv.id, 5), Some(100), "round {round}");
    }
    // supplied, written to, written back: the pager holds the page whole, and a reclaim leaves it owed from the end
    assert!(w.supply_taken(5, 0x66));
    w.put_served(Some(5 * PAGE + 2000), &[9u8; 4], 5);
    w.clean(5);
    w.decommit(5, 1).unwrap();
    assert_eq!(w.vmos.page_owed(w.pv.id, 5), Some(4096));
    assert!(w.supply_taken(5, 0x77));
    assert!(w
        .read(w.pv.id, 5 * PAGE, PAGE as usize)
        .unwrap()
        .iter()
        .all(|&b| b == 0x77));
}

#[test]
fn a_supply_into_an_owed_page_survives_a_second_reclaim() {
    let mut w = island();
    assert_eq!(w.pages_used(), 0);
    for round in 0..3u8 {
        assert_eq!(
            w.read(w.pv.id, 5 * PAGE, 8),
            Err(VmoError::NeedPager),
            "round {round}"
        );
        assert_eq!(w.vmos.take_need(), Some(w.need(5)));
        assert!(w.supply_taken(5, 0x55 + round));
        assert_eq!(w.pages_used(), 1);
        w.decommit(5, 1).unwrap();
        assert_eq!(
            w.vmos.page_owed(w.pv.id, 5),
            Some(4096),
            "round {round}: the page is still the pager's, and not a hole"
        );
        assert_eq!(w.pages_used(), 0);
    }
}

#[test]
fn a_dirty_zeroed_tail_decommitted_by_the_server_after_a_cut_and_regrowth_shows_zeros() {
    let mut w = world(4 * PAGE, 0);
    for p in 0..4 {
        w.supply(p, 0x77);
    }
    w.set_content(2 * PAGE + 100).unwrap();
    w.set_content(5 * PAGE).unwrap();
    // a write into page 2 dirties it: its bytes past 100 are zeros, the pager's stale 0x77s are gone
    w.put(Some(2 * PAGE + 50), &[1u8; 4]).unwrap();
    assert_eq!(w.vmos.page_state(w.pv.id, 2), Some(PageState::Dirty));
    // a decommit keeps a dirty page (the call says so), and what it holds is still zeros past the cut
    assert_eq!(w.decommit(2, 1), Err(VmoError::Unclean));
    assert!(w.zeros(2 * PAGE + 104, (PAGE - 104) as usize));
    // written back, the page is the pager's whole, and the zeros are on its disk; the pager serves what it wrote
    let mut disk = vec![0u8; PAGE as usize];
    disk.copy_from_slice(&w.read(w.pv.id, 2 * PAGE, PAGE as usize).unwrap());
    w.clean(2);
    w.decommit(2, 1).unwrap();
    assert_eq!(w.read(w.pv.id, 2 * PAGE, 8), Err(VmoError::NeedPager));
    assert_eq!(w.vmos.take_need(), Some(w.need(2)));
    let src = w.vmos.create(&mut w.jobs, 1).id;
    w.vmos.write(&mut w.mm, &mut w.jobs, src, 0, &disk).unwrap();
    assert_eq!(
        w.vmos.supply(&mut w.mm, &mut w.jobs, w.pv.id, 2, 1, src, 0),
        Ok(1)
    );
    assert_eq!(w.read(w.pv.id, 2 * PAGE, PAGE as usize).unwrap(), disk);
}

#[test]
fn a_written_back_page_above_a_hole_is_asked_for_after_reclaim_and_the_hole_is_not() {
    let mut w = world(0, 0);
    w.set_content(40 * PAGE).unwrap();
    // a write into page 20 (a hole: made by the kernel, no request), dirty, written back: the pager holds it, the pages around it are still holes
    w.put(Some(20 * PAGE), &[5u8; 100]).unwrap();
    assert_eq!(w.vmos.take_need(), None);
    w.clean(20);
    assert_eq!(
        w.vmos.file_held(w.pv.id),
        Some(0),
        "an island: the watermark did not move"
    );
    w.decommit(20, 1).unwrap();
    assert_eq!(w.vmos.page_owed(w.pv.id, 20), Some(4096));
    assert_eq!(w.read(w.pv.id, 20 * PAGE, 8), Err(VmoError::NeedPager));
    assert_eq!(w.vmos.take_need(), Some(w.need(20)));
    assert!(w.zeros(19 * PAGE, PAGE as usize));
    assert!(w.zeros(21 * PAGE, PAGE as usize));
    assert_eq!(w.vmos.take_need(), None);
    // a cut below it takes the island with it, and a regrowth shows a hole
    w.set_content(10 * PAGE).unwrap();
    w.set_content(40 * PAGE).unwrap();
    assert_eq!(w.vmos.page_owed(w.pv.id, 20), None);
    assert!(w.zeros(20 * PAGE, PAGE as usize));
    assert_eq!(w.vmos.take_need(), None);
}

#[test]
fn the_servers_own_write_into_a_hole_asks_nobody() {
    let mut w = world(PAGE, 0);
    // a write far past the end, with a gap: the pages it adds and the gap are the kernel's, and the one it writes is made
    assert_eq!(
        w.put(Some(30 * PAGE + 5), &[3u8; 20]),
        Ok((20, 30 * PAGE + 5))
    );
    assert_eq!(w.vmos.take_need(), None);
    // a second write into the middle of the gap
    assert_eq!(
        w.put(Some(12 * PAGE + 9), &[4u8; 20]),
        Ok((20, 12 * PAGE + 9))
    );
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(2));
    assert_eq!(w.pages_used(), 2);
    assert_eq!(w.read(w.pv.id, 12 * PAGE + 9, 4).unwrap(), vec![4u8; 4]);
}

#[test]
fn a_private_childs_mapping_sees_the_parents_later_store_to_a_hole_page() {
    use kcore::pagetable::PhysMem;
    let mut w = world(PAGE, 8);
    w.set_content(8 * PAGE).unwrap();
    let c = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            w.pv.id,
            0,
            8,
            w.job,
            ChildMode::Private,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, c.id, w.pv.id, 0, 8, ChildMode::Private);
    const CBASE: u64 = BASE + (1 << 30);
    w.a.map_region(&mut w.vmos, CBASE, 8, c, 0, Perms::RW)
        .unwrap();
    let first_byte = |w: &mut W, base: u64, page: u64| -> u8 {
        let va = base + page * PAGE;
        if w.a.table().translate(&w.mm, va).is_none() {
            w.a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, va, Access::Read)
                .unwrap();
        }
        let t = w.a.table().translate(&w.mm, va).expect("mapped");
        (w.mm.mem.read_u64(t.pfn << 12) & 0xff) as u8
    };
    // the child reads a hole of its parent: zeros, no request
    assert_eq!(first_byte(&mut w, CBASE, 5), 0);
    assert_eq!(w.vmos.take_need(), None);
    // the parent read-faults the page (the kernel makes a zero page), then stores to it
    assert_eq!(first_byte(&mut w, BASE, 5), 0);
    // (the thread that made the page syncs what it logged before it goes on, COW1: the child's translation of the zero frame goes)
    common::sync_every_copy(std::iter::once(&mut w.a), &mut w.mm, &mut w.vmos);
    w.vmos.trap_grant(&mut w.jobs, w.pv.id, 7, (5, 6)).unwrap();
    w.a.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        BASE + 5 * PAGE,
        Access::Write,
    )
    .unwrap();
    let t = w.a.table().translate(&w.mm, BASE + 5 * PAGE).unwrap();
    w.mm.mem.write_u64(t.pfn << 12, 0x5a);
    // the child loads again: what the parent stored, through whatever translation it has
    assert_eq!(
        first_byte(&mut w, CBASE, 5),
        0x5a,
        "the child sees the parent's store"
    );
    assert_eq!(w.vmos.take_need(), None);
}

#[test]
fn an_owed_slot_keeps_its_leaf_charged_and_a_rise_or_a_cut_gives_it_back() {
    let bytes = |w: &W| w.jobs.usage(w.job).unwrap().get(Resource::KernelBytes);
    // a cut takes the owed page and its leaf
    let mut w = world(0, 0);
    let base = bytes(&w);
    w.set_content(10 * PAGE).unwrap();
    w.put(Some(5 * PAGE), &[7u8; 4]).unwrap();
    let with_leaf = bytes(&w);
    assert!(with_leaf > base, "the page's leaf is charged to the job");
    w.clean(5);
    w.decommit(5, 1).unwrap();
    assert_eq!(w.pages_used(), 0);
    assert_eq!(
        bytes(&w),
        with_leaf,
        "an owed slot keeps its leaf, and the charge"
    );
    w.set_content(2 * PAGE).unwrap();
    assert_eq!(w.vmos.page_owed(w.pv.id, 5), None);
    assert_eq!(bytes(&w), base, "the cut gave the leaf back");
    // a rise over it does the same: the pages below are written back, and the watermark passes the owed page
    let mut w = world(0, 0);
    let base = bytes(&w);
    w.set_content(10 * PAGE).unwrap();
    w.put(Some(5 * PAGE), &[7u8; 4]).unwrap();
    w.clean(5);
    w.decommit(5, 1).unwrap();
    for p in 0..5 {
        w.put(Some(p * PAGE), &[1u8; 4]).unwrap();
    }
    w.vmos.writeback_begin(w.pv.id, 0, 5).unwrap();
    w.a.write_protect_vmo_range(&mut w.mm, w.pv, 0, 5);
    // (the window of the call reaches the owed page: the rise stops at the end of the window)
    w.vmos.writeback_done(&mut w.jobs, w.pv.id, 0, 6).unwrap();
    assert_eq!(
        w.vmos.file_held(w.pv.id),
        Some(6 * PAGE),
        "the rise passed the whole pages and the owed one"
    );
    assert_eq!(w.vmos.page_owed(w.pv.id, 5), None);
    w.decommit(0, 5).unwrap();
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(0));
    assert_eq!(bytes(&w), base, "no frame and no mark: the leaf went back");
    assert_eq!(w.pages_used(), 0);
}

#[test]
fn a_commit_over_a_hole_charges_its_pages_and_releases_them() {
    let mut w = world(PAGE, 0);
    w.set_content(10 * PAGE).unwrap();
    assert_eq!(w.vmos.commit(&mut w.mm, &mut w.jobs, w.pv.id, 2, 4), Ok(()));
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(4));
    assert_eq!(w.pages_used(), 4, "the pages are the job's");
    assert_eq!(w.decommit(2, 4), Ok(4));
    assert_eq!(w.pages_used(), 0);
    w.vmos
        .commit(&mut w.mm, &mut w.jobs, w.pv.id, 5, 2)
        .unwrap();
    w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    while w
        .vmos
        .drain_dying(&mut w.mm, &mut w.jobs, kcore::aspace::RANGE_STEP)
    {}
    assert_eq!(w.pages_used(), 0, "released with the VMO");
}

#[test]
fn a_cut_and_regrowth_while_a_page_is_being_written_back_does_not_make_the_old_copy_whole() {
    let mut w = world(4 * PAGE, 0);
    for p in 0..4 {
        w.supply(p, 0x11);
    }
    // page 1 is written whole (dirty), the pager begins its writeback and copies it
    w.put(Some(PAGE), &vec![0x99u8; PAGE as usize]).unwrap();
    w.vmos.writeback_begin(w.pv.id, 1, 1).unwrap();
    w.a.write_protect_vmo_range(&mut w.mm, w.pv, 1, 1);
    let disk = w.read(w.pv.id, PAGE, PAGE as usize).unwrap();
    // the file is cut inside page 1 and grown again while the copy is out
    w.set_content(PAGE + 100).unwrap();
    w.set_content(3 * PAGE).unwrap();
    w.vmos.writeback_done(&mut w.jobs, w.pv.id, 1, 1).unwrap();
    w.decommit(1, 1).unwrap();
    assert_eq!(w.read(w.pv.id, PAGE, 8), Err(VmoError::NeedPager));
    assert_eq!(w.vmos.take_need(), Some(w.need(1)));
    // the pager serves its copy (the old bytes whole)
    let src = w.vmos.create(&mut w.jobs, 1).id;
    w.vmos.write(&mut w.mm, &mut w.jobs, src, 0, &disk).unwrap();
    assert_eq!(
        w.vmos.supply(&mut w.mm, &mut w.jobs, w.pv.id, 1, 1, src, 0),
        Ok(1)
    );
    let got = w.read(w.pv.id, PAGE, 2 * PAGE as usize).unwrap();
    assert!(
        got[..100].iter().all(|&b| b == 0x99),
        "the bytes below the cut are the file's"
    );
    assert!(
        got[100..].iter().all(|&b| b == 0),
        "the bytes past the cut are zeros, not the pager's old copy"
    );
}

/// STR16 review F4: a decommit whose pin test says a frame is pinned (`iodomain_map`, PIN1) keeps a marked page's frame: it does not turn the page owed, and no frame comes out.
///
/// Mutation check: move `leave_owed` in `clear_span_run` before the pin test and the page is owed and a frame comes out.
#[test]
fn a_pinned_marked_page_is_kept_by_a_decommit() {
    let mut w = world(0, 0);
    w.set_content(40 * PAGE).unwrap();
    w.put(Some(20 * PAGE), &[5u8; 100]).unwrap();
    w.clean(20);
    assert_eq!(w.vmos.page_state(w.pv.id, 20), Some(PageState::Clean));
    assert!(w.vmos.page_owed(w.pv.id, 20).is_none());
    w.a.unmap_vmo_pages(&mut w.mm, w.pv, 20, 1);
    assert_eq!(
        w.vmos.range_begin(&mut w.jobs, w.pv.id, 20, 21, None),
        Ok(true)
    );
    let mut out = [0u64; 8];
    let st = w
        .vmos
        .range_step(&mut w.jobs, w.pv.id, &mut out, &|_, _| true)
        .unwrap();
    assert_eq!(st.n, 0, "no frame comes out of a pinned page");
    w.vmos.range_end(&mut w.mm, &mut w.jobs, w.pv.id, true);
    assert_eq!(
        w.vmos.page_owed(w.pv.id, 20),
        None,
        "the page is not owed: it keeps its frame"
    );
    assert_eq!(w.vmos.page_state(w.pv.id, 20), Some(PageState::Clean));
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(1));
    // the same page, unpinned, is owed
    assert_eq!(w.decommit(20, 1), Ok(1));
    assert_eq!(w.vmos.page_owed(w.pv.id, 20), Some(4096));
}
