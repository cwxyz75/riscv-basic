//! Address spaces, VMOs and the fault path against a reference model.
//!
//! The model knows only: which regions exist (start, pages, vmo, offset, perms),
//! which VMO pages have been touched, and the rule "a fault inside a region whose
//! permissions allow the access succeeds and maps that page; anything else is
//! refused". Frame accounting is checked independently by formula:
//! frames in use = table frames (the tables of every page of every region, built when the region is mapped, T297) + committed VMO pages + mapped pages that outlive
//! their VMO (the mapping holds its own reference).
mod common;
use common::{FakeMem, Rng, TestFmt48, SEEDS, STEPS};
use kcore::aspace::{Access, AddressSpace, FaultError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::JobId;
use kcore::pagetable::{PageTable, PageTableFormat, Perms, Sv39};
use kcore::Mm;
use std::collections::{BTreeMap, BTreeSet};

const REGION_SLOTS: u64 = 6; // regions live at fixed slots so they never overlap by accident
const SLOT_PAGES: u64 = 8;
const BASE: u64 = 0xffff_ffd0_0000_0000; // upper half, an empty top-level slot

fn slot_va(slot: u64) -> u64 {
    // Each slot in its own 2 MiB area: distinct level-0 tables, same level-1 table.
    BASE + slot * (1 << 21)
}

struct ModelRegion {
    pages: u64,
    vmo: u64,
    vmo_page: u64,
    perms: Perms,
}

fn allows(p: Perms, a: Access) -> bool {
    match a {
        Access::Read => p.read,
        Access::Write => p.write,
        Access::Exec => p.exec,
    }
}

#[test]
fn random_faults_regions_and_teardown_agree_with_the_model_sv39() {
    random_model::<Sv39>();
}

#[test]
fn random_faults_regions_and_teardown_agree_with_the_model_testfmt48() {
    random_model::<TestFmt48>();
}

/// Drop from the model the VMOs nothing holds any more (no creator, no region), and check the store agrees.
fn free_unheld(
    model_vmos: &mut BTreeMap<u64, u64>,
    creator: &BTreeSet<u64>,
    regions: &BTreeMap<u64, ModelRegion>,
    committed: &mut BTreeSet<(u64, u64)>,
    vmos: &Vmos,
    ctx: &str,
) {
    let gone: Vec<u64> = model_vmos
        .keys()
        .copied()
        .filter(|id| !creator.contains(id) && !regions.values().any(|r| r.vmo == *id))
        .collect();
    for id in gone {
        model_vmos.remove(&id);
        committed.retain(|&(v, _)| v != id);
        assert!(!vmos.exists(id), "{ctx}: a VMO nothing holds was kept");
    }
    for &id in model_vmos.keys() {
        assert!(vmos.exists(id), "{ctx}: a held VMO was freed");
    }
}

fn random_model<F: PageTableFormat>() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut mm = Mm {
            db: FrameDb::new(2000, 300),
            mem: FakeMem::default(),
        };
        let baseline = mm.db.free_count();
        let mut vmos = Vmos::new();
        let mut jobs = kcore::job::Jobs::new();
        // (the tables' job: they are its only charge, so its usage is theirs)
        let tjob = jobs
            .create(JobId::ROOT, kcore::job::Limits::UNLIMITED)
            .unwrap();
        let mut aspace = AddressSpace::new(PageTable::<F>::create(&mut mm).unwrap());
        let mut model_regions: BTreeMap<u64, ModelRegion> = BTreeMap::new(); // by slot
        let mut model_vmos: BTreeMap<u64, u64> = BTreeMap::new(); // vmo id -> pages (the VMOs in the store: held by their creator or a region)
        let mut creator: BTreeSet<u64> = BTreeSet::new(); // the VMOs whose creator has not let go
        let mut committed: BTreeSet<(u64, u64)> = BTreeSet::new(); // (vmo, page)
        let mut mapped: BTreeMap<u64, (u64, u64)> = BTreeMap::new(); // va -> (vmo, page) as faulted in

        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            match rng.below(8) {
                0 => {
                    let pages = 1 + rng.below(SLOT_PAGES * 2);
                    let id = vmos.create(&mut jobs, pages).id;
                    model_vmos.insert(id, pages);
                    creator.insert(id);
                }
                1 => {
                    // map a region in a free slot
                    let slot = rng.below(REGION_SLOTS);
                    let Some((&vmo, &vpages)) = model_vmos
                        .iter()
                        .nth(rng.below(model_vmos.len().max(1) as u64) as usize)
                    else {
                        continue;
                    };
                    let pages = 1 + rng.below(SLOT_PAGES);
                    let vmo_page = rng.below(vpages);
                    let perms =
                        [Perms::R, Perms::RW, Perms::RX, Perms::RW.user()][rng.below(4) as usize];
                    let fits = vmo_page + pages <= vpages;
                    // (T297: a region's tables are built when it is mapped, and given back when a failed map is undone or the region goes)
                    let slot_taken = model_regions.contains_key(&slot);
                    if !slot_taken {
                        aspace
                            .reserve_tables(&mut mm, &mut jobs, tjob, slot_va(slot), pages)
                            .unwrap();
                    }
                    let vr_5258 = vmos.vr(vmo);
                    let result = aspace.map_region(
                        &mut vmos,
                        slot_va(slot),
                        pages,
                        vr_5258,
                        vmo_page,
                        perms,
                    );
                    if model_regions.contains_key(&slot) || !fits {
                        assert!(result.is_err(), "{ctx}: bad map_region accepted");
                        if !slot_taken {
                            aspace.release_tables(&mut mm, &mut jobs, tjob, slot_va(slot), pages);
                        }
                    } else {
                        assert_eq!(result, Ok(()), "{ctx}");
                        let holders = u32::from(creator.contains(&vmo))
                            + 1
                            + model_regions.values().filter(|r| r.vmo == vmo).count() as u32;
                        assert_eq!(vmos.refs(vmo), Some(holders), "{ctx}: refs");
                        model_regions.insert(
                            slot,
                            ModelRegion {
                                pages,
                                vmo,
                                vmo_page,
                                perms,
                            },
                        );
                    }
                }
                2..=4 => {
                    // a fault, mostly inside regions, sometimes just outside
                    let slot = rng.below(REGION_SLOTS);
                    let page = rng.below(SLOT_PAGES + 2);
                    let va = slot_va(slot) + page * 4096 + rng.below(4096);
                    let access = [Access::Read, Access::Write, Access::Exec][rng.below(3) as usize];
                    let result = aspace.handle_fault(&mut mm, &mut vmos, &mut jobs, va, access);
                    let region = model_regions.get(&slot).filter(|r| page < r.pages);
                    match region {
                        None => assert_eq!(
                            result,
                            Err(FaultError::NoRegion),
                            "{ctx}: fault outside any region"
                        ),
                        Some(r) if !allows(r.perms, access) => {
                            assert_eq!(result, Err(FaultError::Denied), "{ctx}: access not allowed")
                        }
                        Some(r) if mapped.contains_key(&(slot_va(slot) + page * 4096)) => {
                            assert_eq!(result, Ok(()), "{ctx}: a fault on an already mapped page is spurious, not an error");
                            let _ = r;
                        }
                        Some(r) => {
                            if result == Err(FaultError::NoMemory) {
                                // Legitimate under pressure; nothing may have changed (checked below).
                            } else {
                                assert_eq!(result, Ok(()), "{ctx}");
                                let vp = r.vmo_page + page;
                                committed.insert((r.vmo, vp));
                                mapped.insert(slot_va(slot) + page * 4096, (r.vmo, vp));
                                // fault-around (MM1): the committed pages around it in its 64 KiB window and region are mapped
                                // too, and the others are not (a fault never commits a page for a neighbour)
                                let fva = slot_va(slot) + page * 4096;
                                let win = fva & !0xffff;
                                for q in 0..16u64 {
                                    let qva = win + q * 4096;
                                    let in_region = qva >= slot_va(slot)
                                        && qva < slot_va(slot) + r.pages * 4096;
                                    if !in_region || qva == fva {
                                        continue;
                                    }
                                    let qv = r.vmo_page + (qva - slot_va(slot)) / 4096;
                                    let was = mapped.contains_key(&qva);
                                    let now = aspace.table().translate(&mm, qva).is_some();
                                    if !was && now {
                                        assert!(
                                            committed.contains(&(r.vmo, qv)),
                                            "{ctx}: fault-around mapped a page the VMO had not committed"
                                        );
                                        mapped.insert(qva, (r.vmo, qv));
                                    }
                                    if !was && !now {
                                        assert!(
                                            !committed.contains(&(r.vmo, qv)) || vmos.frame(r.vmo, qv).is_none(),
                                            "{ctx}: a committed neighbour in the window was not mapped"
                                        );
                                    }
                                }
                                let t = aspace
                                    .table()
                                    .translate(&mm, va)
                                    .expect("mapped after fault");
                                assert_eq!(
                                    t.perms, r.perms,
                                    "{ctx}: page permissions are the region's"
                                );
                            }
                        }
                    }
                }
                5 => {
                    // unmap a region
                    let slot = rng.below(REGION_SLOTS);
                    let result = aspace.unmap_region(&mut mm, &mut vmos, &mut jobs, slot_va(slot));
                    match model_regions.remove(&slot) {
                        Some(r) => {
                            assert_eq!(result, Ok(()), "{ctx}");
                            aspace.release_tables(&mut mm, &mut jobs, tjob, slot_va(slot), r.pages);
                            for p in 0..r.pages {
                                let va = slot_va(slot) + p * 4096;
                                mapped.remove(&va);
                                assert!(
                                    aspace.table().translate(&mm, va).is_none(),
                                    "{ctx}: still mapped"
                                );
                            }
                        }
                        None => assert!(result.is_err(), "{ctx}: unmapping nothing succeeded"),
                    }
                    // (the region's reference on its VMO went: the VMO is freed if nothing else holds it)
                    free_unheld(
                        &mut model_vmos,
                        &creator,
                        &model_regions,
                        &mut committed,
                        &vmos,
                        &ctx,
                    );
                }
                6 => {
                    // the creator lets go of a VMO: it lives on while a region maps it
                    let Some(&id) = creator
                        .iter()
                        .nth(rng.below(creator.len().max(1) as u64) as usize)
                    else {
                        continue;
                    };
                    vmos.release(&mut mm, &mut jobs, id).unwrap();
                    creator.remove(&id);
                    free_unheld(
                        &mut model_vmos,
                        &creator,
                        &model_regions,
                        &mut committed,
                        &vmos,
                        &ctx,
                    );
                }
                _ => {}
            }
            // Independent frame accounting by formula.
            let mut below_root = 0;
            for j in 1..F::LEVELS {
                let mask = (1u64 << (9 * (F::LEVELS - j))) - 1;
                // (the tables of every page of every region: they are built when the region is, whether a page is touched or not)
                let prefixes: BTreeSet<u64> = model_regions
                    .iter()
                    .flat_map(|(&slot, r)| (0..r.pages).map(move |p| slot_va(slot) + p * 4096))
                    .map(|va| (va >> (12 + 9 * j)) & mask)
                    .collect();
                below_root += prefixes.len();
            }
            let tables = 1 + below_root;
            assert_eq!(
                aspace.table_pages() as usize,
                below_root,
                "{ctx}: the tables charged are the tables built"
            );
            // (T254: in kernel bytes, a page each, as kernel frames of the machine, and the walk finds them)
            let walked = aspace.table().table_frames(&mm.mem, false) - 1;
            let usage = jobs.usage(tjob).unwrap();
            assert_eq!(
                (
                    walked,
                    usage.get(kcore::job::Resource::KernelBytes),
                    usage.get(kcore::job::Resource::Pages),
                    jobs.kernel_frames()
                ),
                (
                    below_root as u64,
                    below_root as u64 * 4096,
                    0,
                    below_root as u64
                ),
                "{ctx}: the tables are charged in kernel bytes and are the machine's kernel frames"
            );
            // Frames referenced by both a VMO and a mapping count once, so count distinct frames.
            let mut data_frames = BTreeSet::new();
            for &(v, p) in &committed {
                data_frames.insert(vmos.frame(v, p).expect("committed page has a frame"));
            }
            assert_eq!(
                baseline - mm.db.free_count(),
                tables + data_frames.len(),
                "{ctx}: frames in use (tables {tables}, data {})",
                data_frames.len()
            );
            mm.db.audit().unwrap();
        }
        // Tear everything down: back to baseline.
        for slot in 0..REGION_SLOTS {
            let _ = aspace.unmap_region(&mut mm, &mut vmos, &mut jobs, slot_va(slot));
        }
        for id in creator.iter().copied().collect::<Vec<_>>() {
            vmos.release(&mut mm, &mut jobs, id).unwrap();
        }
        assert_eq!(vmos.count(), 0, "seed {seed}: a VMO is left");
        aspace.destroy(&mut mm, &mut vmos, &mut jobs);
        assert_eq!(
            mm.db.free_count(),
            baseline,
            "seed {seed}: not back to baseline"
        );
    }
}

