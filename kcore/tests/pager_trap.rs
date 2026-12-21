//! STR4: the dirty trap (`TRAP_DIRTY`) of a file VMO a pager made: a page goes from clean to dirty, or comes into being by growth, only if the server granted it, and going dirty spends the grant.
//! Host tests of the page map and the VMO layer: a store through a mapping and a write through a view ask for a grant (key `GRANT_KEY + page`); a grant ahead lets any number of stores through with no
//! request; a store while in transit asks again; a failed writeback leaves the page dirty and listed; a grant survives a reclaim of its clean page and the store then asks for the contents, not a second
//! grant; a revoke frees the leaves it emptied and credits them. The loom/shuttle model is `trap_concurrency.rs`.
//!
//! Mutation checks (run by hand, results in the PR): drop the `mark_dirty` spend of the bit (`leaf.granted &= !bit`): `a_grant_is_spent_by_the_first_store` fails; let `pager_page` skip the
//! `admits_dirty` test: `a_store_to_a_clean_page_asks_for_the_grant` fails; make `remove_keeping` clear the bit: `a_granted_page_that_is_reclaimed_asks_for_contents_not_a_second_grant` fails.
mod common;
use common::FakeMem;
use kcore::aspace::{
    Access, AddressSpace, FaultError, FileAt, PageState, PagerNeed, Put, VmoError, VmoRef, Vmos,
};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagemap::PageMap;
use kcore::pager::GRANT_KEY;
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const PAGE: u64 = 4096;
const BASE: u64 = 0xffff_ffd0_0000_0000;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    a: AddressSpace,
    job: JobId,
    pv: VmoRef,
    /// The range of bytes the last stream write asked the server to allow.
    asked: (u64, u64),
}

/// A trapped file VMO of `pages` pages of content, all supplied (clean), mapped read-write at `BASE`.
fn world(pages: u64) -> W {
    build(pages, true)
}

/// [`world`], with the file mapped or not.
fn build(pages: u64, mapped: bool) -> W {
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
            (pages * PAGE, 3),
            vmos.host_uids(1),
            0,
        )
        .unwrap();
    assert!(vmos.set_trap_dirty(pv.id));
    let mut w = W {
        mm,
        vmos,
        jobs,
        a,
        job,
        pv,
        asked: (0, 0),
    };
    for p in 0..pages {
        w.supply(p, 0x11);
    }
    if mapped {
        w.a.map_region(&mut w.vmos, BASE, pages, pv, 0, Perms::RW)
            .unwrap();
    }
    w
}

impl W {
    fn grant_need(&self, page: u64) -> PagerNeed {
        PagerNeed {
            pager: 7,
            vmo: self.pv,
            page: GRANT_KEY + page,
            pages: 1,
        }
    }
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
    fn store(&mut self, page: u64) -> Result<(), FaultError> {
        self.a.handle_fault(
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            BASE + page * PAGE,
            Access::Write,
        )
    }
    fn grant(&mut self, first: u64, end: u64) -> u64 {
        self.vmos
            .trap_grant(&mut self.jobs, self.pv.id, 7, (first, end))
            .unwrap()
    }
    /// One stream write through a **view** (the apply checks the grants), or through the server's own object (`view` false).
    fn put(&mut self, view: bool, off: u64, data: &[u8]) -> Result<(usize, u64), VmoError> {
        let mut at = FileAt::NEW;
        at.set_view(view);
        loop {
            let r = self.vmos.file_write_step(
                &mut self.mm,
                &mut self.jobs,
                self.pv.id,
                Put {
                    off: Some(off),
                    data,
                    now: 9,
                    more: 0,
                },
                &mut at,
            );
            self.asked = at.grant_need();
            if let Some(x) = r? {
                return Ok(x);
            }
        }
    }
    fn unmap_writes(&mut self) {
        // (the caller's part of a writeback begin: the mappings lose their write permission)
        self.a
            .write_protect_vmo_range(&mut self.mm, self.pv, 0, 1 << 20);
    }
    fn pages_used(&self) -> u64 {
        self.jobs.usage(self.job).unwrap().get(Resource::Pages)
    }
}

