//! MM9: a pager's VMO in the store. A page nobody supplied is asked for (a fault, a kernel read, a PRIVATE child's), `supply` moves frames from an
//! anonymous VMO (nothing is copied, the charge follows), and what a supply must refuse.
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, FaultError, PagerNeed, VmoError, Vmos};

fn child(
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    source: u64,
    off: u64,
    len: u64,
    mode: ChildMode,
) -> Result<u64, VmoError> {
    let c = vmos.child_prepare(jobs, source, off, len, JobId::ROOT, mode, vmos.host_uids(2))?;
    vmos.child_attach(jobs, c.id, source, off, len, mode);
    Ok(c.id)
}
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const BASE: u64 = 0xffff_ffd0_0000_0000;

/// A pager's VMO (STR22: a file VMO, of the largest size, with `pages` pages of content and the dirty trap): the pager is `pager`, the key `key`.
fn pager_vmo(
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    job: JobId,
    (pager, key): (u64, u64),
    pages: u64,
) -> kcore::aspace::VmoRef {
    vmos.reserve_one().unwrap();
    let uid = vmos.host_uids(1);
    vmos.create_pager_file_in(jobs, job, (pager, None), key, (pages * 4096, 1), uid, 0)
        .unwrap()
}

fn world() -> (Mm<FakeMem>, Vmos, Jobs, AddressSpace) {
    let mut mm = Mm {
        db: FrameDb::new(2000, 300),
        mem: FakeMem::default(),
    };
    let a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    (mm, Vmos::new(), Jobs::new(), a)
}

#[test]
fn an_absent_page_is_asked_for_and_a_supply_moves_the_frames_and_the_charge() {
    let (mut mm, mut vmos, mut jobs, mut a) = world();
    let mine = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let pv = pager_vmo(&mut vmos, &mut jobs, mine, (7, 0xabc), 4);
    assert_eq!(vmos.pager_of(pv.id), Some((7, 0xabc, None)));
    a.map_region(&mut vmos, BASE, 4, pv, 0, Perms::RW).unwrap();
    // a fault, a kernel read and a kernel write all name the page
    let need = PagerNeed {
        pager: 7,
        vmo: pv,
        page: 2,
        pages: 1,
    };
    assert_eq!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 2 * 4096, Access::Read),
        Err(FaultError::NeedPager(need))
    );
    assert_eq!(vmos.take_need(), Some(need));
    let mut buf = [0u8; 8];
    assert_eq!(
        vmos.read(&mut mm, pv.id, 2 * 4096, &mut buf),
        Err(VmoError::NeedPager)
    );
    assert_eq!(vmos.take_need(), Some(need));
    assert_eq!(
        vmos.write(&mut mm, &mut jobs, pv.id, 2 * 4096, &buf),
        Err(VmoError::NeedPager)
    );
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, pv.id, 2, 1),
        Err(VmoError::NeedPager)
    );
    assert_eq!(
        vmos.committed_pages(pv.id),
        Some(0),
        "nothing was committed by asking"
    );

    // the pager's source: two pages with a pattern, in a job of its own
    let other = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = vmos
        .create_in(&mut jobs, 2, other, vmos.host_uids(1))
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[0x5a; 4096])
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 4096, &[0xa5; 4096])
        .unwrap();
    let before = (
        jobs.usage(other).unwrap().get(Resource::Pages),
        jobs.usage(mine).unwrap().get(Resource::Pages),
    );
    let free = mm.db.free_count();
    let pfn0 = vmos.frame(src.id, 0).unwrap();
    assert_eq!(
        vmos.supply(&mut mm, &mut jobs, pv.id, 2, 2, src.id, 0),
        Ok(2)
    );
    assert_eq!(
        mm.db.free_count(),
        free,
        "frames moved, none copied or freed"
    );
    assert_eq!(vmos.frame(pv.id, 2), Some(pfn0));
    assert_eq!(vmos.committed_pages(src.id), Some(0));
    assert_eq!(
        jobs.usage(other).unwrap().get(Resource::Pages),
        before.0,
        "an ordinary source keeps the charge of its whole size (OD192)"
    );
    assert_eq!(
        jobs.usage(mine).unwrap().get(Resource::Pages),
        before.1 + 2,
        "the charge moved to the pager VMO's job"
    );
    // and the access now goes through
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 3 * 4096, Access::Read)
        .unwrap();
    vmos.read(&mut mm, pv.id, 2 * 4096 + 5, &mut buf).unwrap();
    assert_eq!(buf, [0x5a; 8]);
    // page 0 and 1 are still asked for
    assert!(matches!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Write),
        Err(FaultError::NeedPager(PagerNeed { page: 0, .. }))
    ));
}

