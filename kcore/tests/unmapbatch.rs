//! T312: the unmap batch and the ASID set (SCHED-SMP-SPEC 3.10, OD158 (1), T205 item 3, TLB2).
//!
//! * the batch as a property: ranges merged, ascending and apart; the 64-page and range-count limits; the whole-ASID form; the kind of change; the plan of
//!   steps for the ASIDs a space holds; `commit` flushes before it releases;
//! * the ASID set: the current one, the old ones a refresh leaves, the overflow, the prune;
//! * the address space: after every kind of operation that takes a translation away or lowers one, the batch names every page whose entry changed (an
//!   independent oracle: a walk of the table before and after).
mod common;
use common::FakeMem;
use kcore::asid::{AsTag, AsidSet, AsidSnapshot, Asids, SET_MAX};
use kcore::aspace::{Access, AddressSpace, Gone, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::pagetable::{PageTable, Perms, Translation};
use kcore::unmapbatch::{Change, Step, UnmapBatch, BATCH_PAGES, BATCH_RANGES, PAGE};
use kcore::Mm;
use std::collections::{BTreeMap, BTreeSet};

struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

const BASE: u64 = 0x10_0000_0000;

fn pages_of(b: &UnmapBatch) -> BTreeSet<u64> {
    b.ranges()
        .iter()
        .flat_map(|r| (0..r.pages).map(move |i| r.start + i * PAGE))
        .collect()
}

#[test]
fn ranges_are_merged_ascending_and_apart() {
    let mut b = UnmapBatch::new();
    assert!(b.is_empty() && !b.is_whole() && b.kind().is_none());
    b.note_page(BASE + 5 * PAGE, Change::Removal);
    b.note_page(BASE + 3 * PAGE, Change::Removal);
    b.note_page(BASE + 4 * PAGE, Change::Removal);
    b.note_page(BASE + 3 * PAGE, Change::Removal); // (again)
    assert_eq!(b.ranges().len(), 1, "3, 4 and 5 are one run");
    assert_eq!(
        (b.ranges()[0].start, b.ranges()[0].pages),
        (BASE + 3 * PAGE, 3)
    );
    b.note_page(BASE + 9 * PAGE, Change::Removal);
    b.note_page(BASE + PAGE, Change::Removal);
    let r: Vec<_> = b.ranges().iter().map(|r| (r.start, r.pages)).collect();
    assert_eq!(
        r,
        vec![(BASE + PAGE, 1), (BASE + 3 * PAGE, 3), (BASE + 9 * PAGE, 1)]
    );
    // a page that joins two runs makes them one
    b.note_range(BASE + 6 * PAGE, 3, Change::Removal);
    assert_eq!(b.ranges().len(), 2);
    assert_eq!(b.pages(), 1 + 7);
    // an address inside a page names that page
    let mut c = UnmapBatch::new();
    c.note_page(BASE + 0x123, Change::Removal);
    assert_eq!((c.ranges()[0].start, c.ranges()[0].pages), (BASE, 1));
}

#[test]
fn the_batch_is_whole_above_64_pages_and_above_the_range_limit() {
    // 64 pages are a range; 65 are the ASID whole
    let mut b = UnmapBatch::new();
    b.note_range(BASE, BATCH_PAGES, Change::Removal);
    assert!(!b.is_whole());
    assert_eq!(b.pages(), BATCH_PAGES);
    b.note_page(BASE + BATCH_PAGES * PAGE, Change::Removal);
    assert!(b.is_whole(), "65 pages in a run");
    assert!(b.ranges().is_empty() && b.pages() == 0);
    // one page at a time
    let mut b = UnmapBatch::new();
    for i in 0..65 {
        b.note_page(BASE + i * PAGE, Change::Removal);
    }
    assert!(b.is_whole(), "65 pages one at a time");
    // BATCH_RANGES separate pages fill the batch; one more is more ranges than it holds
    let mut b = UnmapBatch::new();
    for i in 0..BATCH_RANGES as u64 {
        b.note_page(BASE + i * 2 * PAGE, Change::Removal);
    }
    assert!(!b.is_whole() && b.ranges().len() == BATCH_RANGES);
    b.note_page(BASE + 100 * PAGE, Change::Removal);
    assert!(b.is_whole(), "{} ranges and one more", BATCH_RANGES);
    // but a page that joins a run is no new range
    let mut b = UnmapBatch::new();
    for i in 0..BATCH_RANGES as u64 {
        b.note_page(BASE + i * 2 * PAGE, Change::Removal);
    }
    b.note_page(BASE + PAGE, Change::Removal);
    assert!(!b.is_whole());
    // a whole batch stays whole and still has its kind
    let mut b = UnmapBatch::new();
    b.note_range(BASE, 1000, Change::Downgrade);
    assert!(b.is_whole() && b.kind() == Some(Change::Downgrade));
    b.note_page(BASE, Change::Removal);
    assert!(b.is_whole() && b.kind() == Some(Change::Removal));
    // freed tables make it whole
    let mut b = UnmapBatch::new();
    b.note_page(BASE, Change::Downgrade);
    b.note_tables();
    assert!(b.is_whole() && b.kind() == Some(Change::Removal));
}

fn runs_of(set: &BTreeSet<u64>) -> usize {
    let mut runs = 0;
    let mut prev: Option<u64> = None;
    for &p in set {
        if prev.is_none_or(|q| p != q + PAGE) {
            runs += 1;
        }
        prev = Some(p);
    }
    runs
}

#[test]
fn the_batch_names_exactly_the_pages_noted_and_is_whole_exactly_when_they_did_not_fit() {
    // against a set of pages, over random notes of one page or a run: whole if and only if, at some point, the pages or the runs were more than the batch
    // holds (a whole batch stays whole whatever is noted later, even if later notes would have joined the runs)
    for seed in 1..=500u64 {
        let mut rng = Lcg(seed);
        let mut b = UnmapBatch::new();
        let mut set = BTreeSet::new();
        let (mut removal, mut unfit) = (false, false);
        let steps = 1 + rng.next(40);
        for _ in 0..steps {
            let start = BASE + rng.next(120) * PAGE;
            let big = rng.next(5) == 0;
            let n = 1 + rng.next(if big { 40 } else { 3 });
            let kind = if rng.next(3) == 0 {
                Change::Downgrade
            } else {
                Change::Removal
            };
            removal |= kind == Change::Removal;
            b.note_range(start, n, kind);
            for i in 0..n {
                set.insert(start + i * PAGE);
            }
            unfit |= set.len() as u64 > BATCH_PAGES || runs_of(&set) > BATCH_RANGES;
            assert_eq!(b.is_whole(), unfit, "seed {seed}");
        }
        assert_eq!(b.kind() == Some(Change::Removal), removal, "seed {seed}");
        if b.is_whole() {
            assert!(b.ranges().is_empty() && b.pages() == 0);
            continue;
        }
        assert_eq!(pages_of(&b), set, "seed {seed}: the ranges are the pages");
        assert_eq!(b.pages(), set.len() as u64);
        for w in b.ranges().windows(2) {
            assert!(w[0].end() < w[1].start, "seed {seed}: ascending and apart");
        }
    }
}

fn steps_of(b: &UnmapBatch, asids: &AsidSnapshot) -> Vec<Step> {
    let mut v = Vec::new();
    b.plan(asids, |s| v.push(s));
    v
}

#[test]
fn the_plan_is_by_range_by_asid_or_the_whole_tlb() {
    let one = AsidSnapshot::of(&[7]);
    let two = AsidSnapshot::of(&[7, 9]);
    let mut b = UnmapBatch::new();
    assert!(
        steps_of(&b, &one).is_empty(),
        "nothing changed: nothing to flush"
    );
    b.note_page(BASE, Change::Removal);
    assert!(
        steps_of(&b, &AsidSnapshot::of(&[])).is_empty(),
        "no ASID: no hart has the space cached"
    );
    let s = steps_of(&b, &one);
    assert_eq!(s.len(), 1);
    assert!(
        matches!(s[0], Step::Range { asid: 7, range } if range.start == BASE && range.pages == 1 && range.bytes() == PAGE)
    );
    // two ASIDs: the range under each (the old one a refresh left too)
    let s = steps_of(&b, &two);
    assert_eq!(s.len(), 2);
    assert!(s.iter().any(|x| matches!(x, Step::Range { asid: 7, .. })));
    assert!(s.iter().any(|x| matches!(x, Step::Range { asid: 9, .. })));
    // more ASIDs than the set keeps: the whole TLB, once
    assert_eq!(
        steps_of(&b, &AsidSnapshot::overflowed()),
        vec![Step::WholeTlb]
    );
    // a whole batch: each ASID whole
    let mut w = UnmapBatch::new();
    w.note_range(BASE, BATCH_PAGES + 1, Change::Removal);
    assert_eq!(steps_of(&w, &two), vec![Step::Asid(7), Step::Asid(9)]);
    // ranges that would be more calls than MAX_STEPS: each ASID whole
    let mut f = UnmapBatch::new();
    for i in 0..4 {
        f.note_page(BASE + i * 2 * PAGE, Change::Removal);
    }
    assert_eq!(steps_of(&f, &one).len(), 4);
    assert_eq!(steps_of(&f, &two).len(), 8);
    assert_eq!(
        steps_of(&f, &AsidSnapshot::of(&[7, 9, 11])),
        vec![Step::Asid(7), Step::Asid(9), Step::Asid(11)]
    );
    // a 65-page batch is not counted as ranges (the mutation: it would name 65 pages)
    let mut n = UnmapBatch::new();
    for i in 0..65 {
        n.note_page(BASE + i * PAGE, Change::Removal);
    }
    assert!(steps_of(&n, &one)
        .iter()
        .all(|s| matches!(s, Step::Asid(7))));
}

#[test]
fn the_frames_go_only_after_the_flush() {
    let mut b = UnmapBatch::new();
    b.note_page(BASE, Change::Removal);
    let log = std::cell::RefCell::new(Vec::new());
    let r = b.commit(
        |batch| {
            assert_eq!(batch.ranges().len(), 1);
            log.borrow_mut().push("flush");
        },
        || {
            log.borrow_mut().push("release");
            5
        },
    );
    assert_eq!(r, 5);
    assert_eq!(*log.borrow(), vec!["flush", "release"]);
}

#[test]
fn the_absorbed_batch_is_the_union() {
    let mut a = UnmapBatch::new();
    a.note_page(BASE, Change::Downgrade);
    let mut b = UnmapBatch::new();
    b.note_page(BASE + 10 * PAGE, Change::Removal);
    a.absorb(&b);
    assert_eq!(a.ranges().len(), 2);
    assert_eq!(a.kind(), Some(Change::Removal));
    let mut w = UnmapBatch::new();
    w.note_tables();
    a.absorb(&w);
    assert!(a.is_whole());
}

// ---- the ASID set ----

#[test]
fn the_set_holds_the_current_asid_and_the_old_ones_a_refresh_left() {
    let s = AsidSet::new();
    assert!(s.snapshot_after_change().asids().is_empty());
    let asids = Asids::new(2); // 3 ASIDs per generation
    let mut tag = asids.alloc();
    s.note(tag);
    assert_eq!(s.snapshot_after_change().asids(), &[tag.asid]);
    s.note(tag); // (again: no change)
    assert_eq!(s.snapshot_after_change().asids(), &[tag.asid]);
    assert!(!s.has_old());
    // the generation turns and the space is refreshed: the old ASID stays, for a hart that runs on under it
    for _ in 0..3 {
        asids.alloc();
    }
    let old = tag;
    assert!(asids.refresh(&mut tag));
    s.note(tag);
    let snap = s.snapshot_after_change();
    assert!(snap.asids().contains(&old.asid) && snap.asids().contains(&tag.asid));
    assert!(snap.asids().len() <= 2 && !snap.overflow());
    assert!(s.has_old());
    // not pruned while a hart has not flushed since `old`'s generation
    assert!(!s.prune(|gen| gen > old.gen));
    assert!(s.snapshot_after_change().asids().contains(&old.asid) || old.asid == tag.asid);
    // pruned once every hart has
    assert!(s.prune(|gen| gen == old.gen));
    assert_eq!(s.snapshot_after_change().asids(), &[tag.asid]);
    assert!(!s.has_old());
}

#[test]
fn the_set_overflows_to_the_whole_tlb_beyond_a_few_asids() {
    let s = AsidSet::new();
    for asid in 1..=(SET_MAX as u16) {
        s.note(AsTag {
            asid,
            gen: asid.into(),
        });
    }
    let snap = s.snapshot_after_change();
    assert_eq!(snap.asids().len(), SET_MAX);
    assert!(!snap.overflow());
    s.note(AsTag { asid: 99, gen: 99 });
    let snap = s.snapshot_after_change();
    assert!(snap.overflow(), "one more than the set keeps");
    assert!(snap.asids().contains(&99), "the current one is still named");
    // the plan for an overflowed set is the whole TLB
    let mut b = UnmapBatch::new();
    b.note_page(BASE, Change::Removal);
    assert_eq!(steps_of(&b, &snap), vec![Step::WholeTlb]);
    // all dead: back to the current one
    assert!(s.prune(|_| true));
    let snap = s.snapshot_after_change();
    assert_eq!(snap.asids(), &[99]);
    assert!(!snap.overflow());
}

#[test]
fn the_same_asid_in_a_new_generation_is_one_entry() {
    let s = AsidSet::new();
    s.note(AsTag { asid: 3, gen: 1 });
    s.note(AsTag { asid: 3, gen: 2 });
    assert_eq!(s.snapshot_after_change().asids(), &[3]);
    assert!(!s.has_old());
}

// ---- the address space: every changed entry is in the batch ----

type Snap = BTreeMap<u64, Translation>;

fn snapshot(a: &AddressSpace, mm: &Mm<FakeMem>) -> Snap {
    let mut m = BTreeMap::new();
    a.table().for_each_leaf(mm, &mut |va, t, _| {
        m.insert(va, t);
    });
    m
}

/// The pages whose entry went, changed frame, or lost a permission.
fn lowered(before: &Snap, after: &Snap) -> Vec<u64> {
    before
        .iter()
        .filter(|&(va, b)| match after.get(va) {
            None => true,
            Some(n) => {
                n.pfn != b.pfn
                    || (b.perms.read && !n.perms.read)
                    || (b.perms.write && !n.perms.write)
                    || (b.perms.exec && !n.perms.exec)
            }
        })
        .map(|(&va, _)| va)
        .collect()
}

fn covered(batch: &UnmapBatch, va: u64) -> bool {
    batch.is_whole() || batch.ranges().iter().any(|r| va >= r.start && va < r.end())
}

fn world() -> (Mm<FakeMem>, Vmos, Jobs, AddressSpace, JobId) {
    let mut mm = Mm {
        db: FrameDb::new(4000, 3000),
        mem: FakeMem::default(),
    };
    let vmos = Vmos::new();
    let jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    (mm, vmos, jobs, a, job)
}

/// Three regions (A: 40 pages, B: 100, C: 12), every page touched, with holes between.
fn fill(
    mm: &mut Mm<FakeMem>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    a: &mut AddressSpace,
    job: JobId,
) -> [(u64, u64, u64); 3] {
    let mut out = [(0, 0, 0); 3];
    let mut at = BASE;
    for (i, n) in [40u64, 100, 12].into_iter().enumerate() {
        let id = vmos.create_in(jobs, n, job, vmos.host_uids(1)).unwrap();
        a.map_region(vmos, at, n, id, 0, Perms::RW).unwrap();
        for p in 0..n {
            a.handle_fault(mm, vmos, jobs, at + p * PAGE, Access::Write)
                .unwrap();
        }
        out[i] = (at, n, id.id);
        at += (n + 3) * PAGE;
    }
    // (the faults are mappings, not changes: nothing is waiting)
    assert!(!a.batch_pending());
    out
}

#[test]
fn every_operation_that_takes_a_translation_away_or_lowers_one_notes_it() {
    // each operation on a fresh space: the entries that went or lost a right between a walk before and a walk after are all in the batch
    for op in 0..9u32 {
        let (mut mm, mut vmos, mut jobs, mut a, job) = world();
        let regs = fill(&mut mm, &mut vmos, &mut jobs, &mut a, job);
        let (b0, n0, id0) = regs[0];
        let (b1, n1, id1) = regs[1];
        let before = snapshot(&a, &mm);
        let what: &str;
        match op {
            0 => {
                what = "unmap (steps)";
                a.unmap_begin(&mut vmos, b0 + 5 * PAGE, 20 * PAGE).unwrap();
                loop {
                    let (done, _) =
                        a.unmap_step(&mut mm, &mut vmos, &mut jobs, b0, b0 + n0 * PAGE, 8, 256);
                    if done {
                        break;
                    }
                }
            }
            1 => {
                what = "protect to read-only (a downgrade)";
                a.protect_range(
                    &mut mm,
                    &mut vmos,
                    &mut jobs,
                    b1 + 10 * PAGE,
                    30 * PAGE,
                    Perms::R,
                )
                .unwrap();
            }
            2 => {
                what = "protect to none";
                a.protect_range(
                    &mut mm,
                    &mut vmos,
                    &mut jobs,
                    b1 + 10 * PAGE,
                    5 * PAGE,
                    Perms {
                        read: false,
                        write: false,
                        exec: false,
                        user: true,
                    },
                )
                .unwrap();
            }
            3 => {
                what = "write-protect (a SNAPSHOT's)";
                assert!(a.write_protect_vmo(&mut mm, vmos.vr(id1)) > 0);
            }
            4 => {
                what = "unmap_vmo_pages (decommit, shrink, pager supply, copy log)";
                assert!(a.unmap_vmo_pages(&mut mm, vmos.vr(id1), 20, 15) > 0);
            }
            5 => {
                what = "unmap_region";
                a.unmap_region(&mut mm, &mut vmos, &mut jobs, b0).unwrap();
            }
            6 => {
                what = "replace_clear_step";
                let mut cursor = b1;
                a.replace_clear_step(&mut mm, &mut cursor, b1 + n1 * PAGE, 30, 960);
            }
            7 => {
                what = "destroy_user_chunk (teardown)";
                let mut mem = kcore::vmofam::Single::new(&mut mm, &mut vmos, &mut jobs);
                let mut gone = Gone::new();
                a.destroy_user_chunk_in(&mut mem, 50, &mut gone);
                gone.release(&mut mem);
            }
            _ => {
                a.protect_range(&mut mm, &mut vmos, &mut jobs, b1, 10 * PAGE, Perms::R)
                    .unwrap();
                let _ = a.take_batch();
                let mid = snapshot(&a, &mm);
                a.protect_range(&mut mm, &mut vmos, &mut jobs, b1, 10 * PAGE, Perms::RW)
                    .unwrap();
                let after = snapshot(&a, &mm);
                assert!(
                    lowered(&mid, &after).is_empty(),
                    "an upgrade lowers nothing"
                );
                assert!(!a.batch_pending(), "and notes nothing: no hart may keep a stale, less permissive entry that matters");
                continue;
            }
        }
        let after = snapshot(&a, &mm);
        let lost = lowered(&before, &after);
        assert!(!lost.is_empty(), "{what}: the operation changed something");
        let batch = a.take_batch();
        assert!(!batch.is_empty(), "{what}");
        for va in &lost {
            assert!(
                covered(&batch, *va),
                "{what}: page {va:#x} lost its entry and the batch (whole: {}, {:?}) does not name it",
                batch.is_whole(),
                batch.ranges()
            );
        }
        // the batch is not wider than needed when it is ranged: every page it names changed (a ranged flush is exact)
        if !batch.is_whole() {
            for va in pages_of(&batch) {
                assert!(
                    lost.contains(&va),
                    "{what}: the batch names {va:#x}, which did not change"
                );
            }
        }
        // the kind: a removal if any entry went, else a downgrade
        let removed = lost.iter().any(|va| !after.contains_key(va));
        assert_eq!(batch.kind() == Some(Change::Removal), removed, "{what}");
        let _ = (id0, n1);
        assert!(!a.batch_pending(), "taken");
    }
}

#[test]
fn freeing_tables_makes_the_batch_whole() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    let regs = fill(&mut mm, &mut vmos, &mut jobs, &mut a, job);
    let (b2, n2, _) = regs[2];
    a.unmap_begin(&mut vmos, b2, n2 * PAGE).unwrap();
    loop {
        let (done, _) = a.unmap_step(&mut mm, &mut vmos, &mut jobs, b2, b2 + n2 * PAGE, 64, 2048);
        if done {
            break;
        }
    }
    let b = a.take_batch();
    assert!(!b.is_whole() && b.pages() == n2);
    let freed = a.release_tables(&mut mm, &mut jobs, job, b2, n2);
    if freed > 0 {
        assert!(
            a.take_batch().is_whole(),
            "a table's frame is reusable at once"
        );
    }
    // the teardown's table slices too
    let mut mm_budget = 0;
    while !a.destroy_tables_chunk(&mut mm, 4) {
        mm_budget += 1;
        assert!(a.take_batch().is_whole());
        assert!(mm_budget < 10_000);
    }
}