#[test]
fn a_lazy_page_is_zero_and_faults_in_exactly_once() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let mut aspace = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let id = vmos.create(&mut jobs, 4).id;
    let vr_16075 = vmos.vr(id);
    aspace
        .map_region(&mut vmos, BASE, 4, vr_16075, 0, Perms::RW)
        .unwrap();
    let before = mm.db.free_count();
    assert_eq!(
        aspace.table().translate(&mm, BASE),
        None,
        "nothing is mapped until touched"
    );
    aspace
        .handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 8, Access::Read)
        .unwrap();
    let t = aspace.table().translate(&mm, BASE).unwrap();
    for word in 0..512 {
        assert_eq!(
            kcore::pagetable::PhysMem::read_u64(&mm.mem, (t.pfn << 12) + word * 8),
            0,
            "lazy pages are zeroed"
        );
    }
    let after_first = mm.db.free_count();
    assert!(after_first < before, "the fault allocated");
    aspace
        .handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 16, Access::Write)
        .unwrap();
    assert_eq!(
        mm.db.free_count(),
        after_first,
        "a second fault on a mapped page allocates nothing"
    );
}

#[test]
fn a_mapping_keeps_its_vmo_and_frames_alive_after_the_creator_goes() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let baseline = mm.db.free_count();
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let mut aspace = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let id = vmos.create(&mut jobs, 1).id;
    assert_eq!(vmos.refs(id), Some(1), "the creator's reference");
    let vr_17512 = vmos.vr(id);
    aspace
        .map_region(&mut vmos, BASE, 1, vr_17512, 0, Perms::R)
        .unwrap();
    assert_eq!(vmos.refs(id), Some(2), "and the region's");
    aspace
        .handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Read)
        .unwrap();
    let pfn = aspace.table().translate(&mm, BASE).unwrap().pfn;
    assert_eq!(
        mm.db.refs(pfn),
        Some(2),
        "one reference for the VMO, one for the mapping"
    );
    vmos.release(&mut mm, &mut jobs, id).unwrap();
    assert!(vmos.exists(id), "the region still holds the VMO");
    assert_eq!(mm.db.refs(pfn), Some(2), "and the VMO its page");
    // a page nobody has touched yet can still be faulted in: the VMO is there
    aspace
        .unmap_region(&mut mm, &mut vmos, &mut jobs, BASE)
        .unwrap();
    assert!(!vmos.exists(id), "the last holder went: the VMO is freed");
    assert_eq!(mm.db.refs(pfn), None, "and so is its frame");
    aspace.destroy(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(mm.db.free_count(), baseline);
}