#[test]
fn a_supply_refuses_what_is_not_the_sources_to_give() {
    let (mut mm, mut vmos, mut jobs, mut a) = world();
    let pv = pager_vmo(&mut vmos, &mut jobs, JobId::ROOT, (1, 1), 4);
    let src = vmos.create(&mut jobs, 2).id;
    // nothing committed in the source
    assert_eq!(
        vmos.supply(&mut mm, &mut jobs, pv.id, 0, 1, src, 0),
        Err((0, VmoError::NotSuppliable))
    );
    vmos.commit(&mut mm, &mut jobs, src, 0, 2).unwrap();
    let vr_4654 = vmos.vr(src);
    // a mapping still holds the frame
    a.map_region(&mut vmos, BASE, 2, vr_4654, 0, Perms::RW)
        .unwrap();
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Read)
        .unwrap();
    assert_eq!(
        vmos.supply(&mut mm, &mut jobs, pv.id, 0, 1, src, 0),
        Err((0, VmoError::NotSuppliable))
    );
    a.unmap_region(&mut mm, &mut vmos, &mut jobs, BASE).unwrap();
    // ranges, and a destination that is not a pager's
    assert_eq!(
        vmos.supply(
            &mut mm,
            &mut jobs,
            pv.id,
            abi::user::TOP / 4096 - 1,
            2,
            src,
            0
        ),
        Err((0, VmoError::OutOfRange))
    );
    let plain = vmos.create(&mut jobs, 2).id;
    assert_eq!(
        vmos.supply(&mut mm, &mut jobs, plain, 0, 1, src, 0),
        Err((0, VmoError::NotSuppliable))
    );
    // a source that is a pager's VMO, or has a child
    assert_eq!(
        vmos.supply(&mut mm, &mut jobs, pv.id, 0, 1, pv.id, 0),
        Err((0, VmoError::NotSuppliable))
    );
    let child = child(&mut vmos, &mut jobs, src, 0, 1, ChildMode::Private).unwrap();
    assert_eq!(
        vmos.supply(&mut mm, &mut jobs, pv.id, 0, 1, src, 0),
        Err((0, VmoError::NotSuppliable))
    );
    let _ = child;
    // and the right ones go through, a page already supplied is left alone
    let src2 = vmos.create(&mut jobs, 1).id;
    vmos.commit(&mut mm, &mut jobs, src2, 0, 1).unwrap();
    assert_eq!(vmos.supply(&mut mm, &mut jobs, pv.id, 1, 1, src2, 0), Ok(1));
    let src3 = vmos.create(&mut jobs, 1).id;
    vmos.commit(&mut mm, &mut jobs, src3, 0, 1).unwrap();
    assert_eq!(vmos.supply(&mut mm, &mut jobs, pv.id, 1, 1, src3, 0), Ok(1));
    assert_eq!(
        vmos.committed_pages(src3),
        Some(1),
        "the source keeps the page the destination already had"
    );
}

