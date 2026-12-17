//! T207 PR 3b: `process_unmap` goes in steps (`unmap_begin`, `unmap_step` until done). Between steps the regions are *dying*: a fault on one is
//! `NoRegion`, a map over one is an overlap, a protect finds nothing there, a map-info skips it; the list of mappings (ML1) holds at every step;
//! and the whole is what the one-shot unmap does.
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, FaultError, Gone, RegionError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::mapwalk::MapperWalk;
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const BASE: u64 = 0x10_0000_0000;
const PAGE: u64 = 4096;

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

/// Two regions of 300 pages each, every page touched, with a one-page hole between.
fn fill(
    mm: &mut Mm<FakeMem>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    a: &mut AddressSpace,
    job: JobId,
) -> Vec<u64> {
    let mut ids = Vec::new();
    for i in 0..2u64 {
        let id = vmos.create_in(jobs, 300, job, vmos.host_uids(1)).unwrap();
        let at = BASE + i * 301 * PAGE;
        a.map_region(vmos, at, 300, id, 0, Perms::RW).unwrap();
        for p in 0..300 {
            a.handle_fault(mm, vmos, jobs, at + p * PAGE, Access::Write)
                .unwrap();
        }
        ids.push(id.id);
    }
    ids
}

#[test]
fn dying_regions_are_no_regions_to_faults_maps_and_protects_and_the_list_holds() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    let ids = fill(&mut mm, &mut vmos, &mut jobs, &mut a, job);
    assert_eq!(a.unmap_begin(&mut vmos, BASE, 300 * PAGE), Ok(1));
    // a fault in the dying region
    assert_eq!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 5 * PAGE, Access::Read),
        Err(FaultError::NoRegion)
    );
    // the other region still works
    a.handle_fault(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE + 301 * PAGE,
        Access::Read,
    )
    .unwrap();
    // a map over it is in the way
    let other = vmos
        .create_in(&mut jobs, 4, job, vmos.host_uids(1))
        .unwrap();
    assert_eq!(
        a.map_region(&mut vmos, BASE + 10 * PAGE, 4, other, 0, Perms::RW),
        Err(RegionError::Overlap)
    );
    // map-info skips it
    assert_eq!(a.region_at_or_after(BASE).unwrap().start, BASE + 301 * PAGE);
    let (mut steps, mut cleared_all) = (0, 0u64);
    loop {
        vmos.audit_maps(&[&a]).unwrap();
        let (done, cleared) = a.unmap_step(
            &mut mm,
            &mut vmos,
            &mut jobs,
            BASE,
            BASE + 300 * PAGE,
            64,
            2048,
        );
        cleared_all += cleared;
        steps += 1;
        assert!(cleared <= 64);
        if done {
            break;
        }
    }
    vmos.audit_maps(&[&a]).unwrap();
    assert_eq!(steps, 300usize.div_ceil(64));
    assert_eq!(cleared_all, 300);
    assert_eq!(a.region_count(), 1);
    // the freed range can be mapped again
    a.map_region(&mut vmos, BASE + 10 * PAGE, 4, other, 0, Perms::RW)
        .unwrap();
    for id in ids {
        vmos.release(&mut mm, &mut jobs, id).unwrap();
    }
    vmos.release(&mut mm, &mut jobs, other.id).unwrap();
}

#[test]
fn a_protect_over_a_dying_region_finds_it_unmapped_and_a_second_unmap_shares_the_work() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    let _ids = fill(&mut mm, &mut vmos, &mut jobs, &mut a, job);
    a.unmap_begin(&mut vmos, BASE + 100 * PAGE, 100 * PAGE)
        .unwrap();
    assert!(a
        .protect_range(&mut mm, &mut vmos, &mut jobs, BASE, 300 * PAGE, Perms::R)
        .is_err());
    // a second unmap that overlaps: it splits nothing more and marks the same regions
    a.unmap_begin(&mut vmos, BASE + 50 * PAGE, 200 * PAGE)
        .unwrap();
    vmos.audit_maps(&[&a]).unwrap();
    while !a
        .unmap_step(
            &mut mm,
            &mut vmos,
            &mut jobs,
            BASE + 50 * PAGE,
            BASE + 250 * PAGE,
            64,
            2048,
        )
        .0
    {
        vmos.audit_maps(&[&a]).unwrap();
    }
    // what is left: [0,50) and [250,300) of the first region, and the second whole
    assert_eq!(a.region_count(), 3);
    assert_eq!(
        a.handle_fault(
            &mut mm,
            &mut vmos,
            &mut jobs,
            BASE + 120 * PAGE,
            Access::Read
        ),
        Err(FaultError::NoRegion)
    );
}