#[test]
fn a_store_to_a_clean_page_asks_for_the_grant() {
    let mut w = world(4);
    assert_eq!(
        w.store(2),
        Err(FaultError::NeedPager(w.grant_need(2))),
        "no grant: the store asks, in the grant's key, not the contents'"
    );
    assert_eq!(w.vmos.take_need(), Some(w.grant_need(2)));
    assert_eq!(w.vmos.page_state(w.pv.id, 2), Some(PageState::Clean));
    assert_eq!(
        w.vmos.unclean_pages(w.pv.id),
        0,
        "and the page stayed clean"
    );
}

#[test]
fn a_grant_is_spent_by_the_first_store() {
    let mut w = world(4);
    assert_eq!(w.grant(2, 3), 1);
    assert_eq!(w.vmos.granted_pages(w.pv.id), 1);
    assert_eq!(w.store(2), Ok(()));
    assert_eq!(w.vmos.page_state(w.pv.id, 2), Some(PageState::Dirty));
    assert_eq!(w.vmos.granted_pages(w.pv.id), 0, "the first use spends it");
    assert_eq!(w.vmos.take_need(), None);
}

#[test]
fn a_grant_ahead_lets_a_thousand_writes_through_with_no_request() {
    let mut w = world(64);
    assert_eq!(w.grant(0, 64), 64);
    for i in 0..1000u64 {
        let page = i % 64;
        assert!(
            w.put(true, page * PAGE + (i % 7), &[i as u8]).is_ok(),
            "write {i}"
        );
        assert_eq!(w.vmos.take_need(), None, "write {i} asked for nothing");
    }
    assert_eq!(w.vmos.granted_pages(w.pv.id), 0, "every grant was spent");
    assert_eq!(w.vmos.unclean_pages(w.pv.id), 64);
}

#[test]
fn a_write_through_a_view_waits_and_the_server_s_own_never_does() {
    let mut w = world(4);
    // the server's own object: no grant needed, and the page goes dirty
    assert_eq!(w.put(false, 0, &[1, 2, 3]), Ok((3, 0)));
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(w.vmos.page_state(w.pv.id, 0), Some(PageState::Dirty));
    // a view: page 1 is clean and not granted: refused with the need of the grant
    assert_eq!(w.put(true, PAGE, &[9]), Err(VmoError::NeedGrant));
    assert_eq!(
        w.asked.0, PAGE,
        "the stream write's carrier names the first page it needs"
    );
    assert_eq!(w.vmos.page_state(w.pv.id, 1), Some(PageState::Clean));
    w.grant(1, 2);
    assert_eq!(w.put(true, PAGE, &[9]), Ok((1, PAGE)));
    // an already dirty page needs none
    assert_eq!(w.put(true, 0, &[7]), Ok((1, 0)));
    assert_eq!(w.vmos.take_need(), None);
}

#[test]
fn a_server_write_that_dirties_a_granted_page_spends_the_grant_too() {
    let mut w = world(2);
    w.grant(0, 1);
    w.put(false, 0, &[1]).unwrap();
    assert_eq!(
        w.vmos.granted_pages(w.pv.id),
        0,
        "any dirtying spends the bit: no page is dirty with a grant left over"
    );
}

#[test]
fn a_store_in_transit_needs_a_new_grant() {
    let mut w = world(2);
    w.grant(0, 1);
    w.store(0).unwrap();
    assert_eq!(w.vmos.writeback_begin(w.pv.id, 0, 1), Ok(1));
    w.unmap_writes();
    assert_eq!(w.vmos.page_state(w.pv.id, 0), Some(PageState::Transit));
    assert_eq!(
        w.store(0),
        Err(FaultError::NeedPager(w.grant_need(0))),
        "the old block is on its way out: the store asks again"
    );
    assert_eq!(w.vmos.page_state(w.pv.id, 0), Some(PageState::Transit));
    w.grant(0, 1);
    assert_eq!(w.store(0), Ok(()));
}