#[test]
fn a_private_child_asks_the_parents_pager_and_a_snapshot_is_refused() {
    let (mut mm, mut vmos, mut jobs, mut a) = world();
    let pv = pager_vmo(&mut vmos, &mut jobs, JobId::ROOT, (9, 5), 4);
    assert!(matches!(
        child(&mut vmos, &mut jobs, pv.id, 0, 4, ChildMode::Snapshot),
        Err(VmoError::NotCopyable)
    ));
    let child = child(&mut vmos, &mut jobs, pv.id, 1, 2, ChildMode::Private).unwrap();
    let vr_6790 = vmos.vr(child);
    a.map_region(&mut vmos, BASE, 2, vr_6790, 0, Perms::RW)
        .unwrap();
    // child page 1 is the parent's page 2; a write needs the page too (it copies it)
    let need = PagerNeed {
        pager: 9,
        vmo: pv,
        page: 2,
        pages: 1,
    };
    assert_eq!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 4096, Access::Write),
        Err(FaultError::NeedPager(need))
    );
    // once the parent has it, the child reads it, and a write copies it
    let src = vmos.create(&mut jobs, 1).id;
    vmos.write(&mut mm, &mut jobs, src, 0, &[7u8; 4096])
        .unwrap();
    assert_eq!(vmos.supply(&mut mm, &mut jobs, pv.id, 2, 1, src, 0), Ok(1));
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 4096, Access::Write)
        .unwrap();
    let mut b = [0u8; 4];
    vmos.read(&mut mm, child, 4096, &mut b).unwrap();
    assert_eq!(b, [7; 4]);
}

/// T305 B: a supply runs in two families' sections with each family's lock let go between them, so from `supply_hold` to `supply_end` the
/// source is refused to `commit` (`Busy`, RETRY at the call) and to a second supply: what a batch finds in it is what the check found.
#[test]
fn a_source_being_supplied_is_refused_to_commit_and_to_a_second_supply() {
    let (mut mm, mut vmos, mut jobs, _a) = world();
    let src = vmos.create(&mut jobs, 4).id;
    vmos.commit(&mut mm, &mut jobs, src, 0, 2).unwrap();
    vmos.supply_hold(src, 0, 2).unwrap();
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, src, 2, 2),
        Err(VmoError::Busy),
        "a commit of the source while it is supplied"
    );
    assert_eq!(
        vmos.supply_hold(src, 0, 2),
        Err(VmoError::Busy),
        "a second supply from it"
    );
    vmos.supply_end(src);
    vmos.commit(&mut mm, &mut jobs, src, 2, 2).unwrap();
    vmos.supply_hold(src, 0, 4).unwrap();
    vmos.supply_end(src);
}

// ---- T317: dirty tracking and writeback (PG1, PG2, TLB2, COW1) ----

use common::Rng;
use kcore::pagemap::PageState;

/// A pager's VMO of `pages` pages, mapped read-write at `BASE`, with nothing supplied.
fn dirty_world(pages: u64) -> (Mm<FakeMem>, Vmos, Jobs, AddressSpace, u64) {
    let (mm, mut vmos, mut jobs, mut a) = world();
    let pv = pager_vmo(&mut vmos, &mut jobs, JobId::ROOT, (7, 0x77), pages);
    a.map_region(&mut vmos, BASE, pages, pv, 0, Perms::RW)
        .unwrap();
    // (STR22: a pager's VMO is a file with the dirty trap: a store goes dirty only with the server's grant, which these tests give for every page up front)
    vmos.trap_grant(&mut jobs, pv.id, 7, (0, pages)).unwrap();
    (mm, vmos, jobs, a, pv.id)
}

/// Supply page `page` of `pv` from a source of one page of its own (filled with `fill`).
fn supply_one(
    mm: &mut Mm<FakeMem>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    pv: u64,
    page: u64,
    fill: u8,
) {
    let src = vmos.create(jobs, 1).id;
    vmos.write(mm, jobs, src, 0, &[fill; 4096]).unwrap();
    assert_eq!(vmos.supply(mm, jobs, pv, page, 1, src, 0), Ok(1));
}

/// The pages whose translation lets a store through.
fn writable(a: &AddressSpace, mm: &Mm<FakeMem>, pages: u64) -> Vec<u64> {
    (0..pages)
        .filter(|p| {
            a.table()
                .translate(mm, BASE + p * 4096)
                .is_some_and(|t| t.perms.write)
        })
        .collect()
}