#[test]
fn a_vmo_closed_before_a_region_of_it_faults_still_serves_the_fault() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let baseline = mm.db.free_count();
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let mut aspace = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let id = vmos.create(&mut jobs, 2).id;
    let vr_18948 = vmos.vr(id);
    aspace
        .map_region(&mut vmos, BASE, 2, vr_18948, 0, Perms::RW)
        .unwrap();
    vmos.release(&mut mm, &mut jobs, id).unwrap(); // the handle is closed with nothing faulted in yet
    aspace
        .handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 4096, Access::Write)
        .unwrap();
    aspace.destroy(&mut mm, &mut vmos, &mut jobs);
    assert!(!vmos.exists(id));
    assert_eq!(mm.db.free_count(), baseline);
}

fn setup(frames: usize) -> (Mm<FakeMem>, Vmos, AddressSpace) {
    let mut mm = Mm {
        db: FrameDb::new(2000, frames),
        mem: FakeMem::default(),
    };
    let vmos = Vmos::new();
    let aspace = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    (mm, vmos, aspace)
}

#[test]
fn region_arguments_are_checked_with_specific_errors() {
    use kcore::aspace::RegionError;
    let (mut mm, mut vmos, mut a) = setup(40);
    let mut jobs = kcore::job::Jobs::new();
    let id = vmos.create(&mut jobs, 8).id;
    let rid = vmos.vr(id);
    let mut r = |a: &mut AddressSpace, start, pages, vmo, off, p| {
        a.map_region(&mut vmos, start, pages, vmo, off, p)
    };
    assert_eq!(
        r(&mut a, BASE + 1, 1, rid, 0, Perms::R),
        Err(RegionError::Misaligned)
    );
    assert_eq!(
        r(&mut a, 0x0000_0040_0000_0000, 1, rid, 0, Perms::R),
        Err(RegionError::NonCanonical)
    );
    assert_eq!(
        r(&mut a, BASE, 0, rid, 0, Perms::R),
        Err(RegionError::BadRange)
    );
    assert_eq!(
        r(&mut a, BASE, 1 << 40, rid, 0, Perms::R),
        Err(RegionError::BadRange)
    );
    assert_eq!(
        r(&mut a, u64::MAX - 4095, 2, rid, 0, Perms::R),
        Err(RegionError::BadRange),
        "wraps"
    );
    assert_eq!(
        r(&mut a, 0x3f_ffff_f000, 2, rid, 0, Perms::R),
        Err(RegionError::BadRange),
        "crosses the Sv39 hole"
    );
    let rwx = Perms {
        read: true,
        write: true,
        exec: true,
        user: false,
    };
    assert!(matches!(
        r(&mut a, BASE, 1, rid, 0, rwx),
        Err(RegionError::BadPerms(_))
    ));
    assert_eq!(
        r(
            &mut a,
            BASE,
            1,
            kcore::aspace::VmoRef { id: 999, uid: 999 },
            0,
            Perms::R
        ),
        Err(RegionError::NoSuchVmo)
    );
    assert_eq!(
        r(&mut a, BASE, 9, rid, 0, Perms::R),
        Err(RegionError::OutsideVmo)
    );
    assert_eq!(
        r(&mut a, BASE, 2, rid, 7, Perms::R),
        Err(RegionError::OutsideVmo)
    );
    assert_eq!(
        r(&mut a, BASE, 2, rid, u64::MAX, Perms::R),
        Err(RegionError::OutsideVmo),
        "offset overflow"
    );
    // Overlap in every direction.
    assert_eq!(r(&mut a, BASE + 4 * 4096, 4, rid, 0, Perms::R), Ok(()));
    assert_eq!(
        r(&mut a, BASE + 6 * 4096, 4, rid, 0, Perms::R),
        Err(RegionError::Overlap),
        "starts inside"
    );
    assert_eq!(
        r(&mut a, BASE + 2 * 4096, 3, rid, 0, Perms::R),
        Err(RegionError::Overlap),
        "ends inside"
    );
    assert_eq!(
        r(&mut a, BASE + 3 * 4096, 7, rid, 0, Perms::R),
        Err(RegionError::Overlap),
        "swallows it"
    );
    assert_eq!(
        r(&mut a, BASE + 5 * 4096, 1, rid, 0, Perms::R),
        Err(RegionError::Overlap),
        "inside it"
    );
    assert_eq!(
        r(&mut a, BASE, 4, rid, 0, Perms::R),
        Ok(()),
        "touching is not overlapping"
    );
    assert_eq!(r(&mut a, BASE + 8 * 4096, 1, rid, 0, Perms::R), Ok(()));
    a.destroy(&mut mm, &mut vmos, &mut jobs);
}