#[test]
fn a_failed_writeback_leaves_the_page_dirty_and_listed() {
    let mut w = world(4);
    w.grant(1, 2);
    w.store(1).unwrap();
    w.vmos.writeback_begin(w.pv.id, 0, 4).unwrap();
    let mut out = [(0u64, 0u64); 4];
    assert_eq!(
        w.vmos.dirty_query(w.pv.id, 0, 4, &mut out),
        Ok((0, 0)),
        "in transit pages are not listed"
    );
    assert_eq!(w.vmos.writeback_fail(w.pv.id, 0, 4), Ok(1));
    assert_eq!(w.vmos.page_state(w.pv.id, 1), Some(PageState::Dirty));
    assert_eq!(w.vmos.dirty_query(w.pv.id, 0, 4, &mut out), Ok((1, 1)));
    assert_eq!(out[0], (1, 1));
    // dirty without a grant to spend again: it needs none (it is dirty already)
    assert_eq!(w.put(true, PAGE, &[1]), Ok((1, PAGE)));
}

#[test]
fn a_granted_page_that_is_reclaimed_asks_for_contents_not_a_second_grant() {
    // at the page map: reclaim of a clean page leaves its grant, so the next store finds the grant and asks only for the page
    let mut map = PageMap::from_run(2, 100);
    map.grant(0, 1);
    assert!(map.admits_dirty(0));
    assert_eq!(map.remove_keeping(0, 0), Some(100));
    assert_eq!(map.state(0), None, "the frame is gone");
    assert!(map.admits_dirty(0), "the grant is not");
    assert!(!map.admits_dirty(1), "an ungranted clean page still is");
}

#[test]
fn a_revoke_takes_back_unspent_grants_and_frees_empty_leaves() {
    let mut w = world(4);
    let before = w.pages_used();
    w.grant(0, 4);
    w.store(1).unwrap();
    assert_eq!(w.vmos.granted_pages(w.pv.id), 3);
    let n = w.vmos.trap_revoke(&mut w.jobs, w.pv.id, 7, (0, 4)).unwrap();
    assert_eq!(
        n, 3,
        "three unspent grants taken back; the dirty page's was spent"
    );
    assert_eq!(w.vmos.granted_pages(w.pv.id), 0);
    assert_eq!(w.store(2), Err(FaultError::NeedPager(w.grant_need(2))));
    assert_eq!(
        w.pages_used(),
        before,
        "no page was freed or charged by a revoke"
    );
}

#[test]
fn a_leaf_holding_only_grants_is_freed_by_the_revoke_with_no_page_freed() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 3000),
        mem: FakeMem::default(),
    };
    let _ = &mut mm;
    let mut map = PageMap::from_run(0, 100);
    assert_eq!(map.make_leaf(5), Ok(true));
    assert_eq!(map.grant(5, 6), 1);
    assert_eq!(map.leaf_count(), 1);
    assert_eq!(map.revoke(5, 6, 0), 1);
    assert_eq!(
        map.leaf_count(),
        0,
        "the leaf held a grant and no page: it goes with the grant"
    );
}

#[test]
fn a_grant_charges_the_leaf_to_the_job_and_a_revoke_credits_it() {
    let mut w = world(1);
    let bytes = |w: &W| w.jobs.usage(w.job).unwrap().get(Resource::KernelBytes);
    let before = bytes(&w);
    w.grant(200, 201);
    assert!(
        bytes(&w) > before,
        "the leaf of page 200 is the VMO's and the job's"
    );
    w.vmos
        .trap_revoke(&mut w.jobs, w.pv.id, 7, (200, 201))
        .unwrap();
    assert_eq!(bytes(&w), before, "and it goes back");
}