#[test]
fn a_page_is_clean_when_supplied_and_a_store_or_a_write_makes_it_dirty() {
    let (mut mm, mut vmos, mut jobs, mut a, pv) = dirty_world(4);
    for p in 0..3 {
        supply_one(&mut mm, &mut vmos, &mut jobs, pv, p, 0x11);
    }
    assert_eq!(vmos.page_state(pv, 0), Some(PageState::Clean));
    assert_eq!(vmos.page_state(pv, 3), None, "not supplied: no state");
    // a read maps the page, read-only: the VMO is writable but the page is clean
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Read)
        .unwrap();
    assert_eq!(vmos.page_state(pv, 0), Some(PageState::Clean));
    assert!(
        writable(&a, &mm, 4).is_empty(),
        "PG2: a clean page has no writable translation"
    );
    // a store faults (the translation lacks write), and makes it dirty with a writable translation
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Write)
        .unwrap();
    assert_eq!(vmos.page_state(pv, 0), Some(PageState::Dirty));
    assert_eq!(writable(&a, &mm, 4), vec![0]);
    // a store to a page that was never read goes straight to dirty
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 4096, Access::Write)
        .unwrap();
    assert_eq!(vmos.page_state(pv, 1), Some(PageState::Dirty));
    // a `vmo_write` (a kernel copy) makes it dirty
    vmos.write(&mut mm, &mut jobs, pv, 2 * 4096 + 3, &[9])
        .unwrap();
    assert_eq!(vmos.page_state(pv, 2), Some(PageState::Dirty));
    // a kernel read does not
    let mut b = [0u8; 4];
    vmos.read(&mut mm, pv, 0, &mut b).unwrap();
    assert_eq!(vmos.unclean_pages(pv), 3);
    // the pager is told once, with the first run, however many pages go dirty
    let n = vmos.take_notice().expect("a notice is owed");
    assert_eq!((n.pager, n.key, n.page, n.pages), (7, 0x77, 0, 3));
    assert_eq!(vmos.take_notice(), None, "told once");
    // and again after it looks at the whole VMO
    let mut runs = [(0, 0); 4];
    assert_eq!(vmos.dirty_query(pv, 0, 4, &mut runs), Ok((1, 1)));
    assert_eq!(runs[0], (0, 3));
    vmos.write(&mut mm, &mut jobs, pv, 3, &[1]).unwrap();
    assert_eq!(vmos.take_notice(), None, "already dirty: nothing new");
}

/// KW1 (AC7): a pager range call names at most `MAX_PAGER_RANGE_PAGES`, so a pager looks at a larger VMO in pieces; the query whose window reaches the
/// VMO's end is the one that finishes the look, and it re-arms the notice as a query of the whole VMO does (one that stops short does not).
#[test]
fn a_query_that_reaches_the_end_rearms_the_notice() {
    let (mut mm, mut vmos, mut jobs, _a, pv) = dirty_world(4);
    for p in 0..4 {
        supply_one(&mut mm, &mut vmos, &mut jobs, pv, p, 0x11);
    }
    vmos.write(&mut mm, &mut jobs, pv, 0, &[1]).unwrap();
    assert!(
        vmos.take_notice().is_some(),
        "the first dirty page is announced"
    );
    let mut runs = [(0, 0); 4];
    // the first piece: the look is not over, so a page that goes dirty now is not announced
    assert_eq!(vmos.dirty_query(pv, 0, 2, &mut runs), Ok((1, 1)));
    vmos.write(&mut mm, &mut jobs, pv, 4096, &[1]).unwrap();
    assert_eq!(
        vmos.take_notice(),
        None,
        "a piece that stops short re-arms nothing"
    );
    // the last piece reaches the end: the next page to go dirty is announced again
    assert_eq!(vmos.dirty_query(pv, 2, 2, &mut runs), Ok((0, 0)));
    vmos.write(&mut mm, &mut jobs, pv, 3 * 4096, &[1]).unwrap();
    assert!(
        vmos.take_notice().is_some(),
        "announced again after the last piece"
    );
}

