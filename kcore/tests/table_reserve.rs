//! The page tables of a region are built and charged when it is mapped, exactly, and given back when it goes (T297, OD192).
//!
//! The model is a set of mapped pages. The tables there must be are, by formula, one per distinct prefix of a mapped page at each level below the
//! root (the same formula as `aspace_model.rs` uses for frames). After every step: the aspace's count is that formula, the tables the walk finds are
//! one more (the root), the job is charged for exactly that many in kernel bytes (a page each) and none in pages, the machine's kernel frames are
//! exactly those (T254: `Jobs::charge_frames`), and a touch of any mapped page builds nothing.
mod common;
use common::{FakeMem, Rng, TestFmt48, SEEDS, STEPS};
use kcore::aspace::{Access, AddressSpace, RegionError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, PageTableFormat, Perms, Sv39};
use kcore::Mm;
use std::collections::BTreeSet;

const BASE: u64 = 0xffff_ffd0_0000_0000;

fn mm(frames: usize) -> Mm<FakeMem> {
    Mm {
        db: FrameDb::new(300, frames),
        mem: FakeMem::default(),
    }
}

/// How many tables below the root the pages need.
fn tables_for<F: PageTableFormat>(pages: &BTreeSet<u64>) -> u64 {
    let mut n = 0;
    for j in 1..F::LEVELS {
        let mask = (1u64 << (9 * (F::LEVELS - j))) - 1;
        let prefixes: BTreeSet<u64> = pages.iter().map(|va| (va >> (12 + 9 * j)) & mask).collect();
        n += prefixes.len() as u64;
    }
    n
}

fn random_model<F: PageTableFormat>() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut mm = mm(6000);
        let baseline = mm.db.free_count();
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut a = AddressSpace::new(PageTable::<F>::create(&mut mm).unwrap());
        let mut pages: BTreeSet<u64> = BTreeSet::new();
        let mut regions: Vec<(u64, u64)> = Vec::new();
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            match rng.below(6) {
                0..=1 => {
                    let start = BASE
                        + rng.below(6) * (1 << 30)
                        + rng.below(6) * (1 << 21)
                        + rng.below(512) * 4096;
                    let big = rng.chance(20);
                    let n = 1 + rng.below(if big { 700 } else { 12 });
                    if (0..n).any(|p| pages.contains(&(start + p * 4096))) {
                        continue;
                    }
                    let before = (a.table_pages(), mm.db.free_count());
                    let want = {
                        let mut all = pages.clone();
                        all.extend((0..n).map(|p| start + p * 4096));
                        tables_for::<F>(&all) - a.table_pages()
                    };
                    a.reserve_tables(&mut mm, &mut jobs, job, start, n).unwrap();
                    assert_eq!(
                        a.table_pages() - before.0,
                        want,
                        "{ctx}: built what was missing"
                    );
                    assert_eq!(
                        before.1 - mm.db.free_count(),
                        want as usize,
                        "{ctx}: and no more frames"
                    );
                    let vmo = vmos.create(&mut jobs, n).id;
                    let vr_3530 = vmos.vr(vmo);
                    a.map_region(&mut vmos, start, n, vr_3530, 0, Perms::RW)
                        .unwrap();
                    vmos.release(&mut mm, &mut jobs, vmo).unwrap();
                    pages.extend((0..n).map(|p| start + p * 4096));
                    regions.push((start, n));
                }
                2..=3 if !pages.is_empty() => {
                    // a touch of a mapped page builds no table
                    let va = *pages
                        .iter()
                        .nth(rng.below(pages.len() as u64) as usize)
                        .unwrap();
                    let walked = a.table().table_frames(&mm.mem, false);
                    a.handle_fault(&mut mm, &mut vmos, &mut jobs, va, Access::Write)
                        .unwrap_or_else(|e| panic!("{ctx}: a touch of a mapped page: {e:?}"));
                    assert_eq!(
                        a.table().table_frames(&mm.mem, false),
                        walked,
                        "{ctx}: a touch built a table"
                    );
                }
                4 if !regions.is_empty() => {
                    // a whole region goes
                    let (start, n) = regions.swap_remove(rng.below(regions.len() as u64) as usize);
                    a.unmap_region(&mut mm, &mut vmos, &mut jobs, start)
                        .unwrap();
                    a.release_tables(&mut mm, &mut jobs, job, start, n);
                    for p in 0..n {
                        pages.remove(&(start + p * 4096));
                    }
                }
                5 if !regions.is_empty() => {
                    // a range of one goes (the region splits: the tables of what stays stay)
                    let i = rng.below(regions.len() as u64) as usize;
                    let (start, n) = regions[i];
                    let from = rng.below(n);
                    let len = 1 + rng.below(n - from);
                    let at = start + from * 4096;
                    if a.unmap_range(&mut mm, &mut vmos, &mut jobs, at, len * 4096)
                        .is_err()
                    {
                        continue; // (a split with no room: nothing changed)
                    }
                    a.release_tables(&mut mm, &mut jobs, job, at, len);
                    for p in 0..len {
                        pages.remove(&(at + p * 4096));
                    }
                    regions.swap_remove(i);
                    if from > 0 {
                        regions.push((start, from));
                    }
                    if from + len < n {
                        regions.push((at + len * 4096, n - from - len));
                    }
                }
                _ => {}
            }
            let tables = tables_for::<F>(&pages);
            assert_eq!(
                a.table_pages(),
                tables,
                "{ctx}: the aspace counts the tables the pages need"
            );
            assert_eq!(
                a.table().table_frames(&mm.mem, false),
                1 + tables,
                "{ctx}: and the walk finds exactly those and the root"
            );
            let walked = a.table().table_frames(&mm.mem, false) - 1;
            assert_eq!(
                jobs.usage(job).unwrap().get(Resource::KernelBytes),
                walked * 4096,
                "{ctx}: the job is charged exactly for them, in kernel bytes"
            );
            assert_eq!(
                jobs.usage(job).unwrap().get(Resource::Pages),
                0,
                "{ctx}: and not in pages"
            );
            assert_eq!(
                jobs.kernel_frames(),
                walked,
                "{ctx}: the machine counts them as kernel frames"
            );
        }
        for (start, n) in regions {
            a.unmap_region(&mut mm, &mut vmos, &mut jobs, start)
                .unwrap();
            a.release_tables(&mut mm, &mut jobs, job, start, n);
        }
        assert_eq!(a.table_pages(), 0, "seed {seed}");
        assert_eq!(
            (
                jobs.usage(job).unwrap().get(Resource::KernelBytes),
                jobs.kernel_frames()
            ),
            (0, 0),
            "seed {seed}: all credited"
        );
        assert_eq!(
            a.table().table_frames(&mm.mem, false),
            1,
            "seed {seed}: only the root is left"
        );
        a.destroy(&mut mm, &mut vmos, &mut jobs);
        vmos.drain_all(&mut mm, &mut jobs);
        assert_eq!(
            mm.db.free_count(),
            baseline,
            "seed {seed}: back to baseline"
        );
    }
}