#[test]
fn a_cut_drops_the_grants_past_the_new_end() {
    let mut w = world(4);
    w.grant(0, 4);
    w.grant(100, 101);
    // a cut to 2 pages: the grants of pages 2.. (and 100) are gone with it
    let mut at = FileAt::NEW;
    while !w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.pv.id, 2 * PAGE, 11, &mut at)
        .unwrap()
    {}
    if let Some((first, end)) = at.cut_range() {
        w.a.unmap_vmo_pages(&mut w.mm, w.pv, first, end - first);
        w.vmos
            .file_cut_run(&mut w.mm, &mut w.jobs, w.pv.id)
            .unwrap();
    }
    assert_eq!(
        w.vmos.granted_pages(w.pv.id),
        2,
        "pages 0 and 1 keep theirs"
    );
}

#[test]
fn a_decommit_of_the_server_takes_the_grants_over_the_range_back() {
    let mut w = world(4);
    w.grant(0, 4);
    w.vmos
        .decommit(&mut w.mm, &mut w.jobs, w.pv.id, 1, 2)
        .unwrap();
    assert_eq!(w.vmos.granted_pages(w.pv.id), 2);
}

#[test]
fn a_vmo_write_through_a_view_posts_the_need_of_the_grant_and_has_no_effect() {
    let mut w = world(4);
    let mut at = kcore::aspace::PlanAt::NEW;
    at.set_trap(true);
    let r = loop {
        match w.vmos.write_step(
            &mut w.mm,
            &mut w.jobs,
            w.pv.id,
            PAGE + 5,
            &[0xee; 8],
            &mut at,
        ) {
            Ok(false) => continue,
            other => break other,
        }
    };
    assert_eq!(r, Err(VmoError::NeedPager));
    assert_eq!(w.vmos.take_need(), Some(w.grant_need(1)));
    assert_eq!(
        w.vmos.unclean_pages(w.pv.id),
        0,
        "the refused write dirtied nothing and wrote nothing"
    );
    // the server's own handle (no trap) needs none
    let mut at = kcore::aspace::PlanAt::NEW;
    while !w
        .vmos
        .write_step(
            &mut w.mm,
            &mut w.jobs,
            w.pv.id,
            PAGE + 5,
            &[0xee; 8],
            &mut at,
        )
        .unwrap()
    {}
    assert_eq!(w.vmos.page_state(w.pv.id, 1), Some(PageState::Dirty));
}