/// OMM4 (the memory worker sends the notices after the call that owed one has returned): a pager that looks at its VMO while a notice is still owed, and a
/// page that goes dirty after the look, owe **one** notice, not two. A second count with no VMO to name kept the family on the notice queue for ever (the
/// memory worker took it and gave it back in a loop: the one-hart kernel-only boot's stall in `many_processes_and_the_calls_that_once_locked_every_space`).
#[test]
fn a_notice_owed_across_a_look_is_owed_once() {
    let (mut mm, mut vmos, mut jobs, _a, pv) = dirty_world(4);
    for p in 0..4 {
        supply_one(&mut mm, &mut vmos, &mut jobs, pv, p, 0x11);
    }
    vmos.write(&mut mm, &mut jobs, pv, 0, &[1]).unwrap();
    assert!(vmos.has_notices(), "a notice is owed");
    // the pager looks before the notice was sent, then another page goes dirty
    let mut runs = [(0, 0); 4];
    assert_eq!(vmos.dirty_query(pv, 0, 4, &mut runs), Ok((1, 1)));
    vmos.write(&mut mm, &mut jobs, pv, 4096, &[1]).unwrap();
    assert!(vmos.take_notice().is_some(), "the notice");
    assert!(!vmos.has_notices(), "nothing more is owed");
    assert_eq!(vmos.take_notice(), None);
}

#[test]
fn a_writeback_begin_takes_write_away_and_a_store_meanwhile_is_dirty_again() {
    let (mut mm, mut vmos, mut jobs, mut a, pv) = dirty_world(4);
    for p in 0..4 {
        supply_one(&mut mm, &mut vmos, &mut jobs, pv, p, 0x11);
        a.handle_fault(
            &mut mm,
            &mut vmos,
            &mut jobs,
            BASE + p * 4096,
            Access::Write,
        )
        .unwrap();
    }
    assert_eq!(writable(&a, &mm, 4), vec![0, 1, 2, 3]);
    assert_eq!(vmos.writeback_begin(pv, 0, 4), Ok(4));
    assert_eq!(a.write_protect_vmo_range(&mut mm, vmos.vr(pv), 0, 4), 4);
    assert!(
        writable(&a, &mm, 4).is_empty(),
        "no store gets through once the begin is over"
    );
    let _ = a.take_batch();
    assert_eq!(vmos.page_state(pv, 1), Some(PageState::Transit));
    let mut runs = [(0, 0); 4];
    assert_eq!(
        vmos.dirty_query(pv, 0, 4, &mut runs),
        Ok((0, 0)),
        "a page in transit is not dirty"
    );
    // a store to page 1 (it faults: the translation lacks write; the page's grant was spent when it went dirty, so the server grants it again) and a `vmo_write` to page 2 meanwhile
    vmos.trap_grant(&mut jobs, pv, 7, (1, 2)).unwrap();
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 4096, Access::Write)
        .unwrap();
    vmos.write(&mut mm, &mut jobs, pv, 2 * 4096, &[5]).unwrap();
    assert_eq!(vmos.page_state(pv, 1), Some(PageState::Dirty));
    assert_eq!(vmos.page_state(pv, 2), Some(PageState::Dirty));
    // done: the pages still in transit (0 and 3) are clean; 1 and 2 stay dirty
    assert_eq!(vmos.writeback_done(&mut jobs, pv, 0, 4), Ok(2));
    assert_eq!(vmos.page_state(pv, 0), Some(PageState::Clean));
    assert_eq!(vmos.page_state(pv, 3), Some(PageState::Clean));
    assert_eq!(vmos.page_state(pv, 1), Some(PageState::Dirty));
    assert_eq!(vmos.dirty_query(pv, 0, 4, &mut runs), Ok((1, 1)));
    assert_eq!(runs[0], (1, 2));
    // a second done does nothing, and a begin of clean pages moves nothing
    assert_eq!(vmos.writeback_done(&mut jobs, pv, 0, 4), Ok(0));
    assert_eq!(vmos.writeback_begin(pv, 0, 1), Ok(0));
    // out of range, and not a pager's VMO
    assert!(vmos
        .writeback_begin(pv, abi::user::TOP / 4096 - 1, 2)
        .is_err());
    let plain = vmos.create(&mut jobs, 1).id;
    assert!(vmos.writeback_begin(plain, 0, 1).is_err());
}