#[test]
fn a_scan_budget_stops_a_walk_over_empty_tables_and_the_walk_goes_on() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    // one page touched in a 300-page region: the rest has no table
    let id = vmos
        .create_in(&mut jobs, 300, job, vmos.host_uids(1))
        .unwrap();
    a.map_region(&mut vmos, BASE, 300, id, 0, Perms::RW)
        .unwrap();
    a.handle_fault(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE + 299 * PAGE,
        Access::Write,
    )
    .unwrap();
    a.unmap_begin(&mut vmos, BASE, 300 * PAGE).unwrap();
    // a scan budget of one entry cannot reach the page: no mapping cleared, the region is not gone, and the call must not spin
    let (done, cleared) = a.unmap_step(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE,
        BASE + 300 * PAGE,
        64,
        1,
    );
    assert!(!done || cleared == 1);
    let mut n = 0;
    while !a
        .unmap_step(
            &mut mm,
            &mut vmos,
            &mut jobs,
            BASE,
            BASE + 300 * PAGE,
            64,
            3,
        )
        .0
    {
        n += 1;
        assert!(n < 1000);
    }
    assert_eq!(a.region_count(), 0);
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    assert_eq!(jobs.usage(job).unwrap().get(Resource::Pages), 0);
}

#[test]
fn the_stepped_unmap_equals_the_one_shot() {
    let mut out = Vec::new();
    for stepped in [false, true] {
        let (mut mm, mut vmos, mut jobs, mut a, job) = world();
        let ids = fill(&mut mm, &mut vmos, &mut jobs, &mut a, job);
        let (start, len) = (BASE + 17 * PAGE, 400 * PAGE);
        if stepped {
            a.unmap_begin(&mut vmos, start, len).unwrap();
            while !a
                .unmap_step(&mut mm, &mut vmos, &mut jobs, start, start + len, 7, 100)
                .0
            {}
        } else {
            a.unmap_range(&mut mm, &mut vmos, &mut jobs, start, len)
                .unwrap();
        }
        vmos.audit_maps(&[&a]).unwrap();
        for id in ids {
            vmos.release(&mut mm, &mut jobs, id).unwrap();
        }
        out.push((
            a.region_count(),
            mm.db.free_count(),
            jobs.usage(job).unwrap().get(Resource::Pages),
        ));
    }
    assert_eq!(out[0], out[1]);
}

#[test]
fn a_stepped_protect_gives_the_regions_their_permissions_at_once_and_the_entries_follow() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    let ids = fill(&mut mm, &mut vmos, &mut jobs, &mut a, job);
    let (start, len) = (BASE, 300 * PAGE);
    a.protect_begin(&mut mm, &mut vmos, &mut jobs, start, len, Perms::R)
        .unwrap();
    // the region says read-only now; the entries still allow a write until the steps get to them
    assert_eq!(a.region_perms_at(BASE + 200 * PAGE), Some(Perms::R));
    let t = a.table().translate(&mm, BASE + 200 * PAGE).unwrap();
    assert!(t.perms.write);
    let (mut cursor, mut downgraded, mut steps) = (start, false, 0);
    loop {
        let (done, st) = a.protect_step(
            &mut mm,
            &mut vmos,
            &mut jobs,
            &mut cursor,
            start + len,
            64,
            2048,
        );
        downgraded |= st.downgraded;
        steps += 1;
        vmos.audit_maps(&[&a]).unwrap();
        if done {
            break;
        }
    }
    assert!(downgraded);
    assert_eq!(steps, 300usize.div_ceil(64));
    for p in [0u64, 100, 299] {
        let t = a.table().translate(&mm, BASE + p * PAGE).unwrap();
        assert!(!t.perms.write, "page {p}");
    }
    for id in ids {
        vmos.release(&mut mm, &mut jobs, id).unwrap();
    }
}

