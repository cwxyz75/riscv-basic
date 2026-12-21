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
    assert!(w.vmos.is_file_pager(w.pv.id));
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
fn a_growing_write_asks_for_the_old_tail_page_at_most() {
    let mut w = world(5000, 0);
    // the end is inside page 1, which nobody has supplied (reclaimed first): a write far past the end needs that page, and no other
    assert_eq!(
        w.put(Some(100_000), &[7u8; 10]),
        Err(VmoError::NeedPager),
        "the old tail page is asked for"
    );
    assert_eq!(w.vmos.take_need(), Some(w.need(1)));
    assert_eq!(
        w.vmos.committed_pages(w.pv.id),
        Some(0),
        "nothing was made by asking"
    );
    assert_eq!(
        w.vmos.file_content(w.pv.id).unwrap().0,
        5000,
        "and the length did not move"
    );
    // the pager's page carries stale bytes past the end of the file (a disk that was not cleaned)
    w.supply(1, 0x55);
    assert_eq!(w.put(Some(100_000), &[7u8; 10]), Ok((10, 100_000)));
    assert_eq!(
        w.vmos.take_need(),
        None,
        "no second request: the pages the write adds are the kernel's zeros"
    );
    assert_eq!(w.vmos.file_content(w.pv.id).unwrap().0, 100_010);
    // the tail of page 1 reads zeros past the old end, whatever the pager supplied
    let tail = w.read(w.pv.id, 5000, (2 * PAGE - 5000) as usize).unwrap();
    assert!(
        tail.iter().all(|&b| b == 0),
        "the old tail was zeroed by the growth"
    );
    // the write's page is the VMO's own, and the pages between are nobody's yet (a gap: asked of the pager when read)
    assert_eq!(w.read(w.pv.id, 100_000, 10).unwrap(), vec![7u8; 10]);
    assert_eq!(w.vmos.page_state(w.pv.id, 24), Some(PageState::Dirty));
    assert_eq!(w.read(w.pv.id, 3 * PAGE, 8), Err(VmoError::NeedPager));
    assert_eq!(w.vmos.take_need(), Some(w.need(3)));
    // a growth that starts inside the last page asks for that page by the plan, once, and not for the pages the write adds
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
    // grow again: the bytes the cut forgot read as zeros, in the last page too; the page that was dropped is the pager's again
    w.set_content(5 * PAGE).unwrap();
    let tail = w
        .read(w.pv.id, 2 * PAGE + 100, (PAGE - 100) as usize)
        .unwrap();
    assert!(
        tail.iter().all(|&b| b == 0),
        "the forgotten bytes of page 2 are zeros"
    );
    assert_eq!(w.read(w.pv.id, 3 * PAGE, 8), Err(VmoError::NeedPager));
    assert_eq!(w.vmos.take_need(), Some(w.need(3)));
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
