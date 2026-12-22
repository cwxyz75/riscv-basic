//! STR26 (OD451, items 1 and the work count): the look at the whole of a write before its first byte (`Vmos::file_look_step`).
//!
//! * A file with a limit costs **one comparison**: one call answers, whatever the length of the write.
//! * A trapped file costs a walk of the grant bits, **one leaf (64 pages) a step**: a write of `n` pages takes `ceil(n / 64)` calls (the first `Ok(None)`s, each a place for a preemption point), and visits no entry of any map.
//! * Where a page has no leave the range it asks for is from that page **to the end of the write**, the very range the chunk's own section asks for.
//! * A write inside its grant costs what it did: the chunk's sections are the same with and without the look (the look changes nothing of the file).
mod common;
use common::FakeMem;
use kcore::aspace::{FileAt, Look, Put, VmoError, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::object::ObjId;
use kcore::Mm;

const PAGE: u64 = 4096;

fn client() -> FileAt {
    let mut at = FileAt::NEW;
    at.set_view(true);
    at
}

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    id: VmoRef,
}

fn plain(limit_pages: u64) -> W {
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_in(&mut jobs, 1, job, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    let mut w = W {
        mm: Mm {
            db: FrameDb::new(4000, 60_000),
            mem: FakeMem::default(),
        },
        vmos,
        jobs,
        id,
    };
    let mut at = FileAt::NEW;
    while !w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, 0, 7, &mut at)
        .unwrap()
    {}
    w.vmos
        .attach_grants(w.id.id, (1, ObjId::NONE), (77, &mut 1))
        .unwrap();
    w.vmos
        .grant_raise(w.id.id, 1, 0, limit_pages * PAGE)
        .unwrap();
    w
}

fn trapped(pages: u64) -> (Vmos, Jobs, u64) {
    let mut jobs = Jobs::new();
    let mut vmos = Vmos::new();
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_pager_file_in(
            &mut jobs,
            j,
            (7, None),
            1,
            (pages * PAGE, 1),
            vmos.host_uids(1),
            0,
        )
        .unwrap()
        .id;
    assert!(vmos.set_trap_dirty(id));
    (vmos, jobs, id)
}

/// Grant the pages `[from, to)` of a trapped file, a call (a leaf at most) at a time.
fn grant(vmos: &mut Vmos, jobs: &mut Jobs, id: u64, (from, to): (u64, u64)) {
    let mut at = from;
    while at < to {
        let n = vmos.trap_grant(jobs, id, 7, (at, to)).unwrap();
        assert!(n > 0);
        at += n;
    }
}

/// The calls one look takes, and what it answered.
fn looks(vmos: &Vmos, id: u64, (off, total): (u64, u64)) -> (usize, Look, FileAt) {
    let mut at = client();
    let mut calls = 0;
    loop {
        calls += 1;
        assert!(calls < 10_000);
        if let Some(l) = vmos.file_look_step(id, (off, total), &mut at).unwrap() {
            return (calls, l, at);
        }
    }
}

#[test]
fn a_file_with_a_limit_costs_one_comparison_whatever_the_length() {
    let w = plain(1000);
    for total in [1u64, 64 * 1024, 65 * 1024, 1000 * PAGE] {
        let (calls, l, _) = looks(&w.vmos, w.id.id, (0, total));
        assert_eq!((calls, l), (1, Look::Leave), "total {total}");
    }
    // one byte past the limit asks, still in one call, for the range from the limit to the end
    let (calls, l, at) = looks(&w.vmos, w.id.id, (0, 1000 * PAGE + 1));
    assert_eq!((calls, l), (1, Look::Ask));
    assert_eq!(at.grant_pages(), (1000, 1001));
    // a stream of the server's own side needs no leave
    let mut own = FileAt::NEW;
    assert_eq!(
        w.vmos.file_look_step(w.id.id, (0, 1 << 30), &mut own),
        Ok(Some(Look::Leave))
    );
}

#[test]
fn the_look_asks_for_the_range_the_chunks_own_section_asks_for() {
    let mut w = plain(10);
    // an append of 25 pages over a limit of 10: the look and the section of a chunk that reaches past the limit name the same range
    let (_, l, at) = looks(&w.vmos, w.id.id, (0, 25 * PAGE));
    assert_eq!(l, Look::Ask);
    let mut c = client();
    let r = loop {
        match w.vmos.file_write_step(
            &mut w.mm,
            &mut w.jobs,
            w.id.id,
            Put {
                off: None,
                data: &vec![1u8; 25 * PAGE as usize],
                now: 9,
                more: 0,
            },
            &mut c,
        ) {
            Ok(None) => continue,
            other => break other,
        }
    };
    // (the section writes what the limit holds; the ask for the rest is the call's next section: both begin at the limit)
    match r {
        Err(VmoError::NeedGrant) => assert_eq!(c.grant_pages(), at.grant_pages()),
        Ok(Some((n, _))) => assert_eq!(n as u64, 10 * PAGE),
        other => panic!("{other:?}"),
    }
    assert_eq!(at.grant_pages(), (10, 25));
}

#[test]
fn a_trapped_file_costs_a_leaf_a_step_and_asks_from_the_first_page_without_leave() {
    let (mut vmos, mut jobs, id) = trapped(1000);
    // the pages 0 to 299 and 301 on are granted; 300 is not
    grant(&mut vmos, &mut jobs, id, (0, 300));
    grant(&mut vmos, &mut jobs, id, (301, 1000));
    // 20 pages wholly granted: one leaf or two, so one or two calls
    let (calls, l, _) = looks(&vmos, id, (0, 20 * PAGE));
    assert_eq!((calls, l), (1, Look::Leave));
    // 256 pages (four leaves) granted: four calls
    let (calls, l, _) = looks(&vmos, id, (0, 256 * PAGE));
    assert_eq!((calls, l), (4, Look::Leave));
    // a write over page 300 (leaf 4: pages 256..320): found in the fifth call, the range to the end of the write
    let (calls, l, at) = looks(&vmos, id, (0, 600 * PAGE));
    assert_eq!((calls, l), (5, Look::Ask));
    assert_eq!(at.grant_pages(), (300, 600));
    // a write that begins in the middle of a leaf walks to that leaf's end first
    let (calls, l, _) = looks(&vmos, id, (70 * PAGE, 100 * PAGE));
    assert_eq!((calls, l), (2, Look::Leave));
    // nothing was changed by looking: the same answer again, no page granted or dirty
    let (_, l, _) = looks(&vmos, id, (0, 600 * PAGE));
    assert_eq!(l, Look::Ask);
    assert_eq!(vmos.granted_pages(id), 999);
}

#[test]
fn a_look_at_a_large_trapped_range_visits_no_entry_of_any_map() {
    let (mut vmos, mut jobs, id) = trapped(4096);
    grant(&mut vmos, &mut jobs, id, (0, 4096));
    let before = kcore::fmap::visits();
    let (calls, l, _) = looks(&vmos, id, (0, 4096 * PAGE));
    assert_eq!((calls, l), (64, Look::Leave));
    assert_eq!(kcore::fmap::visits(), before, "no entry of any map visited");
}
