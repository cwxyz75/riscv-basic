//! T297 round 2 (OD201): a region record is kernel memory, charged to the job as kernel bytes (`kcore::job::REGION_RECORD_BYTES` each) and given back
//! when the region goes. Random maps, unmaps of whole regions and of ranges (which split and merge), against a job whose kernel-bytes limit is a few dozen
//! records: after every call the job's kernel bytes are exactly the records of the regions there are, a refusal (QUOTA) changes nothing, and at the end
//! everything is given back. A space that is not metered (the kernel's own) charges nothing.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{AddressSpace, RegionError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource, REGION_RECORD_BYTES};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const LO: u64 = 0x30_0000_0000;
const PAGES: u64 = 96;

fn used(jobs: &Jobs, job: JobId) -> u64 {
    jobs.usage(job).unwrap().get(Resource::KernelBytes)
}

#[test]
fn region_records_are_charged_exactly_and_a_refusal_changes_nothing() {
    let mut refused = 0u64;
    let (mut protect_refused, mut merged) = (0u64, 0u64);
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut mm = Mm {
            db: FrameDb::new(2000, 300),
            mem: FakeMem::default(),
        };
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        // a page limit of 4: the kernel-bytes limit is an eighth of it in bytes, 8 records
        let job = jobs
            .create(
                JobId::ROOT,
                Limits {
                    pages: 4,
                    ..Limits::UNLIMITED
                },
            )
            .unwrap();
        let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        a.set_meter(job);
        let v = vmos.create(&mut jobs, PAGES).id;
        let perms = |w: bool| Perms {
            read: true,
            write: w,
            exec: false,
            user: true,
        };
        for step in 0..300 {
            let before = (used(&jobs, job), a.region_count(), a.regions_paid());
            match rng.below(5) {
                0 | 1 => {
                    let first = rng.below(PAGES);
                    let n = 1 + rng.below(6).min(PAGES - first - 1);
                    let at = LO + first * 4096;
                    let r = a.reserve_regions(&mut jobs, 1).and_then(|()| {
                        let vr_2593 = vmos.vr(v);
                        // (the page offset is the page index, so that neighbours with the same permissions are contiguous and merge)
                        a.map_region(&mut vmos, at, n, vr_2593, first, perms(rng.below(2) == 0))
                            .inspect_err(|_| a.settle_regions(&mut jobs))
                    });
                    if r.is_ok() {
                        let regions = a.region_count();
                        // (what `process_map` does next: a mapping that touches one of the same VMO and permissions becomes part of it)
                        a.merge_near(&mut mm, &mut vmos, &mut jobs, at, at + n * 4096);
                        merged += u64::from(a.region_count() < regions);
                    }
                    match r {
                        Ok(()) => {}
                        Err(RegionError::Quota) => {
                            refused += 1;
                            assert_eq!(
                                (used(&jobs, job), a.region_count(), a.regions_paid()),
                                before,
                                "seed {seed} step {step}: a refusal changes nothing"
                            );
                        }
                        Err(_) => {
                            // (an overlap: the record that was reserved was given back)
                            assert_eq!((used(&jobs, job), a.region_count()), (before.0, before.1));
                        }
                    }
                }
                2 => {
                    let first = rng.below(PAGES);
                    let n = 1 + rng.below(8).min(PAGES - first - 1);
                    // (a range through the middle of regions splits them: the call reserves the records of the splits itself)
                    let r =
                        a.unmap_range(&mut mm, &mut vmos, &mut jobs, LO + first * 4096, n * 4096);
                    if let Err(RegionError::Quota) = r {
                        refused += 1;
                        assert_eq!(
                            (used(&jobs, job), a.region_count(), a.regions_paid()),
                            before,
                            "seed {seed} step {step}: a refused split changes nothing"
                        );
                    }
                }
                4 => {
                    // a protect: splits at the edges (records reserved first), and merges what now agrees
                    let first = rng.below(PAGES);
                    let n = 1 + rng.below(8).min(PAGES - first - 1);
                    let r = a.protect_begin(
                        &mut mm,
                        &mut vmos,
                        &mut jobs,
                        LO + first * 4096,
                        n * 4096,
                        perms(rng.below(2) == 0),
                    );
                    if matches!(r, Err(kcore::aspace::ProtectError::Quota)) {
                        protect_refused += 1;
                        assert_eq!(
                            (used(&jobs, job), a.region_count(), a.regions_paid()),
                            before,
                            "seed {seed} step {step}: a refused protect changes nothing"
                        );
                    }
                }
                _ => {
                    let start = LO + rng.below(PAGES) * 4096;
                    let _ = a.unmap_region(&mut mm, &mut vmos, &mut jobs, start);
                }
            }
            assert_eq!(
                used(&jobs, job),
                a.regions_paid() * REGION_RECORD_BYTES,
                "seed {seed} step {step}: the job's kernel bytes are the records paid"
            );
            assert_eq!(
                a.regions_paid(),
                a.region_count() as u64,
                "seed {seed} step {step}: a record is paid for each region, and for no other"
            );
        }
        let starts: Vec<u64> = (0..PAGES).map(|p| LO + p * 4096).collect();
        for s in starts {
            let _ = a.unmap_region(&mut mm, &mut vmos, &mut jobs, s);
        }
        assert_eq!(used(&jobs, job), 0, "seed {seed}: everything is given back");
        assert_eq!(a.regions_paid(), 0);
    }
    assert!(refused > 0, "the limit was reached");
    assert!(protect_refused > 0, "a protect was refused at the limit");
    assert!(merged > 0, "a mapping merged with its neighbour");
}

