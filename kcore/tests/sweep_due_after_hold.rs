//! A family's swap-out and reclaim sweeps are **due again when a hold of one of its VMOs ends, and when a write-out ends with the page still resident** (the
//! red `a_starved_entry_marks_before_it_counts` and `a_decommit_ends_the_wait_for_a_swapped_page` of the sockets epic's gate, and of `main` at about one boot in
//! four locally). A sweep step that meets the family's only resident VMO held (a chunked decommit's range, a writeback's protect walk, a supply's source, a
//! SNAPSHOT's fence) or every resident page in transit passes it over; when the round finds nothing else it clears the family's due bit, and the family leaves
//! the sweep's queue. Nothing but a new frame (or a page cleaned, for reclaim) set the bit again, so once the hold or the transit ended the family's resident
//! pages were never swept: every pass of a thread starved for a frame found no family due and staged nothing (the suite's figures: one `Drained` step and one
//! `Nothing` per pass, 30 passes, none on the fill's VMO). The end of the hold, or of the transit, is the event that makes the pages candidates again.
//!
//! The controls (each re-arm replaced by a no-op fails its test at the "due again" `assert!`): `range_end`'s `hold_ended` fails
//! `a_decommit_s_end_makes_the_swap_sweep_due_again`; `protect_end`'s fails `a_writeback_walk_s_end_makes_the_reclaim_sweep_due_again`; `supply_end`'s fails
//! `a_supply_s_end_makes_the_source_s_swap_sweep_due_again`; `snapshot_unfence`'s fails `a_shallow_snapshot_s_fence_end_makes_the_swap_sweep_due_again`;
//! `swap_cancel`'s fails `a_failed_write_makes_the_swap_sweep_due_again` and `an_abandoned_write_out_makes_the_swap_sweep_due_again`; `mark_written`'s fails
//! `a_kernel_write_to_a_page_in_transit_makes_the_swap_sweep_due_again`; `hidden_take`'s fails `a_snapshot_of_pages_in_transit_makes_the_swap_sweep_due_again`;
//! `merge_page`'s fails `a_merge_of_pages_in_transit_makes_the_swap_sweep_due_again`; `take_over_from`'s fails
//! `a_takeover_of_a_page_in_transit_makes_the_swap_sweep_due_again`.
//!
//! Every loop is bounded by a constant.
mod common;
use common::FakeMem;
use kcore::aspace::{AddressSpace, ChildMode, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::pagetable::{PageTable, Perms};
use kcore::swap::{Area, Outcome, Stage};
use kcore::vmofam::Single;
use kcore::Mm;

const PAGES: u64 = 8;

#[test]
fn a_decommit_s_end_makes_the_swap_sweep_due_again() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 1000),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    // (an area was attached: swap is on, and the family's resident pages are the sweep's)
    kcore::swap::set_on();
    let id = vmos
        .create_with(&mut jobs, PAGES, job, true, vmos.host_uids(1))
        .unwrap()
        .id;
    // (the commit makes the frames with swap on: that marks the family due, `page_make`)
    vmos.commit(&mut mm, &mut jobs, id, 0, PAGES).unwrap();
    assert!(vmos.has_swap(), "the family's resident pages are due");
    // a decommit of the last page holds the VMO across its steps
    assert_eq!(
        vmos.range_begin(&mut jobs, id, PAGES - 1, PAGES, None),
        Ok(true)
    );
    // the sweep meets the VMO held: nothing to take now, and the round clears the family's due bit
    assert!(vmos.swap_scan(&mut |_| false).is_none());
    assert!(
        !vmos.has_swap(),
        "a round that found nothing leaves the family off the queue"
    );
    let mut batch = [0u64; kcore::aspace::RANGE_STEP];
    let mut done = false;
    for _ in 0..4 {
        let st = vmos
            .range_step(&mut jobs, id, &mut batch, &|_, _| false)
            .unwrap();
        vmos.range_free(&mut mm, &batch[..st.n]);
        if st.done {
            done = true;
            break;
        }
    }
    assert!(done, "the decommit of one page is one step");
    let _ = vmos.range_end(&mut mm, &mut jobs, id, true);
    // the hold is over: the seven pages left are the sweep's again
    assert!(
        vmos.has_swap(),
        "the end of the hold makes the family's swap sweep due again"
    );
    let mut found = false;
    for _ in 0..4 {
        match vmos.swap_scan(&mut |_| false) {
            Some(p) if p.run.is_some() => {
                found = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(
        found,
        "the sweep names the resident pages once the hold ended"
    );
}

#[test]
fn a_writeback_walk_s_end_makes_the_reclaim_sweep_due_again() {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mine = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_one().unwrap();
    let pv = vmos
        .create_pager_file_in(
            &mut jobs,
            mine,
            (7, None),
            0x77,
            (PAGES * 4096, 1),
            vmos.host_uids(1),
            0,
        )
        .unwrap();
    a.map_region(&mut vmos, 0xffff_ffd0_0000_0000, PAGES, pv, 0, Perms::RW)
        .unwrap();
    // (the source of the supplies is a VMO of another family's in the kernel; here it is one more VMO of this store, with no pages left once supplied)
    let src = vmos.create(&mut jobs, PAGES).id;
    for p in 0..PAGES {
        vmos.write(&mut mm, &mut jobs, src, p * 4096, &[p as u8; 4096])
            .unwrap();
        assert_eq!(vmos.supply(&mut mm, &mut jobs, pv.id, p, 1, src, p), Ok(1));
    }
    assert!(vmos.has_reclaim(), "the supplied clean pages are due");
    // a writeback's walk of its mappings holds the pager's VMO
    vmos.protect_begin(pv.id).unwrap();
    assert!(vmos.reclaim_scan(&mut |_| false).is_none());
    assert!(
        !vmos.has_reclaim(),
        "a round that found nothing leaves the family off the queue"
    );
    vmos.protect_end(pv.id);
    assert!(
        vmos.has_reclaim(),
        "the end of the walk makes the family's reclaim sweep due again"
    );
    assert!(
        vmos.reclaim_scan(&mut |_| false).is_some(),
        "the sweep steps the clean pages once the walk ended"
    );
}

/// A machine with swap on, one area of a window of `PAGES` pages and room for them, and a job.
struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
    area: Area,
}

const AREA: u64 = 1;

fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(4000, 2000),
        mem: FakeMem::default(),
    };
    let jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut frames = Vec::new();
    for _ in 0..PAGES {
        let f = mm.db.alloc().unwrap();
        mm.db.pin(f).unwrap();
        frames.push(f);
    }
    let area = Area::new(AREA, VmoRef { id: 0, uid: 0 }, frames).unwrap();
    assert_eq!(jobs.swap_attach(AREA, 64, None), kcore::job::SwapAttach::Ok);
    kcore::swap::set_on();
    W {
        mm,
        vmos: Vmos::new(),
        jobs,
        job,
        area,
    }
}