#[test]
fn a_fault_the_translation_cannot_satisfy_but_the_region_allows_maps_the_page_afresh() {
    // (a chunked protect changes the region's permissions first and the translations a step at a time: a fault in between must neither be
    // refused nor retried forever; it replaces the stale translation with one the region allows)
    let (mut mm, mut vmos, mut a) = setup(40);
    let mut jobs = kcore::job::Jobs::new();
    let id = vmos.create(&mut jobs, 2).id;
    let rx = Perms {
        exec: true,
        ..Perms::R
    };
    let vr_23005 = vmos.vr(id);
    a.map_region(&mut vmos, BASE, 2, vr_23005, 0, rx).unwrap();
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Read)
        .unwrap();
    let mut pt2 = PageTable::from_root(a.table().root());
    pt2.protect(&mut mm, BASE, Perms::R).unwrap();
    assert_eq!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Exec),
        Ok(()),
        "the region allows exec: the stale read-only translation is replaced"
    );
    assert!(a.table().translate(&mm, BASE).unwrap().perms.exec);
    // an access the region itself refuses stays refused
    let ro = Perms::R;
    let id2 = vmos.create(&mut jobs, 1).id;
    let vr_23660 = vmos.vr(id2);
    a.map_region(&mut vmos, BASE + 0x10_0000, 1, vr_23660, 0, ro)
        .unwrap();
    assert_eq!(
        a.handle_fault(
            &mut mm,
            &mut vmos,
            &mut jobs,
            BASE + 0x10_0000,
            Access::Exec
        ),
        Err(FaultError::Denied)
    );
    a.destroy(&mut mm, &mut vmos, &mut jobs);
}