#[test]
fn an_unmetered_space_charges_nothing() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 100),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let v = vmos.create(&mut jobs, 1).id;
    let base = used(&jobs, JobId::ROOT); // (the VMO's own record)
    a.reserve_regions(&mut jobs, 5).unwrap();
    let vr_7297 = vmos.vr(v);
    a.map_region(&mut vmos, LO, 1, vr_7297, 0, Perms::RW.user())
        .unwrap();
    assert_eq!(used(&jobs, JobId::ROOT), base);
    assert_eq!(a.regions_paid(), 0);
}

/// T297 (X4): a dying space's page tables are freed in slices of at most the budget, so that no section is proportional to the tables a sparse mapping
/// built; after the last slice only the root is left, and `finish_destroy_user` frees it.
#[test]
fn a_dying_spaces_tables_go_in_bounded_slices() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 400),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let all = mm.db.free_count();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let v = vmos.create(&mut jobs, 1).id;
    // one page in each of 60 far-apart places, 1 GiB apart: tables for each walk (two a gigabyte beyond the first, and more as the walks diverge)
    for i in 0..60u64 {
        let at = LO + (i << 30);
        let vr_8286 = vmos.vr(v);
        a.map_region(&mut vmos, at, 1, vr_8286, 0, Perms::RW.user())
            .unwrap();
        a.reserve_tables(&mut mm, &mut jobs, JobId::ROOT, at, 1)
            .unwrap();
    }
    let built = a.table_pages();
    assert!(built >= 60, "{built} tables");
    assert_eq!(mm.db.free_count() as u64 + 1 + built, all as u64);
    while !a.destroy_user_chunk(&mut mm, &mut vmos, &mut jobs, 16) {}
    let mut steps = 0;
    loop {
        let before = mm.db.free_count();
        let done = a.destroy_tables_chunk(&mut mm, 7);
        let freed = mm.db.free_count() - before;
        assert!(freed <= 7, "a slice freed {freed} tables");
        steps += 1;
        if done {
            break;
        }
    }
    assert!(
        steps as u64 >= built / 7,
        "{steps} slices for {built} tables"
    );
    assert_eq!(
        mm.db.free_count() + 1,
        all,
        "only the root is left: every table came back"
    );
    a.finish_destroy_user(&mut mm);
    assert_eq!(mm.db.free_count(), all);
}

/// T297 round 2: the credit of a dying process's region records (`teardown_credits`) is what the space had paid when it left the process table, once:
/// tearing the space down region by region (`destroy_user_chunk`) gives nothing back by itself, so crediting `regions_paid()` afterwards leaves the job
/// with nothing charged and no record credited twice. This is the kcore half only: that the kernel's `teardown_credits` calls it for every dying process, and
/// with the space it took out of the process table, is caught by the frame ledger's audit in the QEMU suite (L3), not here.
#[test]
fn a_teardown_credits_the_records_the_space_had_paid_exactly_once() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 300),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let base = used(&jobs, job);
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    a.set_meter(job);
    let v = vmos.create(&mut jobs, 4).id;
    for i in 0..10u64 {
        a.reserve_regions(&mut jobs, 1).unwrap();
        // (alternating permissions: nothing merges, ten records)
        let w = i % 2 == 0;
        let vr_10592 = vmos.vr(v);
        a.map_region(
            &mut vmos,
            LO + i * 8192,
            1,
            vr_10592,
            0,
            Perms {
                read: true,
                write: w,
                exec: false,
                user: true,
            },
        )
        .unwrap();
    }
    let paid = a.regions_paid();
    assert_eq!(paid, 10);
    assert_eq!(used(&jobs, job) - base, 10 * REGION_RECORD_BYTES);
    // (what `teardown_take` captures under the AS hold, then the slices of the teardown)
    while !a.destroy_user_chunk(&mut mm, &mut vmos, &mut jobs, 3) {}
    assert_eq!(
        used(&jobs, job) - base,
        10 * REGION_RECORD_BYTES,
        "the teardown's own slices credit no record"
    );
    assert_eq!(a.regions_paid(), paid);
    jobs.credit(job, Resource::KernelBytes, paid * REGION_RECORD_BYTES);
    assert_eq!(used(&jobs, job), base, "credited once, nothing left");
}

/// T297: a fault in a metered space whose region has no tables built (a kernel bug: every mapping builds and charges its tables) is stopped in a debug
/// kernel, not served with a table nobody paid for.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "would build a page table nobody was charged for")]
fn a_fault_that_would_build_an_uncharged_table_stops_a_debug_kernel() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 300),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    a.set_meter(JobId::ROOT);
    let v = vmos.create(&mut jobs, 1).id;
    a.reserve_regions(&mut jobs, 1).unwrap();
    let vr_12185 = vmos.vr(v);
    a.map_region(&mut vmos, LO, 1, vr_12185, 0, Perms::RW.user())
        .unwrap();
    // (no `reserve_tables`: the mapping is as a buggy caller leaves it)
    let _ = a.handle_fault(
        &mut mm,
        &mut vmos,
        &mut jobs,
        LO,
        kcore::aspace::Access::Read,
    );
}