/// The kernel's reclaim drops clean frames with a decommit's steps; the grants of the pages it takes (and those of its neighbours in the span) stay.
#[test]
fn the_kernels_reclaim_of_clean_frames_leaves_the_grants() {
    let mut w = world(4);
    w.grant(0, 4);
    assert_eq!(w.vmos.granted_pages(w.pv.id), 4);
    assert_eq!(
        w.vmos.range_begin(&mut w.jobs, w.pv.id, 1, 3, None),
        Ok(true)
    );
    w.vmos.set_range_reclaim(w.pv.id);
    w.vmos.range_run(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
    assert_eq!(w.vmos.committed_pages(w.pv.id), Some(2), "two frames went");
    assert_eq!(
        w.vmos.granted_pages(w.pv.id),
        4,
        "and every grant stayed: the next store asks for the contents, not a second grant"
    );
    // a store to a reclaimed page needs the contents (the grant is there)
    match w.store(1) {
        Err(FaultError::NeedPager(n)) => {
            assert_eq!(n.page, 1, "the page's contents, not the grant key")
        }
        other => panic!("{other:?}"),
    }
}

/// A trapped file that dies with a grant ahead of its pages gives every leaf back, those that held only a grant too.
#[test]
fn a_dying_file_with_a_grant_ahead_credits_every_leaf() {
    // (the same file with no grant is the control: what the job holds when it is gone)
    let end = |pages: u64, grant: bool| {
        let mut w = build(pages, false);
        if grant {
            w.grant(500, 501);
            assert!(w.jobs.usage(w.job).unwrap().get(Resource::KernelBytes) > 0);
        }
        w.vmos.release(&mut w.mm, &mut w.jobs, w.pv.id).unwrap();
        w.vmos.drain_all(&mut w.mm, &mut w.jobs);
        w.jobs.usage(w.job).unwrap().get(Resource::KernelBytes)
    };
    for pages in [4u64, 100] {
        assert_eq!(
            end(pages, true),
            end(pages, false),
            "{pages} pages: the job is credited for the leaf that held only a grant"
        );
    }
}

#[test]
fn a_write_to_a_dirty_page_spends_no_grant() {
    let mut w = world(4);
    w.grant(0, 1);
    w.put(true, 0, &[1]).unwrap();
    assert_eq!(
        w.vmos.granted_pages(w.pv.id),
        0,
        "the clean page's grant was spent"
    );
    w.grant(0, 1);
    w.put(true, 0, &[2]).unwrap();
    assert_eq!(
        w.vmos.granted_pages(w.pv.id),
        1,
        "a page dirty already keeps the grant it was given"
    );
}

#[test]
fn a_cut_below_the_pages_a_grant_waits_for_ends_with_the_range() {
    // the grants ahead of the old end go with the cut, found from the old end
    let mut w = world(4);
    w.grant(300, 301);
    let mut at = FileAt::NEW;
    while !w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.pv.id, PAGE, 11, &mut at)
        .unwrap()
    {}
    if let Some((first, end)) = at.cut_range() {
        assert!(end > 300, "the cut's range reaches the grant ahead");
        w.a.unmap_vmo_pages(&mut w.mm, w.pv, first, end - first);
        w.vmos
            .file_cut_run(&mut w.mm, &mut w.jobs, w.pv.id)
            .unwrap();
    }
    assert_eq!(w.vmos.granted_pages(w.pv.id), 0);
}

// STR16: a hole is a page the kernel makes, and making a page of a trapped file is a dirtying: it needs the grant, as a new page does.

impl W {
    /// `vmo_set_content_size` to `bytes`.
    fn set_content(&mut self, bytes: u64) {
        let mut at = FileAt::NEW;
        while !self
            .vmos
            .set_content_size_step(&mut self.mm, &mut self.jobs, self.pv.id, bytes, 11, &mut at)
            .unwrap()
        {}
        if let Some((first, end)) = at.cut_range() {
            self.a
                .unmap_vmo_pages(&mut self.mm, self.pv, first, end - first);
            self.vmos
                .file_cut_run(&mut self.mm, &mut self.jobs, self.pv.id)
                .unwrap();
        }
    }
}

#[test]
fn a_store_into_a_hole_needs_the_grant_exactly_as_a_new_page_does() {
    let mut w = build(2, false);
    w.set_content(10 * PAGE);
    w.a.map_region(&mut w.vmos, BASE, 10, w.pv, 0, Perms::RW)
        .unwrap();
    let used = w.pages_used();
    // a load of a hole: a clean zero page, no request, no grant
    assert_eq!(
        w.a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            BASE + 4 * PAGE,
            Access::Read
        ),
        Ok(())
    );
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(w.vmos.page_state(w.pv.id, 4), Some(PageState::Clean));
    // a store to that clean zero page asks for the grant (a clean page going dirty), never for contents
    assert_eq!(w.store(4), Err(FaultError::NeedPager(w.grant_need(4))));
    assert_eq!(w.vmos.take_need(), Some(w.grant_need(4)));
    // a store to an absent hole page asks for the grant too, and makes nothing while it waits
    assert_eq!(w.store(6), Err(FaultError::NeedPager(w.grant_need(6))));
    assert_eq!(w.vmos.take_need(), Some(w.grant_need(6)));
    assert_eq!(w.vmos.page_state(w.pv.id, 6), None);
    assert_eq!(w.pages_used(), used + 1, "only the load's page is charged");
    w.grant(4, 5);
    w.grant(6, 7);
    assert_eq!(w.store(4), Ok(()));
    assert_eq!(w.store(6), Ok(()));
    assert_eq!(w.vmos.take_need(), None);
    assert_eq!(w.vmos.page_state(w.pv.id, 4), Some(PageState::Dirty));
    assert_eq!(w.vmos.page_state(w.pv.id, 6), Some(PageState::Dirty));
    assert_eq!(w.vmos.granted_pages(w.pv.id), 0, "both grants were spent");
    assert_eq!(w.pages_used(), used + 2);
}