#[test]
fn the_states_follow_a_reference_model_under_random_stores_writes_begins_and_dones() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum M {
        Absent,
        Clean,
        Dirty,
        Transit,
    }
    const N: u64 = 12;
    for seed in 1..=40u64 {
        let (mut mm, mut vmos, mut jobs, mut a, pv) = dirty_world(N);
        let mut model = [M::Absent; N as usize];
        let mut rng = Rng::new(seed);
        for step in 0..400 {
            let p = rng.below(N);
            let lo = rng.below(N);
            let len = 1 + rng.below(N - lo);
            let what;
            match rng.below(8) {
                0 => {
                    what = "supply";
                    if model[p as usize] == M::Absent {
                        supply_one(&mut mm, &mut vmos, &mut jobs, pv, p, p as u8);
                        model[p as usize] = M::Clean;
                    }
                }
                1 => {
                    what = "load";
                    let r = a.handle_fault(
                        &mut mm,
                        &mut vmos,
                        &mut jobs,
                        BASE + p * 4096,
                        Access::Read,
                    );
                    assert_eq!(
                        r.is_ok(),
                        model[p as usize] != M::Absent,
                        "seed {seed} step {step}"
                    );
                    let _ = vmos.take_need();
                }
                2 | 3 => {
                    what = "store";
                    let va = BASE + p * 4096;
                    // (the hardware: a translation with write lets the store through with nothing told; only a fault reaches the kernel)
                    let through = a.table().translate(&mm, va).is_some_and(|t| t.perms.write);
                    if through {
                        assert_eq!(
                            model[p as usize],
                            M::Dirty,
                            "seed {seed} step {step}: PG2, a writable translation of a page that is not dirty"
                        );
                    } else {
                        // (the server grants the page first: a grant is spent by the page going dirty, STR22)
                        vmos.trap_grant(&mut jobs, pv, 7, (p, p + 1)).unwrap();
                        let r = a.handle_fault(&mut mm, &mut vmos, &mut jobs, va, Access::Write);
                        if model[p as usize] == M::Absent {
                            assert!(r.is_err(), "seed {seed} step {step}");
                            let _ = vmos.take_need();
                        } else {
                            r.unwrap();
                            model[p as usize] = M::Dirty;
                        }
                    }
                }
                4 => {
                    what = "vmo_write";
                    let r = vmos.write(&mut mm, &mut jobs, pv, p * 4096 + 1, &[7]);
                    if model[p as usize] == M::Absent {
                        assert_eq!(r, Err(VmoError::NeedPager), "seed {seed} step {step}");
                        let _ = vmos.take_need();
                    } else {
                        r.unwrap();
                        model[p as usize] = M::Dirty;
                    }
                }
                5 => {
                    what = "begin";
                    let mut moved = 0;
                    for i in lo..lo + len {
                        if model[i as usize] == M::Dirty {
                            model[i as usize] = M::Transit;
                            moved += 1;
                        }
                    }
                    assert_eq!(
                        vmos.writeback_begin(pv, lo, len),
                        Ok(moved),
                        "seed {seed} step {step}"
                    );
                    a.write_protect_vmo_range(&mut mm, vmos.vr(pv), lo, len);
                    let _ = a.take_batch();
                    for w in writable(&a, &mm, N) {
                        assert_ne!(
                            model[w as usize],
                            M::Transit,
                            "seed {seed} step {step}: TLB2, a writable translation of a page in transit"
                        );
                    }
                }
                6 => {
                    what = "done";
                    let mut cleaned = 0;
                    for i in lo..lo + len {
                        if model[i as usize] == M::Transit {
                            model[i as usize] = M::Clean;
                            cleaned += 1;
                        }
                    }
                    assert_eq!(
                        vmos.writeback_done(&mut jobs, pv, lo, len),
                        Ok(cleaned),
                        "seed {seed} step {step}"
                    );
                }
                _ => {
                    what = "query";
                    let mut runs = [(0u64, 0u64); 16];
                    let (actual, avail) = vmos.dirty_query(pv, lo, len, &mut runs).unwrap();
                    let mut want: Vec<(u64, u64)> = Vec::new();
                    for i in lo..lo + len {
                        if model[i as usize] == M::Dirty {
                            match want.last_mut() {
                                Some(r) if r.0 + r.1 == i => r.1 += 1,
                                _ => want.push((i, 1)),
                            }
                        }
                    }
                    assert_eq!(
                        (actual, avail),
                        (want.len(), want.len()),
                        "seed {seed} step {step}"
                    );
                    assert_eq!(&runs[..actual], &want[..], "seed {seed} step {step}");
                }
            }
            // every step: every page's state is the model's, and a writable translation is only of a dirty page (PG2)
            for i in 0..N {
                let got = match vmos.page_state(pv, i) {
                    None => M::Absent,
                    Some(PageState::Clean) => M::Clean,
                    Some(PageState::Dirty) => M::Dirty,
                    Some(PageState::Transit) => M::Transit,
                };
                assert_eq!(
                    got, model[i as usize],
                    "seed {seed} step {step} ({what}) page {i}"
                );
            }
            for w in writable(&a, &mm, N) {
                assert_eq!(
                    model[w as usize],
                    M::Dirty,
                    "seed {seed} step {step} ({what}): PG2, page {w}"
                );
            }
        }
    }
}