#[test]
fn tables_are_built_and_charged_exactly_and_a_touch_builds_none_sv39() {
    random_model::<Sv39>();
}

#[test]
fn tables_are_built_and_charged_exactly_and_a_touch_builds_none_testfmt48() {
    random_model::<TestFmt48>();
}

/// A refused reservation changes nothing: QUOTA at the job's kernel-bytes limit (T254: tables are kernel bytes, whatever the page limit),
/// TooMany (NO_MEMORY) at the machine's commit limit or with no frame.
#[test]
fn a_refused_reservation_changes_nothing() {
    let mut mm = mm(400);
    let mut jobs = Jobs::new();
    // room for one table (a page at BASE needs two below the root), and no limit on pages
    let tight = jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: 4096,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let mut a = AddressSpace::new(PageTable::<Sv39>::create(&mut mm).unwrap());
    let mut c = AddressSpace::new(PageTable::<Sv39>::create(&mut mm).unwrap());
    let free = mm.db.free_count();
    assert_eq!(
        a.reserve_tables(&mut mm, &mut jobs, tight, BASE, 4),
        Err(RegionError::Quota)
    );
    assert_eq!((a.table_pages(), mm.db.free_count()), (0, free));
    assert_eq!(
        (
            jobs.usage(tight).unwrap().get(Resource::KernelBytes),
            jobs.kernel_frames()
        ),
        (0, 0)
    );
    // the reverse: no room for a page, room in kernel bytes: the tables are built
    let no_pages = jobs
        .create(
            JobId::ROOT,
            Limits {
                pages: 0,
                kernel_bytes: 8192,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    c.reserve_tables(&mut mm, &mut jobs, no_pages, BASE, 4)
        .unwrap();
    assert_eq!(
        (
            c.table_pages(),
            jobs.usage(no_pages).unwrap().get(Resource::KernelBytes),
            jobs.kernel_frames()
        ),
        (2, 8192, 2)
    );
    c.release_tables(&mut mm, &mut jobs, no_pages, BASE, 4);
    assert_eq!(
        (
            jobs.usage(no_pages).unwrap().get(Resource::KernelBytes),
            jobs.kernel_frames()
        ),
        (0, 0)
    );

    // the machine's commit limit
    let open = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let used = jobs.committed();
    jobs.set_commit_limit(used + 1);
    assert_eq!(
        a.reserve_tables(&mut mm, &mut jobs, open, BASE, 4),
        Err(RegionError::TooMany)
    );
    assert_eq!((a.table_pages(), mm.db.free_count()), (0, free));
    assert_eq!(jobs.committed(), used);
    jobs.set_commit_limit(u64::MAX);

    // no frame to build with: the charge is given back
    let mut starved = common_starved();
    let mut b = AddressSpace::new(PageTable::<Sv39>::create(&mut starved).unwrap());
    let before = starved.db.free_count();
    assert_eq!(
        b.reserve_tables(&mut starved, &mut jobs, open, BASE, 4),
        Err(RegionError::TooMany)
    );
    assert_eq!((b.table_pages(), starved.db.free_count()), (0, before));
    assert_eq!(
        jobs.committed(),
        used,
        "the charge of the failed build is credited"
    );
}

/// A memory with the root and one more frame: a reservation that needs two tables cannot be built, and nothing is half built.
fn common_starved() -> Mm<FakeMem> {
    let mut m = mm(3);
    // (the root takes one; leave one free)
    let keep = m.db.alloc().unwrap();
    let _ = keep;
    m
}