/// T317: a pager's writeback begin takes write away from exactly the pages it puts in transit, one downgrade in the batch (TLB2, OD233).
#[test]
fn a_writeback_begin_notes_a_downgrade_of_exactly_the_dirty_pages() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    vmos.reserve_one().unwrap();
    let pv = vmos
        .create_pager_file_in(
            &mut jobs,
            job,
            (1, None),
            1,
            (16 * PAGE, 1),
            vmos.host_uids(1),
            0,
        )
        .unwrap();
    a.map_region(&mut vmos, BASE, 16, pv, 0, Perms::RW).unwrap();
    for p in 0..16 {
        let src = vmos.create(&mut jobs, 1).id;
        vmos.write(&mut mm, &mut jobs, src, 0, &[1; 4096]).unwrap();
        assert_eq!(vmos.supply(&mut mm, &mut jobs, pv.id, p, 1, src, 0), Ok(1));
        // pages 2..6 and 9 are stored to, the others only read (a store needs the server's grant, STR22)
        let access = if (2..6).contains(&p) || p == 9 {
            vmos.trap_grant(&mut jobs, pv.id, 1, (p, p + 1)).unwrap();
            Access::Write
        } else {
            Access::Read
        };
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + p * PAGE, access)
            .unwrap();
    }
    assert!(!a.batch_pending(), "faults are mappings, not changes");
    let before = snapshot(&a, &mm);
    assert_eq!(vmos.writeback_begin(pv.id, 0, 16), Ok(5));
    assert_eq!(a.write_protect_vmo_range(&mut mm, pv, 0, 16), 5);
    let after = snapshot(&a, &mm);
    let lost = lowered(&before, &after);
    assert_eq!(
        lost,
        vec![2, 3, 4, 5, 9]
            .into_iter()
            .map(|p| BASE + p * PAGE)
            .collect::<Vec<_>>(),
        "exactly the dirty pages lost write"
    );
    let batch = a.take_batch();
    assert_eq!(batch.kind(), Some(Change::Downgrade));
    assert_eq!(pages_of(&batch), lost.iter().copied().collect());
    // a second begin has nothing dirty to move, and so nothing to shoot down
    assert_eq!(vmos.writeback_begin(pv.id, 0, 16), Ok(0));
    assert_eq!(a.write_protect_vmo_range(&mut mm, pv, 0, 16), 0);
    assert!(!a.batch_pending());
}