#[test]
fn a_snapshot_write_protect_in_the_window_of_a_stepped_protect_reaches_the_entries_still_writable()
{
    // COW1: the region says read-only but the entries not yet reached still allow writes; the write-protect must go by the entries
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    let ids = fill(&mut mm, &mut vmos, &mut jobs, &mut a, job);
    a.protect_begin(&mut mm, &mut vmos, &mut jobs, BASE, 300 * PAGE, Perms::R)
        .unwrap();
    let changed = ids
        .iter()
        .map(|&id| a.write_protect_vmo(&mut mm, vmos.vr(id)))
        .sum::<u64>();
    assert!(
        changed > 0,
        "the writable entries under a read-only region were skipped"
    );
    let t = a.table().translate(&mm, BASE + 200 * PAGE).unwrap();
    assert!(!t.perms.write);
    for id in ids {
        vmos.release(&mut mm, &mut jobs, id).unwrap();
    }
}

#[test]
fn the_list_names_the_owners_and_finds_a_mapping_by_another_job() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    let other_job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_in(&mut jobs, 50, job, vmos.host_uids(1))
        .unwrap();
    a.set_owner_fresh(7);
    a.map_region(&mut vmos, BASE, 50, id, 0, Perms::RW).unwrap();
    let mut b = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    b.set_owner_fresh(9);
    b.map_region(&mut vmos, BASE, 10, id, 20, Perms::R).unwrap();
    // (the walk over pages 0 .. 50 visits both owners in order; over 0 .. 20 only owner 7, whose window meets it)
    let owners = |first, pages| {
        let mut w = MapperWalk::new(&vmos, id.id, first, pages);
        let mut v = Vec::new();
        while let Some(x) = w.next_visit(&vmos) {
            v.push(x.owner);
        }
        (w.bound(), v)
    };
    assert_eq!(owners(0, 50), (9, vec![7, 9]));
    assert_eq!(owners(0, 20), (9, vec![7]));
    assert_eq!(owners(25, 1), (9, vec![7, 9]));
    let jobs_of = |o: u64| match o {
        7 => Some(job),
        9 => Some(other_job),
        _ => None,
    };
    // owner 9 (another job) maps pages 20..30
    assert!(vmos.maps_other_job(id.id, 25, 1, job, &jobs_of));
    assert!(!vmos.maps_other_job(id.id, 0, 20, job, &jobs_of));
    assert!(!vmos.maps_other_job(id.id, 30, 20, job, &jobs_of));
    assert!(vmos.maps_other_job(id.id, 0, u64::MAX, job, &jobs_of));
    // a PRIVATE child's own mapping shows the source's pages through it
    let c = vmos
        .child_prepare(
            &mut jobs,
            id.id,
            5,
            10,
            job,
            kcore::aspace::ChildMode::Private,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(
        &mut jobs,
        c.id,
        id.id,
        5,
        10,
        kcore::aspace::ChildMode::Private,
    );
    let mut d = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    d.set_owner_fresh(11);
    d.map_region(&mut vmos, BASE, 10, c, 0, Perms::R).unwrap();
    let jobs_of2 = |o: u64| match o {
        7 | 9 => Some(job),
        11 => Some(other_job),
        _ => None,
    };
    assert!(
        vmos.maps_other_job(id.id, 7, 1, job, &jobs_of2),
        "page 7 of the source is page 2 of the child"
    );
    assert!(!vmos.maps_other_job(id.id, 16, 4, job, &jobs_of2));
    assert_eq!(MapperWalk::new(&vmos, id.id, 0, 50).bound(), 11);
}