#[test]
fn running_out_of_frames_changes_nothing_and_leaks_nothing() {
    // Root (1) + two tables + one data page = 4 frames; give it 3 so the first
    // fault runs out part-way, and check every kind of state after each attempt.
    let (mut mm, mut vmos, mut a) = setup(3);
    let mut jobs = kcore::job::Jobs::new();
    let id = vmos.create(&mut jobs, 4).id;
    let vr_24361 = vmos.vr(id);
    a.map_region(&mut vmos, BASE, 4, vr_24361, 0, Perms::RW)
        .unwrap();
    let free = mm.db.free_count();
    for _ in 0..3 {
        let result = a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Write);
        assert_eq!(result, Err(FaultError::NoMemory));
        mm.db.audit().unwrap();
        assert!(
            a.table().translate(&mm, BASE).is_none(),
            "nothing was mapped"
        );
        // The VMO may have committed its page (it keeps it, owning one reference);
        // the free count must not shrink further on retries.
        assert!(mm.db.free_count() <= free);
    }
    let stable = mm.db.free_count();
    let _ = a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Write);
    assert_eq!(
        mm.db.free_count(),
        stable,
        "retrying a failing fault does not leak"
    );
    a.unmap_region(&mut mm, &mut vmos, &mut jobs, BASE).unwrap();
    vmos.release(&mut mm, &mut jobs, id).unwrap();
    a.destroy(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(mm.db.free_count(), 3, "everything came back");
}