/// T318: a 2 MiB leaf of a LARGE mapping is one entry, so it is one address in the batch (one `sfence.vma` of any of its addresses drops the leaf,
/// TLB2), and a protect that lowers it names it once.
#[test]
fn a_two_mib_leaf_is_one_range() {
    use kcore::aspace::{BLOCK_BYTES, BLOCK_PAGES};
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    let id = vmos
        .create_large_in(&mut mm, &mut jobs, 2 * BLOCK_PAGES, job, vmos.host_uids(1))
        .unwrap();
    let at = 0x10_0000_0000;
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    a.map_region(&mut vmos, at, 2 * BLOCK_PAGES, id, 0, user_rw)
        .unwrap();
    let geo = vmos.large_geo(id.id, at, 2 * BLOCK_PAGES, 0);
    a.reserve_tables_geo(&mut mm, &mut jobs, job, at, 2 * BLOCK_PAGES, geo)
        .unwrap();
    for b in 0..2 {
        a.handle_fault(
            &mut mm,
            &mut vmos,
            &mut jobs,
            at + b * BLOCK_BYTES,
            Access::Write,
        )
        .unwrap();
    }
    assert!(!a.batch_pending(), "faults are mappings, not changes");
    // a protect of both blocks to read-only: a downgrade of two leaves, two entries
    a.protect_range(
        &mut mm,
        &mut vmos,
        &mut jobs,
        at,
        2 * BLOCK_BYTES,
        Perms {
            write: false,
            ..user_rw
        },
    )
    .unwrap();
    let b = a.take_batch();
    assert_eq!(b.kind(), Some(Change::Downgrade));
    assert_eq!(
        b.ranges()
            .iter()
            .map(|r| (r.start, r.pages))
            .collect::<Vec<_>>(),
        vec![(at, 1), (at + BLOCK_BYTES, 1)],
        "each leaf is one entry"
    );
    // the unmap of the first block takes its one entry away
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, at, BLOCK_BYTES)
        .unwrap();
    let b = a.take_batch();
    assert_eq!(b.kind(), Some(Change::Removal));
    assert_eq!(
        b.ranges()
            .iter()
            .map(|r| (r.start, r.pages))
            .collect::<Vec<_>>(),
        vec![(at, 1)]
    );
    assert!(a.table().translate(&mm, at).is_none());
    assert!(a.table().translate(&mm, at + BLOCK_BYTES).is_some());
}