#[test]
fn a_private_child_of_a_pager_vmo_still_copies_on_write() {
    let (mut mm, mut vmos, mut jobs, _a, pv) = dirty_world(2);
    supply_one(&mut mm, &mut vmos, &mut jobs, pv, 0, 0x33);
    let c = child(&mut vmos, &mut jobs, pv, 0, 2, ChildMode::Private).unwrap();
    let mut b = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let vr_23687 = vmos.vr(c);
    b.map_region(&mut vmos, BASE, 2, vr_23687, 0, Perms::RW)
        .unwrap();
    b.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Write)
        .unwrap();
    // (COW1) the write went to the child's own copy: the parent's page is still clean and its contents unchanged
    assert_eq!(vmos.page_state(pv, 0), Some(PageState::Clean));
    let mut buf = [0u8; 2];
    vmos.read(&mut mm, pv, 0, &mut buf).unwrap();
    assert_eq!(buf, [0x33, 0x33]);
    assert_eq!(
        vmos.take_notice(),
        None,
        "a private copy owes the pager nothing"
    );
}

/// (STR22: a pager's VMO has the largest size for its whole life, so there is no shrink by `vmo_set_size` to test: the cut of a file's content size is `file_cut.rs`'s and `pager_file.rs`'s.)
#[test]
fn a_decommit_keeps_unclean_pages() {
    let (mut mm, mut vmos, mut jobs, _a, pv) = dirty_world(6);
    for p in 0..6 {
        supply_one(&mut mm, &mut vmos, &mut jobs, pv, p, 0x44);
    }
    vmos.write(&mut mm, &mut jobs, pv, 4096, &[1]).unwrap();
    // a decommit of the whole VMO takes the clean pages and refuses (BAD_STATE in the call) to take the dirty one: it is kept, whole
    assert_eq!(
        vmos.decommit(&mut mm, &mut jobs, pv, 0, 6),
        Err(VmoError::Unclean)
    );
    assert_eq!(vmos.page_state(pv, 1), Some(PageState::Dirty));
    assert_eq!(vmos.page_state(pv, 0), None, "the clean ones went");
    assert_eq!(vmos.unclean_pages(pv), 1);
}