#[test]
fn a_clients_pwrite_with_a_gap_on_a_trapped_file_dirties_no_page_without_a_grant() {
    let mut w = build(2, false);
    // (page 1's tail, the old end 2 pages: the old tail page stays clean, and the write is refused for the grant of the page it writes)
    w.set_content(PAGE + 100);
    assert_eq!(
        w.put(true, 20 * PAGE + 5, &[7u8; 8]),
        Err(VmoError::NeedGrant)
    );
    assert_eq!(
        w.asked.0,
        20 * PAGE,
        "the grant asked for is the page the write lands in, not the old tail or the gap"
    );
    assert_eq!(
        w.vmos.page_state(w.pv.id, 1),
        Some(PageState::Clean),
        "the old tail page stays clean"
    );
    assert_eq!(w.vmos.unclean_pages(w.pv.id), 0);
    assert_eq!(w.vmos.take_need(), None, "no request for contents either");
    // the length did not move
    assert_eq!(w.vmos.file_content(w.pv.id).unwrap().0, PAGE + 100);
    w.grant(20, 21);
    assert_eq!(
        w.put(true, 20 * PAGE + 5, &[7u8; 8]),
        Ok((8, 20 * PAGE + 5))
    );
    assert_eq!(w.vmos.unclean_pages(w.pv.id), 1);
}

/// A ledger that counts the brackets of a stack's growth, which the zero-fill arm opens around its charges (STR16).
struct Counting<'a> {
    jobs: &'a mut Jobs,
    begins: u64,
}

impl kcore::job::JobsAt for Counting<'_> {
    fn ledger(&mut self) -> &Jobs {
        self.jobs
    }
    fn heads(&self) -> &kcore::jobhead::JobHeads {
        self.jobs.heads()
    }
    fn machine(&self) -> &kcore::machine::Machine {
        self.jobs.machine()
    }
    fn processes(&self, id: JobId) -> u64 {
        self.jobs.processes(id)
    }
    fn growth_begin(&mut self) -> u64 {
        self.begins += 1;
        0
    }
}

/// STR16 review F6: a store that only waits for its grant makes nothing, so it does not open the growth bracket (which takes the ledger's gate in the kernel and is counted in `debug_stat` 264);
/// the store that makes the page does.
///
/// Mutation check: open the bracket in `zero_fill_page` before `zero_fill_grant` and the first count is 1.
#[test]
fn a_store_that_waits_for_its_grant_does_not_enter_the_ledgers_gate() {
    let mut w = build(2, false);
    w.set_content(10 * PAGE);
    w.a.map_region(&mut w.vmos, BASE, 10, w.pv, 0, Perms::RW)
        .unwrap();
    let want = w.grant_need(6);
    let mut c = Counting {
        jobs: &mut w.jobs,
        begins: 0,
    };
    let r = w.a.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut c,
        BASE + 6 * PAGE,
        Access::Write,
    );
    assert_eq!(r, Err(FaultError::NeedPager(want)));
    assert_eq!(c.begins, 0, "a wait for the grant opens no bracket");
    let begins = c.begins;
    w.grant(6, 7);
    let mut c = Counting {
        jobs: &mut w.jobs,
        begins,
    };
    let r = w.a.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut c,
        BASE + 6 * PAGE,
        Access::Write,
    );
    assert_eq!(r, Ok(()));
    assert_eq!(
        c.begins, 1,
        "the store that makes the page brackets its charges"
    );
}