impl W {
    /// A root VMO of `pages` pages, every one committed and written (`seed + page`).
    fn vmo(&mut self, pages: u64, seed: u8) -> VmoRef {
        self.vmos.reserve_one().unwrap();
        let v = self
            .vmos
            .create_in(&mut self.jobs, pages, self.job, self.vmos.host_uids(1))
            .unwrap();
        for p in 0..pages {
            self.vmos
                .write(
                    &mut self.mm,
                    &mut self.jobs,
                    v.id,
                    p * 4096,
                    &[seed.wrapping_add(p as u8)],
                )
                .unwrap();
        }
        v
    }

    /// Begin the write-out of page `page` (in transit, its frame pinned): the frame.
    fn begin(&mut self, v: VmoRef, page: u64) -> u64 {
        let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        kcore::swap::out_begin(&mut one, v, page).expect("the page is the sweep's to take")
    }

    /// Begin and stage the write-out of page `page`: its window index.
    fn stage(&mut self, v: VmoRef, page: u64) -> usize {
        let pfn = self.begin(v, page);
        let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        match kcore::swap::out_stage(&mut one, &mut self.area, v, page, pfn) {
            Stage::Staged { idx, .. } => {
                self.area.mark_sent(idx);
                idx
            }
            other => panic!("out_stage: {other:?}"),
        }
    }

    /// The sweep goes round the family and finds nothing (every resident page is in transit or held): the family is off the queue.
    fn swept_dry(&mut self) {
        let mut rounds = 0;
        while let Some(p) = self.vmos.swap_scan(&mut |_| false) {
            assert!(p.run.is_none(), "no page is the sweep's to name: {p:?}");
            rounds += 1;
            assert!(rounds < 64, "the sweep ends");
        }
        assert!(
            !self.vmos.has_swap(),
            "a round that found nothing leaves the family off the queue"
        );
    }