#[test]
fn the_first_dirty_run_stops_at_its_end_across_leaves() {
    use kcore::pagemap::PageMap;
    let mut m = PageMap::from_run(200, 100);
    assert_eq!(m.first_dirty_run(0, 200), None);
    for p in [62, 63, 64, 65, 130] {
        assert!(m.mark_dirty(p));
    }
    assert_eq!(
        m.first_dirty_run(0, 200),
        Some((62, 4)),
        "across the leaf edge"
    );
    assert_eq!(m.first_dirty_run(64, 200), Some((64, 2)));
    assert_eq!(m.first_dirty_run(66, 200), Some((130, 1)));
    assert_eq!(m.first_dirty_run(0, 64), Some((62, 2)), "cut by the window");
    m.begin_writeback(0, 200);
    assert_eq!(m.first_dirty_run(0, 200), None, "in transit is not dirty");
    let mut out = [(0, 0); 4];
    for (a, b) in [(0u64, 200u64), (60, 70), (64, 131)] {
        let (n, _) = m.dirty_runs(a, b, &mut out);
        assert_eq!(n, 0);
    }
}

/// NR1: a kernel call over several absent pages posts the **run** it needs from the first absent page, as far as its range goes and the pager owes them: a `vmo_write`, a
/// `vmo_commit` and a `vmo_read` (the kernel then asks the pager for the run in one request and makes the call again once); a fault asks for one page.
#[test]
fn a_call_over_absent_pages_posts_the_run_it_needs() {
    let (mut mm, mut vmos, mut jobs, mut a) = world();
    let pv = pager_vmo(&mut vmos, &mut jobs, JobId::ROOT, (7, 0xabc), 8);
    let run = |first: u64, pages: u32| PagerNeed {
        pager: 7,
        vmo: pv,
        page: first,
        pages,
    };
    // a write of five pages from page 1 needs the five
    assert_eq!(
        vmos.write(&mut mm, &mut jobs, pv.id, 4096, &[1u8; 5 * 4096]),
        Err(VmoError::NeedPager)
    );
    assert_eq!(vmos.take_need(), Some(run(1, 5)));
    // a read of pages 2..5 (from the middle of page 2 to the middle of page 4) needs three
    let mut buf = vec![0u8; 2 * 4096];
    assert_eq!(
        vmos.read(&mut mm, pv.id, 2 * 4096 + 100, &mut buf),
        Err(VmoError::NeedPager)
    );
    assert_eq!(vmos.take_need(), Some(run(2, 3)));
    // a commit of pages 2..4
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, pv.id, 2, 2),
        Err(VmoError::NeedPager)
    );
    assert_eq!(vmos.take_need(), Some(run(2, 2)));
    // a fault asks for its one page
    a.map_region(&mut vmos, BASE, 8, pv, 0, Perms::RW).unwrap();
    assert_eq!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 2 * 4096, Access::Read),
        Err(FaultError::NeedPager(run(2, 1)))
    );
    vmos.take_need();
    // page 4 is supplied: the run from page 1 ends before it, and the next absent page starts a run of its own
    let other = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = vmos
        .create_in(&mut jobs, 1, other, vmos.host_uids(1))
        .unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[0x5a; 4096])
        .unwrap();
    assert_eq!(
        vmos.supply(&mut mm, &mut jobs, pv.id, 4, 1, src.id, 0),
        Ok(1)
    );
    assert_eq!(
        vmos.write(&mut mm, &mut jobs, pv.id, 4096, &[1u8; 6 * 4096]),
        Err(VmoError::NeedPager)
    );
    assert_eq!(
        vmos.take_need(),
        Some(run(1, 3)),
        "the run ends at the page that is there"
    );
    assert_eq!(
        vmos.write(&mut mm, &mut jobs, pv.id, 4 * 4096, &[1u8; 3 * 4096]),
        Err(VmoError::NeedPager)
    );
    assert_eq!(
        vmos.take_need(),
        Some(run(5, 2)),
        "a call that begins with a page that is there asks for the first absent one, and the pages after it"
    );
}