/// T321: aging clears the accessed flag of a mapped page, and clearing a flag is a downgrade (OD233): the batch names exactly the pages whose flag was
/// set, as a downgrade; a page whose flag was clear already changes nothing and notes nothing.
#[test]
fn aging_a_mapped_page_notes_a_downgrade_of_exactly_the_pages_that_were_accessed() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    vmos.reserve_one().unwrap();
    let pv = vmos
        .create_pager_file_in(
            &mut jobs,
            job,
            (1, None),
            1,
            (16 * PAGE, 1),
            vmos.host_uids(1),
            0,
        )
        .unwrap();
    a.map_region(&mut vmos, BASE, 16, pv, 0, Perms::RW).unwrap();
    for p in 0..16 {
        let src = vmos.create(&mut jobs, 1).id;
        vmos.write(&mut mm, &mut jobs, src, 0, &[1; 4096]).unwrap();
        assert_eq!(vmos.supply(&mut mm, &mut jobs, pv.id, p, 1, src, 0), Ok(1));
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + p * PAGE, Access::Read)
            .unwrap();
    }
    assert!(!a.batch_pending(), "faults are mappings, not changes");
    let all: u64 = (1 << 16) - 1;
    // the first pass clears the flag of every page (a fault maps with it set) and notes them all
    assert_eq!(a.age_vmo_pages(&mut mm, pv, 0, all), all);
    let batch = a.take_batch();
    assert_eq!(batch.kind(), Some(Change::Downgrade));
    assert_eq!(
        pages_of(&batch),
        (0..16).map(|p| BASE + p * PAGE).collect::<BTreeSet<_>>()
    );
    // the pages are still mapped and readable, with the flag clear
    for p in 0..16 {
        let t = a.table().translate(&mm, BASE + p * PAGE).unwrap();
        assert!(!t.accessed && t.perms.read, "page {p}");
    }
    // a second pass finds nothing to change: nothing is noted
    assert_eq!(a.age_vmo_pages(&mut mm, pv, 0, all), 0);
    assert!(!a.batch_pending());
    // a use sets the flag again (the Svade fault) for pages 3 and 11 only; the next pass names exactly those
    for p in [3u64, 11] {
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + p * PAGE, Access::Read)
            .unwrap();
    }
    assert!(!a.batch_pending());
    assert_eq!(a.age_vmo_pages(&mut mm, pv, 0, all), 1 << 3 | 1 << 11);
    let batch = a.take_batch();
    assert_eq!(batch.kind(), Some(Change::Downgrade));
    assert_eq!(
        pages_of(&batch),
        [3u64, 11]
            .iter()
            .map(|p| BASE + p * PAGE)
            .collect::<BTreeSet<_>>()
    );
}