    /// The sweep names a run of VMO `v`'s pages, within a few steps.
    fn names(&mut self, v: VmoRef) -> bool {
        for _ in 0..16 {
            match self.vmos.swap_scan(&mut |_| false) {
                Some(p) if p.run.is_some() && p.vmo.id == v.id => return true,
                Some(_) => {}
                None => return false,
            }
        }
        false
    }
}

#[test]
fn a_failed_write_makes_the_swap_sweep_due_again() {
    let mut w = world();
    let v = w.vmo(2, 10);
    let idx: Vec<usize> = (0..2).map(|p| w.stage(v, p)).collect();
    w.swept_dry();
    // the backend fails both writes: the pages keep their frames, resident and clean (`Outcome::Kept`)
    for i in idx {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        assert_eq!(
            kcore::swap::out_done(&mut one, &mut w.area, i, false),
            Outcome::Kept
        );
    }
    assert!(
        w.vmos.has_swap(),
        "a write-out that ends with the page resident makes the family due again"
    );
    assert!(w.names(v), "the sweep names the pages again");
}

#[test]
fn an_abandoned_write_out_makes_the_swap_sweep_due_again() {
    let mut w = world();
    let v = w.vmo(2, 20);
    let pfns: Vec<u64> = (0..2).map(|p| w.begin(v, p)).collect();
    w.swept_dry();
    for (p, pfn) in pfns.into_iter().enumerate() {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        kcore::swap::out_abandon(&mut one, v, p as u64, pfn);
    }
    assert!(
        w.vmos.has_swap(),
        "a write-out given up before its stage makes the family due again"
    );
    assert!(w.names(v), "the sweep names the pages again");
}

#[test]
fn a_kernel_write_to_a_page_in_transit_makes_the_swap_sweep_due_again() {
    let mut w = world();
    let v = w.vmo(2, 30);
    let _idx: Vec<usize> = (0..2).map(|p| w.stage(v, p)).collect();
    w.swept_dry();
    // a `vmo_write` to both pages: the copies written out are stale, the transit ends
    for p in 0..2u64 {
        w.vmos
            .write(&mut w.mm, &mut w.jobs, v.id, p * 4096, &[0x77])
            .unwrap();
    }
    assert!(
        w.vmos.has_swap(),
        "a write that ends a write-out makes the family due again"
    );
    assert!(w.names(v), "the sweep names the pages again");
}

#[test]
fn a_snapshot_of_pages_in_transit_makes_the_swap_sweep_due_again() {
    let mut w = world();
    let v = w.vmo(4, 40);
    let _idx: Vec<usize> = (0..4).map(|p| w.stage(v, p)).collect();
    w.swept_dry();
    // a SNAPSHOT (deep: the source has no hidden parent) moves the frames to its hidden node and ends their write-outs
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            v.id,
            0,
            4,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, child.id, v.id, 0, 4, ChildMode::Snapshot);
    let hidden = w.vmos.parent_of(v.id).expect("a hidden node");
    assert!(w.vmos.is_hidden(hidden));
    assert!(
        w.vmos.has_swap(),
        "the frames the hidden node took, no longer in transit, make the family due again"
    );
    let hv = w.vmos.vr(hidden);
    assert!(w.names(hv), "the sweep names the hidden node's pages");
}

#[test]
fn a_supply_s_end_makes_the_source_s_swap_sweep_due_again() {
    let mut w = world();
    let src = w.vmo(PAGES, 50);
    // a supply of the source's first two pages holds the whole source (its other pages are still the sweep's after the supply)
    w.vmos.supply_hold(src.id, 0, 2).unwrap();
    w.swept_dry();
    w.vmos.supply_end(src.id);
    assert!(
        w.vmos.has_swap(),
        "the end of the supply's hold makes the source's family due again"
    );
    assert!(w.names(src), "the sweep names the source's pages");
}