/// T305 B (TLB2): a step gives no region's VMO reference back; it holds them in `Gone` for the caller, who shoots down first and only then
/// releases them, so a VMO whose last holder was the region keeps its frames until after the shootdown. A step stops, not done, when `Gone` is
/// full, and the next one goes on.
#[test]
fn a_step_holds_the_references_of_regions_that_went_until_the_caller_releases_them() {
    use kcore::aspace::{Gone, GONE_MAX};
    use kcore::vmofam::Single;
    let (mut mm, mut vmos, mut jobs, mut a, job) = world();
    let n = GONE_MAX as u64 + 4;
    for i in 0..n {
        let id = vmos
            .create_in(&mut jobs, 2, job, vmos.host_uids(1))
            .unwrap();
        let at = BASE + i * 3 * PAGE;
        a.map_region(&mut vmos, at, 2, id, 0, Perms::RW).unwrap();
        for p in 0..2 {
            a.handle_fault(&mut mm, &mut vmos, &mut jobs, at + p * PAGE, Access::Write)
                .unwrap();
        }
        // (the creator's reference goes: the region is the last holder)
        vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    }
    let (live, free) = (vmos.count(), mm.db.free_count());
    let end = BASE + n * 3 * PAGE;
    assert_eq!(a.unmap_begin(&mut vmos, BASE, n * 3 * PAGE), Ok(n));
    let mut gone = Gone::new();
    let (done, _) = a.unmap_step_in(
        &mut Single::new(&mut mm, &mut vmos, &mut jobs),
        BASE,
        end,
        u64::MAX,
        u64::MAX,
        &mut gone,
    );
    assert!(!done, "the step stops when Gone is full");
    assert!(gone.is_full());
    assert_eq!(vmos.count(), live, "no VMO went in the step");
    assert_eq!(
        mm.db.free_count(),
        free,
        "no VMO's frames were freed in the step"
    );
    let before = mm.db.free_count();
    gone.release(&mut Single::new(&mut mm, &mut vmos, &mut jobs));
    assert!(gone.is_empty());
    assert_eq!(vmos.count(), live - GONE_MAX, "the release let them go");
    assert!(
        mm.db.free_count() >= before + 2 * GONE_MAX,
        "and their frames with them"
    );
    let (done, _) = a.unmap_step_in(
        &mut Single::new(&mut mm, &mut vmos, &mut jobs),
        BASE,
        end,
        u64::MAX,
        u64::MAX,
        &mut gone,
    );
    assert!(done);
    gone.release(&mut Single::new(&mut mm, &mut vmos, &mut jobs));
    assert_eq!(vmos.count(), live - n as usize);
}

/// A step with translations to flush ends before it moves to another family: the family's lock, which the section holds through the shootdown, is
/// what keeps a merge or a copy walk's end from freeing one of its frames while a hart may still cache it (TLB2).
#[test]
fn a_step_with_translations_to_flush_stays_in_one_family() {
    use kcore::vmofam::{Families, MemAccess};
    let (mut mm, _, mut jobs, mut a, job) = world();
    let mut fams = Families::new();
    let mut acc = fams.access(&mut mm, &mut jobs);
    for i in 0..2u64 {
        let f = acc.fresh().unwrap();
        f.vmos.reserve_one().unwrap();
        let id = f
            .vmos
            .create_in(f.jobs, 4, job, f.vmos.host_uids(1))
            .unwrap();
        a.map_region(f.vmos, BASE + i * 8 * PAGE, 4, id, 0, Perms::RW)
            .unwrap();
        a.handle_fault(f.mm, f.vmos, f.jobs, BASE + i * 8 * PAGE, Access::Write)
            .unwrap();
    }
    a.unmap_begin_in(&mut acc, BASE, 16 * PAGE).unwrap();
    let mut gone = Gone::new();
    let step = a.unmap_step_in(&mut acc, BASE, BASE + 16 * PAGE, 64, u64::MAX, &mut gone);
    assert_eq!(
        step,
        (false, 1),
        "the first family's region, and no further"
    );
    gone.release(&mut acc);
    let step = a.unmap_step_in(&mut acc, BASE, BASE + 16 * PAGE, 64, u64::MAX, &mut gone);
    assert_eq!(step, (true, 1));
    gone.release(&mut acc);
}
