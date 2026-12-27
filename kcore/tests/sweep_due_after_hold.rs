//! A family's swap-out and reclaim sweeps are **due again when a hold of one of its VMOs ends** (the red `a_starved_entry_marks_before_it_counts` and
//! `a_decommit_ends_the_wait_for_a_swapped_page` of the sockets epic's gate, and of `main` at about one boot in four locally). A sweep step that meets the family's
//! only resident VMO held (a chunked decommit's range, a writeback's protect walk, a supply, a SNAPSHOT's fence) passes it over; when the round finds nothing
//! else it clears the family's due bit, and the family leaves the sweep's queue. Nothing but a new frame (or a page cleaned, for reclaim) set the bit again, so
//! once the hold ended the family's resident pages were never swept: every pass of a thread starved for a frame found no family due and staged nothing (the
//! suite's figures: one `Drained` step and one `Nothing` per pass, 30 passes, none on the fill's VMO). The end of the hold is the event that makes the pages
//! candidates again.
//!
//! The controls: with the re-arm at the hold's end removed (`Vmos::hold_ended`), `a_decommit_s_end_makes_the_swap_sweep_due_again` and
//! `a_writeback_walk_s_end_makes_the_reclaim_sweep_due_again` fail at their last `assert!`.
//!
//! Every loop is bounded by a constant.
mod common;
use common::FakeMem;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::pagetable::{PageTable, Perms};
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
    vmos.commit(&mut mm, &mut jobs, id, 0, PAGES).unwrap();
    vmos.mark_swap_due();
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