#[test]
fn a_shallow_snapshot_s_fence_end_makes_the_swap_sweep_due_again() {
    let mut w = world();
    // a source with a hidden parent (a first, deep SNAPSHOT) and two pages of its own: the next SNAPSHOT is shallow (VID5, the child gets copies)
    let root = w.vmo(PAGES, 60);
    w.vmos.reserve_n(2).unwrap();
    let first = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            root.id,
            0,
            PAGES,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos.child_attach(
        &mut w.jobs,
        first.id,
        root.id,
        0,
        PAGES,
        ChildMode::Snapshot,
    );
    let hidden = w.vmos.vr(w.vmos.parent_of(root.id).expect("a hidden node"));
    for p in 0..2u64 {
        w.vmos
            .write(&mut w.mm, &mut w.jobs, root.id, p * 4096, &[0x10 + p as u8])
            .unwrap();
    }
    // (the hidden node's pages are on their way out: what the sweep could take there is in transit)
    let _idx: Vec<usize> = (0..PAGES).map(|p| w.stage(hidden, p)).collect();
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare_as(
            &mut w.jobs,
            root.id,
            0,
            PAGES,
            w.job,
            ChildMode::Snapshot,
            true,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_stage(&mut w.mm, &mut w.jobs, (child.id, root.id), (0, PAGES));
    w.vmos
        .child_settle(&mut w.mm, &mut w.jobs, (child.id, root.id), (0, PAGES));
    w.vmos
        .child_attach_paid(
            &mut w.jobs,
            child.id,
            root.id,
            0,
            PAGES,
            ChildMode::Snapshot,
        )
        .unwrap();
    assert_eq!(
        w.vmos.parent_of(child.id),
        Some(hidden.id),
        "the SNAPSHOT is shallow: the child hangs under the source's hidden parent"
    );
    w.vmos.snapshot_fence(root.id, child.id);
    // the fence holds the source and the child: nothing else is the sweep's
    w.swept_dry();
    w.vmos.snapshot_unfence(&mut w.mm, &mut w.jobs, root, child);
    assert!(
        w.vmos.has_swap(),
        "the end of the fence makes the family due again"
    );
    let (mut src_named, mut child_named) = (false, false);
    for _ in 0..16 {
        match w.vmos.swap_scan(&mut |_| false) {
            Some(p) if p.run.is_some() => {
                src_named |= p.vmo.id == root.id;
                child_named |= p.vmo.id == child.id;
            }
            Some(_) => {}
            None => break,
        }
        if src_named && child_named {
            break;
        }
    }
    assert!(src_named, "the sweep names the source's own pages");
    assert!(child_named, "the sweep names the child's copies");
}

#[test]
fn a_merge_of_pages_in_transit_makes_the_swap_sweep_due_again() {
    let mut w = world();
    // a fork: a deep SNAPSHOT puts the source's pages in a hidden node with two children, the source and the snapshot
    let v = w.vmo(2, 70);
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            v.id,
            0,
            2,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, child.id, v.id, 0, 2, ChildMode::Snapshot);
    let hidden = w.vmos.vr(w.vmos.parent_of(v.id).expect("a hidden node"));
    // the hidden node's pages are on their way out; the children have none of their own
    let idx: Vec<usize> = (0..2).map(|p| w.stage(hidden, p)).collect();
    w.swept_dry();
    // the snapshot goes: the hidden node merges into the source, its frames move there resident and clean
    w.vmos.release(&mut w.mm, &mut w.jobs, child.id).unwrap();
    assert!(w.vmos.parent_of(v.id).is_none(), "the hidden node merged");
    assert!(
        w.vmos.has_swap(),
        "the pages a merge moved, no longer in transit, make the family due again"
    );
    // (the writes' answers find the hidden node gone and change nothing)
    for i in idx {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let _ = kcore::swap::out_done(&mut one, &mut w.area, i, true);
    }
    assert!(w.names(v), "the sweep names the merged pages");
}

#[test]
fn a_takeover_of_a_page_in_transit_makes_the_swap_sweep_due_again() {
    let mut w = world();
    // a SNAPSHOT of the source's first page only: the hidden node holds both pages, and only the source sees the second
    let v = w.vmo(2, 80);
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            v.id,
            0,
            1,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, child.id, v.id, 0, 1, ChildMode::Snapshot);
    let hidden = w.vmos.vr(w.vmos.parent_of(v.id).expect("a hidden node"));
    let _idx: Vec<usize> = (0..2).map(|p| w.stage(hidden, p)).collect();
    w.swept_dry();
    // a write to the source's second page takes the hidden node's frame over (no other node sees it): the frame is the source's, resident
    w.vmos
        .write(&mut w.mm, &mut w.jobs, v.id, 4096, &[0x99])
        .unwrap();
    assert_eq!(
        w.vmos.committed_pages(v.id),
        Some(1),
        "the write took the frame over"
    );
    assert!(
        w.vmos.has_swap(),
        "a frame taken over from a page in transit makes the family due again"
    );
    assert!(w.names(v), "the sweep names the page taken over");
}