#[test]
fn a_vmo_is_charged_whole_when_made_and_credited_back_when_it_goes() {
    use kcore::aspace::VmoError;
    use kcore::job::{JobId, Limits, UNLIMITED};
    let (mut mm, mut vmos, mut aspace) = setup(200);
    let mut jobs = kcore::job::Jobs::new();
    let job = jobs
        .create(
            JobId::ROOT,
            Limits {
                processes: UNLIMITED,
                threads: UNLIMITED,
                pages: 8,
                jobs: UNLIMITED,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    // five pages fit: the charge is made by the call that makes the VMO, and the root sees the same total
    let id = vmos
        .create_in(&mut jobs, 5, job, vmos.host_uids(1))
        .unwrap();
    assert_eq!(jobs.usage(job).unwrap().pages, 5);
    assert_eq!(jobs.usage(JobId::ROOT).unwrap().pages, 5);
    // a second one that would pass the limit is refused with QUOTA and changes nothing
    assert_eq!(
        vmos.create_in(&mut jobs, 4, job, vmos.host_uids(1)),
        Err(VmoError::Quota)
    );
    assert_eq!(jobs.usage(job).unwrap().pages, 5);
    // another that fits, in the same job: the allowance is shared; one in the root job is not held to the limit
    let other = vmos
        .create_in(&mut jobs, 3, job, vmos.host_uids(1))
        .unwrap();
    assert_eq!(jobs.usage(job).unwrap().pages, 8);
    let free_root = vmos.create(&mut jobs, 1).id;
    assert_eq!(jobs.usage(JobId::ROOT).unwrap().pages, 9);
    aspace
        .map_region(&mut vmos, BASE, 5, id, 0, Perms::RW)
        .unwrap();
    aspace
        .map_region(&mut vmos, BASE + 16 * 4096, 3, other, 0, Perms::RW)
        .unwrap();
    let free_before = mm.db.free_count();
    // every page of both can be touched, with nothing more charged
    for page in 0..5 {
        aspace
            .handle_fault(
                &mut mm,
                &mut vmos,
                &mut jobs,
                BASE + page * 4096,
                Access::Write,
            )
            .unwrap();
    }
    for page in 0..3 {
        aspace
            .handle_fault(
                &mut mm,
                &mut vmos,
                &mut jobs,
                BASE + (16 + page) * 4096,
                Access::Write,
            )
            .unwrap();
    }
    assert_eq!(jobs.usage(job).unwrap().pages, 8, "a touch charges nothing");
    assert!(mm.db.free_count() < free_before, "the touches took frames");
    // a VMO is freed, crediting what it was charged and letting go of the job, when its last holder goes: the creator, and (L15) the region that
    // maps it
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    assert_eq!(
        jobs.usage(job).unwrap().pages,
        8,
        "the creator let go, the region still holds the VMO"
    );
    aspace
        .unmap_region(&mut mm, &mut vmos, &mut jobs, BASE)
        .unwrap();
    assert_eq!(jobs.usage(job).unwrap().pages, 3);
    assert_eq!(
        vmos.create_in(&mut jobs, 6, job, vmos.host_uids(1)),
        Err(VmoError::Quota),
        "still not room for six"
    );
    let again = vmos
        .create_in(&mut jobs, 5, job, vmos.host_uids(1))
        .unwrap();
    assert_eq!(
        jobs.usage(job).unwrap().pages,
        8,
        "room again after the first VMO went"
    );
    vmos.release(&mut mm, &mut jobs, again.id).unwrap();
    aspace
        .unmap_region(&mut mm, &mut vmos, &mut jobs, BASE + 16 * 4096)
        .unwrap();
    vmos.release(&mut mm, &mut jobs, other.id).unwrap();
    vmos.release(&mut mm, &mut jobs, free_root).unwrap();
    assert_eq!(jobs.usage(job).unwrap().pages, 0);
    jobs.release(job);
    assert!(!jobs.exists(job), "the last use was the creator's");
}

#[test]
fn the_machines_commit_limit_refuses_with_no_memory_and_a_job_limit_with_quota() {
    use kcore::aspace::VmoError;
    use kcore::job::{JobId, Limits, UNLIMITED};
    let mut jobs = kcore::job::Jobs::new();
    let mut vmos = Vmos::new();
    // (10 pages, and the heap's frames for the two VMOs' promised index leaves, which their creates commit too: OD228)
    jobs.set_commit_limit(10 + 2 * small_vmo_grant());
    let job = jobs
        .create(
            JobId::ROOT,
            Limits {
                pages: 6,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    // the job's limit is QUOTA whatever the machine has
    assert_eq!(
        vmos.create_in(&mut jobs, 7, job, vmos.host_uids(1)),
        Err(VmoError::Quota)
    );
    let a = vmos
        .create_in(&mut jobs, 6, job, vmos.host_uids(1))
        .unwrap();
    // 4 pages are left in the machine: 5 is the machine's refusal, NO_MEMORY, from a job with no limit of its own
    let free = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    assert_eq!(
        vmos.create_in(&mut jobs, 5, free, vmos.host_uids(1)),
        Err(VmoError::NoMemory)
    );
    assert_eq!(
        jobs.usage(JobId::ROOT).unwrap().pages,
        6,
        "a refusal changes nothing"
    );
    let b = vmos
        .create_in(&mut jobs, 4, free, vmos.host_uids(1))
        .unwrap();
    assert_eq!(jobs.usage(JobId::ROOT).unwrap().pages, 10);
    assert_eq!(
        vmos.create_in(&mut jobs, 1, free, vmos.host_uids(1)),
        Err(VmoError::NoMemory)
    );
    let _ = UNLIMITED;
    let (mut mm, mut vmos2) = (
        Mm {
            db: FrameDb::new(2000, 3),
            mem: FakeMem::default(),
        },
        vmos,
    );
    vmos2.release(&mut mm, &mut jobs, a.id).unwrap();
    vmos2.release(&mut mm, &mut jobs, b.id).unwrap();
    // (the heap's safe point: the grants it did not need are credited)
    let g = jobs.take_heap_grant();
    jobs.credit_own(kcore::job::Own::Heap, g);
    assert_eq!(jobs.committed(), 0);
}

/// The commit a VMO of at most 64 pages charges for the heap's frames of its promised index leaf and map (OD228).
fn small_vmo_grant() -> u64 {
    use kcore::pagemap::{promise_frames, PROMISE_LEAF_BYTES, PROMISE_MAP_BYTES};
    promise_frames(PROMISE_LEAF_BYTES + PROMISE_MAP_BYTES)
}

/// A touch of a page of a committed VMO finds its frame when the machine's every other frame is gone: the commit limit is the frames the machine has
/// (OD192), so what was charged can be backed (the check the old charge-at-touch could not make: it failed with NoMemory here).
#[test]
fn running_out_of_frames_cannot_happen_to_committed_memory() {
    use kcore::job::{JobId, Limits};
    // 7 frames: the table, and what a mapping of one VMO needs; the VMO is 3 pages
    let (mut mm, mut vmos, mut aspace) = setup(7);
    let mut jobs = kcore::job::Jobs::new();
    // (what the table of a 3-page mapping takes is not committed here: the commit limit is the frames the pages can have)
    jobs.set_commit_limit(3 + small_vmo_grant());
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_in(&mut jobs, 3, job, vmos.host_uids(1))
        .unwrap();
    assert_eq!(
        vmos.create_in(&mut jobs, 1, job, vmos.host_uids(1)),
        Err(kcore::aspace::VmoError::NoMemory),
        "the machine's commit is spent"
    );
    aspace
        .map_region(&mut vmos, BASE, 3, id, 0, Perms::RW)
        .unwrap();
    for page in 0..3 {
        aspace
            .handle_fault(
                &mut mm,
                &mut vmos,
                &mut jobs,
                BASE + page * 4096,
                Access::Write,
            )
            .unwrap_or_else(|e| panic!("page {page} of committed memory: {e:?}"));
    }
    assert_eq!(jobs.usage(job).unwrap().pages, 3);
}

/// MM1: touching committed pages in order takes at most one fault per 64 KiB window (fault-around maps the committed neighbours),
/// and touching uncommitted pages takes one fault each (a fault never commits a page for its neighbours).
fn touch_in_order(committed_first: bool) -> usize {
    let (mut mm, mut vmos, mut aspace) = setup(400);
    let mut jobs = kcore::job::Jobs::new();
    let id = vmos.create(&mut jobs, 64).id;
    if committed_first {
        vmos.commit(&mut mm, &mut jobs, id, 0, 64).unwrap();
    }
    let vr_33365 = vmos.vr(id);
    aspace
        .map_region(&mut vmos, BASE, 64, vr_33365, 0, Perms::RW)
        .unwrap();
    let mut faults = 0;
    for page in 0..64u64 {
        let va = BASE + page * 4096;
        if aspace.table().translate(&mm, va).is_none() {
            faults += 1;
            aspace
                .handle_fault(&mut mm, &mut vmos, &mut jobs, va, Access::Write)
                .unwrap();
        }
    }
    faults
}

#[test]
fn fault_around_maps_committed_neighbours_and_never_commits_one() {
    assert!(
        touch_in_order(true) <= 5,
        "64 committed pages touched in order took {} faults",
        touch_in_order(true)
    );
    assert_eq!(
        touch_in_order(false),
        64,
        "an uncommitted page costs its own fault"
    );
}

#[test]
fn fault_around_stays_inside_the_region_and_the_window() {
    let (mut mm, mut vmos, mut aspace) = setup(400);
    let mut jobs = kcore::job::Jobs::new();
    let id = vmos.create(&mut jobs, 64).id;
    vmos.commit(&mut mm, &mut jobs, id, 0, 64).unwrap();
    let vr_34523 = vmos.vr(id);
    // a region of 5 pages that starts 3 pages into a 64 KiB window and runs to the window's end: BASE is 64 KiB aligned
    aspace
        .map_region(&mut vmos, BASE + 3 * 4096, 5, vr_34523, 10, Perms::RW)
        .unwrap();
    aspace
        .handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 5 * 4096, Access::Read)
        .unwrap();
    for page in 0..16u64 {
        let mapped = aspace.table().translate(&mm, BASE + page * 4096).is_some();
        assert_eq!(
            mapped,
            (3..8).contains(&page),
            "page {page} of the window: only the region's own pages are mapped"
        );
    }
    // the next window is untouched
    assert!(aspace.table().translate(&mm, BASE + 16 * 4096).is_none());
}
