//! MM7: range unmap, protect, split and merge against a per-page reference. A window of 24 pages; random map (with a ceiling on the
//! permissions), unmap of any range (holes allowed), protect of any range, and touches. The model knows, for every page, which VMO page
//! it shows with which permissions and ceiling. After every operation: the regions say what the model says, page by page; no two
//! neighbouring regions could have been merged; every translation has the model's permissions and the VMO's own frame; each frame's
//! count is the VMO's reference plus its mappings. At the end everything is returned.
//!
//! T306: a mapping or a protect may ask for **no access** (a guard page): such a page has no valid translation ever (an entry with R, W
//! and X clear would be a pointer to the next level), a touch of it is refused (`Denied`) and maps nothing, and a protect up and down
//! round-trips its contents (the VMO keeps the frame). And a **replace** (`process_map` with REPLACE): the regions of a range are marked,
//! their translations cleared in steps with a sibling's touches in between (which map the old page again and make the pass start over),
//! and swapped for the new mapping in one step; or the replacement is given up, and everything is as it was.
mod common;
use common::{FakeMem, Rng};
use kcore::aspace::{
    Access, AddressSpace, FaultError, Gone, OpKind, ProtectError, RegionError, Vmos,
};
use kcore::frame::FrameDb;
use kcore::job::Jobs;
use kcore::pagetable::{PageTable, Perms};
use kcore::vmofam::Single;
use kcore::Mm;

const PAGE: u64 = 4096;
const WIN: u64 = 24;
const BASE: u64 = 0xffff_ffd0_0000_0000;
const VPAGES: u64 = 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Pg {
    vmo: usize,
    vmo_page: u64,
    perms: Perms,
    max: Perms,
}

fn pm(read: bool, write: bool, exec: bool) -> Perms {
    Perms {
        read,
        write,
        exec,
        user: false,
    }
}

fn random_max(rng: &mut Rng) -> Perms {
    match rng.below(4) {
        0 => pm(true, false, false),
        1 => pm(true, true, false),
        2 => pm(true, false, true),
        _ => pm(true, true, true), // may be raised to write or to execute, never both at once
    }
}

fn random_perms(rng: &mut Rng) -> Perms {
    match rng.below(5) {
        0 => pm(true, false, false),
        1 => pm(true, true, false),
        2 => pm(true, false, true),
        3 => Perms {
            user: false,
            ..Perms::NONE
        }, // a guard page (T306), as `pm` makes them
        _ => pm(true, true, true), // never allowed: write with execute
    }
}

/// T306: replace `[s, s + n)` (page numbers in the window) with `n` pages of VMO `vid` from `vp`, as `process_map` with REPLACE does it: begin,
/// clearing steps of two translations with a sibling's touch of the range now and then (`touches`: the pages, and whether each was a write), and
/// the end, or the abort when `abort`. Returns whether the swap was made.
#[allow(clippy::too_many_arguments)]
fn replace(
    a: &mut AddressSpace,
    mm: &mut Mm<FakeMem>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    rng: &mut Rng,
    (s, n): (u64, u64),
    (vid, vp, perms, max): (u64, u64, Perms, Perms),
    abort: bool,
) -> bool {
    let (start, end) = (BASE + s * PAGE, BASE + (s + n) * PAGE);
    let token = a
        .replace_begin_in(&mut Single::new(mm, vmos, jobs), start, n * PAGE)
        .unwrap();
    let mut free = mm.db.free_count();
    let mut cursor = start;
    loop {
        let _ = a.replace_clear_step(mm, &mut cursor, end, 2, 64);
        // (a step only drops translations: the frames stay with the old regions' VMOs until the swap)
        assert_eq!(mm.db.free_count(), free, "a clearing step frees no frame");
        // a sibling touches the range now and then: a page that is mapped is read as it was, and one that is not waits for the replacement (NR6: the fault is
        // refused, with the replacement's end as its need, and maps nothing, so the clearing pass is never started again)
        if rng.chance(20) {
            let p = s + rng.below(n);
            let r = a.handle_fault(mm, vmos, jobs, BASE + p * PAGE, Access::Read);
            if r == Err(FaultError::Fenced) {
                let need = vmos.take_need().expect("a held fault posts its need");
                assert!(matches!(
                    need.kind(),
                    kcore::aspace::NeedKind::SpaceOp { token: t, .. } if t == token
                ));
            }
            free = mm.db.free_count();
        }
        if cursor >= end {
            break;
        }
    }
    let mut mem = Single::new(mm, vmos, jobs);
    if abort {
        a.replace_abort_in(&mut mem, (start, end), token);
        return false;
    }
    finish(
        a,
        &mut mem,
        (start, n * PAGE, token),
        (vid, vp),
        (perms, max),
    )
    .unwrap();
    true
}

/// The end of a replacement as `process_replace_end` makes it, without the page tables: every check (`replace_prepare_in`), then the swap.
fn finish(
    a: &mut AddressSpace,
    mem: &mut Single<'_, FakeMem>,
    (start, len, token): (u64, u64, u32),
    (vid, vp): (u64, u64),
    (perms, max): (Perms, Perms),
) -> Result<(), RegionError> {
    let vref = kcore::vmofam::MemAccess::family_of(mem, kcore::aspace::VmoRef { id: vid, uid: 0 })
        .vmos
        .vr(vid);
    let fam = a.replace_prepare_in(mem, (start, len, token), (vref, vp), perms)?;
    a.replace_swap_in(
        mem,
        (start, start + len, token),
        (vref, 0, vp, fam),
        (perms, max),
        false,
    )
}

#[test]
fn range_unmap_protect_split_and_merge_agree_with_a_per_page_model() {
    for seed in 1..=60u64 {
        let mut rng = Rng::new(seed);
        let mut mm = Mm {
            db: FrameDb::new(2000, 500),
            mem: FakeMem::default(),
        };
        let total = mm.db.free_count();
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        let ids: Vec<u64> = (0..3).map(|_| vmos.create(&mut jobs, VPAGES).id).collect();
        let mut model: Vec<Option<Pg>> = vec![None; WIN as usize];
        for step in 0..500 {
            let ctx = format!("seed {seed} step {step}");
            let s = rng.below(WIN);
            let n = 1 + rng.below((WIN - s).min(8));
            match rng.below(8) {
                6 | 7 => {
                    // replace a range (T306): what is there, holes and all, gives way to the new mapping; or the replacement is given up
                    let vi = rng.below(3) as usize;
                    let vp = rng.below(VPAGES - n + 1);
                    let max = random_max(&mut rng);
                    let mut perms = random_perms(&mut rng);
                    if perms.write && perms.exec {
                        perms.exec = false;
                    }
                    perms.write &= max.write;
                    perms.exec &= max.exec;
                    let abort = rng.chance(25);
                    let before = a.regions_info();
                    let made = replace(
                        &mut a,
                        &mut mm,
                        &mut vmos,
                        &mut jobs,
                        &mut rng,
                        (s, n),
                        (
                            ids[vi],
                            vp,
                            Perms {
                                user: true,
                                ..perms
                            },
                            Perms { user: true, ..max },
                        ),
                        abort,
                    );
                    if made {
                        for k in 0..n {
                            model[(s + k) as usize] = Some(Pg {
                                vmo: vi,
                                vmo_page: vp + k,
                                perms,
                                max,
                            });
                        }
                    } else {
                        assert_eq!(
                            a.regions_info(),
                            before,
                            "{ctx}: a replacement given up leaves every region as it was"
                        );
                    }
                }
                0 | 1 => {
                    // map
                    let vi = rng.below(3) as usize;
                    let vp = rng.below(VPAGES - n + 1);
                    let max = random_max(&mut rng);
                    let mut perms = random_perms(&mut rng);
                    if perms.write && perms.exec {
                        perms.exec = false;
                    }
                    perms.write &= max.write;
                    perms.exec &= max.exec;
                    let free = (s..s + n).all(|p| model[p as usize].is_none());
                    let vr_8746 = vmos.vr(ids[vi]);
                    let r = a.map_region_max(
                        &mut vmos,
                        BASE + s * PAGE,
                        n,
                        vr_8746,
                        vp,
                        Perms {
                            user: true,
                            ..perms
                        },
                        Perms { user: true, ..max },
                    );
                    if free {
                        r.unwrap();
                        // (the syscall layer merges a new mapping into its neighbours)
                        a.merge_near(
                            &mut mm,
                            &mut vmos,
                            &mut jobs,
                            BASE + s * PAGE,
                            BASE + (s + n) * PAGE,
                        );
                        for k in 0..n {
                            model[(s + k) as usize] = Some(Pg {
                                vmo: vi,
                                vmo_page: vp + k,
                                perms,
                                max,
                            });
                        }
                    } else {
                        assert_eq!(r, Err(RegionError::Overlap), "{ctx}");
                    }
                }
                2 | 3 => {
                    // unmap a range (holes allowed)
                    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE + s * PAGE, n * PAGE)
                        .unwrap();
                    for p in s..s + n {
                        model[p as usize] = None;
                    }
                }
                4 => {
                    // protect a range
                    let want = random_perms(&mut rng);
                    let covered = (s..s + n).all(|p| model[p as usize].is_some());
                    let allowed = (s..s + n).all(|p| {
                        model[p as usize].is_none_or(|g| {
                            (!want.write || g.max.write) && (!want.exec || g.max.exec)
                        })
                    });
                    let r = a.protect_range(
                        &mut mm,
                        &mut vmos,
                        &mut jobs,
                        BASE + s * PAGE,
                        n * PAGE,
                        Perms { user: true, ..want },
                    );
                    if want.write && want.exec {
                        assert_eq!(
                            r.unwrap_err(),
                            ProtectError::Denied,
                            "{ctx}: write with execute"
                        );
                    } else if !covered {
                        assert_eq!(r.unwrap_err(), ProtectError::NotMapped, "{ctx}");
                    } else if !allowed {
                        assert_eq!(
                            r.unwrap_err(),
                            ProtectError::Denied,
                            "{ctx}: beyond the ceiling"
                        );
                    } else {
                        r.unwrap();
                        for p in s..s + n {
                            if let Some(g) = model[p as usize].as_mut() {
                                g.perms = want;
                            }
                        }
                    }
                }
                _ => {
                    // touch a page
                    let p = rng.below(WIN);
                    let write = rng.below(2) == 0;
                    let r = a.handle_fault(
                        &mut mm,
                        &mut vmos,
                        &mut jobs,
                        BASE + p * PAGE,
                        if write { Access::Write } else { Access::Read },
                    );
                    match model[p as usize] {
                        None => assert_eq!(r, Err(FaultError::NoRegion), "{ctx}"),
                        Some(g) if g.perms.is_none() => {
                            assert_eq!(r, Err(FaultError::Denied), "{ctx}: a touch of a guard page")
                        }
                        Some(g) if write && !g.perms.write => {
                            assert_eq!(
                                r,
                                Err(FaultError::Denied),
                                "{ctx}: a write to a read-only page"
                            )
                        }
                        Some(_) => assert!(r.is_ok(), "{ctx}: {r:?}"),
                    }
                }
            }
            // the regions, page by page, and no two neighbours that could have merged
            let infos = a.regions_info();
            let mut seen: Vec<Option<Pg>> = vec![None; WIN as usize];
            for r in &infos {
                for k in 0..r.pages {
                    let page = (r.start - BASE) / PAGE + k;
                    let vi = ids.iter().position(|&i| i == r.vmo.id).unwrap();
                    seen[page as usize] = Some(Pg {
                        vmo: vi,
                        vmo_page: r.vmo_page + k,
                        perms: Perms {
                            user: false,
                            ..r.perms
                        },
                        max: Perms {
                            user: false,
                            ..r.max_perms
                        },
                    });
                }
            }
            assert_eq!(
                seen, model,
                "{ctx}: the regions are not what the model says"
            );
            for w in infos.windows(2) {
                let (x, y) = (w[0], w[1]);
                let touching = x.start + x.pages * PAGE == y.start;
                let mergeable = touching
                    && x.vmo == y.vmo
                    && x.vmo_page + x.pages == y.vmo_page
                    && x.perms == y.perms
                    && x.max_perms == y.max_perms;
                assert!(!mergeable, "{ctx}: two regions that should have merged");
            }
            // ML1: every region is in its VMO's list of mappings with the same window, and nothing else is
            vmos.audit_maps(&[&a])
                .unwrap_or_else(|e| panic!("{ctx}: {e}"));
            // NR7: the VMO's index answers "does this process map (VMO, offset) writable" as the scan of the space's regions does, for every offset (the scan
            // is the oracle: it is what `AddressSpace::maps_writable` did); another process maps nothing
            for &id in &ids {
                let v = vmos.vr(id);
                for off in (0..(VPAGES + 1) * PAGE).step_by(PAGE as usize / 2) {
                    let scan = infos.iter().any(|r| {
                        r.vmo == v
                            && r.perms.write
                            && off >= r.vmo_page * PAGE
                            && off < (r.vmo_page + r.pages) * PAGE
                    });
                    assert_eq!(
                        vmos.maps_writable_by(v, a.owner(), off),
                        scan,
                        "{ctx}: the index and the scan differ for VMO {id} offset {off:#x}"
                    );
                    assert!(
                        !vmos.maps_writable_by(v, a.owner() + 1, off),
                        "{ctx}: another process maps nothing"
                    );
                }
            }
            // translations: the model's permissions, the VMO's frame, and each frame's references
            let mut mappers: std::collections::BTreeMap<u64, u64> = Default::default();
            for p in 0..WIN {
                let t = a.table().translate(&mm, BASE + p * PAGE);
                match (t, model[p as usize]) {
                    (None, _) => {}
                    (Some(_), Some(g)) if g.perms.is_none() => {
                        panic!("{ctx}: page {p} has no access and a valid translation")
                    }
                    (Some(t), Some(g)) => {
                        assert_eq!(
                            Perms {
                                user: false,
                                ..t.perms
                            },
                            g.perms,
                            "{ctx}: page {p}'s permissions"
                        );
                        assert_eq!(
                            Some(t.pfn),
                            vmos.frame(ids[g.vmo], g.vmo_page),
                            "{ctx}: page {p}'s frame"
                        );
                        *mappers.entry(t.pfn).or_default() += 1;
                    }
                    (Some(_), None) => panic!("{ctx}: page {p} is mapped but in no region"),
                }
            }
            for (&pfn, &m) in &mappers {
                assert_eq!(mm.db.refs(pfn), Some(1 + m as u32), "{ctx}: frame {pfn}");
            }
            // T384: the VMO's count of executable mappings, kept by every insert, removal, split, merge and protect, says what a look at its list says
            for &id in &ids {
                assert_eq!(
                    vmos.is_exec_mapped(id),
                    vmos.maps_live(id).any(|(_, m)| m.executable()),
                    "{ctx}: VMO {id}'s count of executable mappings"
                );
                assert_eq!(
                    vmos.is_write_mapped(id),
                    vmos.maps_live(id).any(|(_, m)| m.writable()),
                    "{ctx}: VMO {id}'s count of writable mappings"
                );
            }
        }
        // everything back
        a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, WIN * PAGE)
            .unwrap();
        assert_eq!(a.region_count(), 0);
        for &id in &ids {
            assert!(
                !vmos.is_exec_mapped(id),
                "seed {seed}: nothing maps VMO {id}"
            );
        }
        for id in ids {
            vmos.release(&mut mm, &mut jobs, id).unwrap();
        }
        a.destroy(&mut mm, &mut vmos, &mut jobs);
        assert_eq!(mm.db.free_count(), total, "seed {seed}: no frame lost");
        mm.db.audit().unwrap();
    }
}

/// The region limit (MM7 review): a range operation that needs no split works at the limit, and one that needs a split it cannot make fails
/// before it changes anything (no half-done split, no new generations).
#[test]
fn range_operations_at_the_region_limit_need_exactly_the_room_they_use() {
    use abi::limits::MAX_REGIONS;
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let id = vmos.create(&mut jobs, 2).id;
    // regions of two pages every four pages: each has an interior boundary and the gaps between them are holes
    let at = |i: usize| BASE + (i as u64) * 4 * PAGE;
    for i in 0..MAX_REGIONS - 1 {
        let vr_17619 = vmos.vr(id);
        a.map_region(&mut vmos, at(i), 2, vr_17619, 0, pm(true, true, false))
            .unwrap();
    }
    let before = a.regions_info();
    // a range from inside one region to inside the next needs two splits, and there is room for one
    assert_eq!(
        a.unmap_range(&mut mm, &mut vmos, &mut jobs, at(3) + PAGE, 4 * PAGE),
        Err(RegionError::TooMany)
    );
    assert_eq!(
        a.protect_range(
            &mut mm,
            &mut vmos,
            &mut jobs,
            at(3) + PAGE,
            4 * PAGE,
            pm(true, false, false)
        )
        .unwrap_err(),
        ProtectError::NotMapped,
        "(the hole between them is checked first)"
    );
    // a protect that is covered but needs two splits: one region, an inner range
    assert_eq!(
        a.protect_range(
            &mut mm,
            &mut vmos,
            &mut jobs,
            at(5),
            PAGE,
            pm(true, false, false)
        )
        .map(|_| ()),
        Ok(()),
        "one split is room enough"
    );
    // (that used the last slot: put it back)
    a.protect_range(
        &mut mm,
        &mut vmos,
        &mut jobs,
        at(5),
        PAGE,
        pm(true, true, false),
    )
    .unwrap();
    assert_eq!(
        a.regions_info(),
        before,
        "protect and back merges to what was there"
    );
    assert_eq!(a.region_count(), MAX_REGIONS - 1);
    // a failed range operation changed nothing
    let _ = a.unmap_range(&mut mm, &mut vmos, &mut jobs, at(3) + PAGE, 4 * PAGE);
    assert_eq!(
        a.regions_info(),
        before,
        "TooMany leaves every region as it was"
    );
    let vr_19424 = vmos.vr(id);
    // at the limit itself, a range that lands on region boundaries needs no split and frees a slot
    a.map_region(
        &mut vmos,
        at(MAX_REGIONS - 1),
        2,
        vr_19424,
        0,
        pm(true, true, false),
    )
    .unwrap();
    assert_eq!(a.region_count(), MAX_REGIONS);
    assert_eq!(
        a.unmap_range(&mut mm, &mut vmos, &mut jobs, at(7), 2 * PAGE),
        Ok(1),
        "a whole region at the limit"
    );
    assert_eq!(
        a.protect_range(
            &mut mm,
            &mut vmos,
            &mut jobs,
            at(9),
            2 * PAGE,
            pm(true, false, false)
        )
        .map(|s| s.downgraded),
        Ok(false),
        "protecting exactly one region at the limit (nothing mapped: no downgrade to shoot down)"
    );
    assert_eq!(a.region_count(), MAX_REGIONS - 1);
    let vr_20195 = vmos.vr(id);
    // and a range that needs a split at the limit is refused
    a.map_region(&mut vmos, at(7), 2, vr_20195, 0, pm(true, true, false))
        .unwrap();
    assert_eq!(a.region_count(), MAX_REGIONS);
    assert_eq!(
        a.unmap_range(&mut mm, &mut vmos, &mut jobs, at(11) + PAGE, PAGE),
        Err(RegionError::TooMany),
        "a tail trim that needs a split with no room left (end at the region's own end needs none, so this is a head split)"
    );
}

/// KLIM3: the limit and the count of regions are 32 bits. A job limit of 40,000 answers QUOTA at the 40,001st region (a `u16` clamped it to 16,384, and
/// the backstop to 16,384 as well), the backstop 65,530 answers TOO_MANY at the 65,531st.
#[test]
fn a_job_limit_above_sixteen_thousand_is_quota_and_the_backstop_is_sixty_five_thousand() {
    use abi::limits::MAX_REGIONS;
    assert_eq!(MAX_REGIONS, 65_530, "Linux's vm.max_map_count");
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let id = vmos.create(&mut jobs, 2).id;
    let at = |i: usize| BASE + (i as u64) * 4 * PAGE;
    let rw = pm(true, true, false);
    // a job's limit of 40,000
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    a.set_region_limit(40_000);
    for i in 0..40_000 {
        let vr_21494 = vmos.vr(id);
        a.map_region(&mut vmos, at(i), 2, vr_21494, 0, rw).unwrap();
    }
    let vr_21593 = vmos.vr(id);
    assert_eq!(
        a.map_region(&mut vmos, at(40_000), 2, vr_21593, 0, rw),
        Err(RegionError::Quota),
        "the 40,001st is the job's limit"
    );
    assert_eq!(a.region_count(), 40_000);
    // a limit above the backstop is the backstop, and a limit beyond 32 bits too
    for limit in [MAX_REGIONS as u64 + 1, u64::from(u32::MAX) + 5, u64::MAX] {
        a.set_region_limit(limit);
        for i in a.region_count()..MAX_REGIONS {
            let vr_22029 = vmos.vr(id);
            a.map_region(&mut vmos, at(i), 2, vr_22029, 0, rw).unwrap();
        }
        assert_eq!(a.region_count(), MAX_REGIONS, "limit {limit}");
        let vr_22213 = vmos.vr(id);
        assert_eq!(
            a.map_region(&mut vmos, at(MAX_REGIONS), 2, vr_22213, 0, rw),
            Err(RegionError::TooMany),
            "the 65,531st is the machine's, not the job's"
        );
    }
    a.destroy(&mut mm, &mut vmos, &mut jobs);
}

/// T306 (T208 (4)): a thread's stack is freed by its VMO. A stack whose program protected its foot to no access (a guard page) and a page in its middle
/// read-only is four regions; freeing the regions of its VMO in its range takes all four, with their pages, and leaves a neighbour of another VMO
/// alone. Freeing only the region at its base (what the kernel did) would leave three.
#[test]
fn a_stack_split_by_protects_goes_whole_by_its_vmo() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let total = mm.db.free_count();
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let stack = vmos.create(&mut jobs, 8).id;
    let other = vmos.create(&mut jobs, 1).id;
    let rw = Perms {
        user: true,
        ..pm(true, true, false)
    };
    let vr_23319 = vmos.vr(stack);
    a.map_region(&mut vmos, BASE, 8, vr_23319, 0, rw).unwrap();
    let vr_23400 = vmos.vr(other);
    a.map_region(&mut vmos, BASE + 8 * PAGE, 1, vr_23400, 0, rw)
        .unwrap();
    for p in 0..9 {
        a.handle_fault(
            &mut mm,
            &mut vmos,
            &mut jobs,
            BASE + p * PAGE,
            Access::Write,
        )
        .unwrap();
    }
    a.protect_range(&mut mm, &mut vmos, &mut jobs, BASE, PAGE, Perms::NONE)
        .unwrap();
    a.protect_range(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE + 4 * PAGE,
        PAGE,
        Perms {
            user: true,
            ..pm(true, false, false)
        },
    )
    .unwrap();
    assert_eq!(
        a.region_count(),
        5,
        "the stack is four regions now, beside its neighbour"
    );
    assert!(
        a.table().translate(&mm, BASE).is_none(),
        "the guard page has no translation"
    );
    let vr_24303 = vmos.vr(stack);
    let gone = a.unmap_vmo_regions_in(
        &mut Single::new(&mut mm, &mut vmos, &mut jobs),
        vr_24303,
        BASE,
        BASE + 8 * PAGE,
    );
    assert_eq!(gone, 4, "every region of the stack");
    assert_eq!(a.region_count(), 1, "the neighbour stays");
    assert!(a.has_region_at(BASE + 8 * PAGE));
    for p in 0..8 {
        assert!(a.table().translate(&mm, BASE + p * PAGE).is_none());
    }
    vmos.release(&mut mm, &mut jobs, stack).unwrap();
    vmos.audit_maps(&[&a]).unwrap();
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, 9 * PAGE)
        .unwrap();
    vmos.release(&mut mm, &mut jobs, other).unwrap();
    a.destroy(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(mm.db.free_count(), total, "no frame lost");
}

/// T306: a replacement that needs more regions than the limit allows is refused before anything changes, one that fits at the limit is made, and one
/// over a range being replaced, or being replaced over, is `Busy`: an unmap, a protect and a second replacement of it wait.
#[test]
fn a_replacement_at_the_region_limit_and_over_a_busy_range_changes_nothing() {
    use abi::limits::MAX_REGIONS;
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let id = vmos.create(&mut jobs, 4).id;
    let rw = pm(true, true, false);
    let at = |i: usize| BASE + (i as u64) * 4 * PAGE;
    for i in 0..MAX_REGIONS {
        let vr_25789 = vmos.vr(id);
        a.map_region(&mut vmos, at(i), 2, vr_25789, 0, rw).unwrap();
    }
    let before = a.regions_info();
    // inside one region: two splits, no room
    assert_eq!(
        a.replace_begin_in(
            &mut Single::new(&mut mm, &mut vmos, &mut jobs),
            at(3) + PAGE,
            PAGE
        ),
        Err(RegionError::TooMany)
    );
    // a hole: one more region, no room
    assert_eq!(
        a.replace_begin_in(
            &mut Single::new(&mut mm, &mut vmos, &mut jobs),
            at(3) + 2 * PAGE,
            PAGE
        ),
        Err(RegionError::TooMany)
    );
    assert_eq!(a.regions_info(), before, "nothing changed");
    // a whole region at the limit: one for one
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    let token = a.replace_begin_in(&mut mem, at(5), 2 * PAGE).unwrap();
    // while it is under way the range is busy for everyone else
    // (NR5: each is refused with the token of the call that holds the range, which it waits for; the replacement's operation is live)
    assert_eq!(a.live_token(token), Some(token));
    assert_eq!(
        a.unmap_begin_in(&mut mem, at(5), PAGE),
        Err(RegionError::Held)
    );
    assert_eq!(a.unmap_region_begin(at(5)), Err(RegionError::Held));
    assert_eq!(
        a.protect_begin_in(&mut mem, at(5), PAGE, pm(true, false, false)),
        Err(ProtectError::Held)
    );
    assert_eq!(
        a.replace_begin_in(&mut mem, at(5) + PAGE, PAGE),
        Err(RegionError::Held)
    );
    assert_eq!(
        a.refused_by(),
        token,
        "the refusal names the call that holds the range"
    );
    let mut cursor = at(5);
    a.replace_clear_step(&mut mm, &mut cursor, at(5) + 2 * PAGE, 64, 4096);
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    finish(
        &mut a,
        &mut mem,
        (at(5), 2 * PAGE, token),
        (id, 2),
        (pm(true, false, false), rw),
    )
    .unwrap();
    assert_eq!(a.region_count(), MAX_REGIONS);
    let r = a.region_at_or_after(at(5)).unwrap();
    assert_eq!(
        (r.start, r.pages, r.vmo_page),
        (at(5), 2, 2),
        "the new mapping"
    );
    assert_eq!(r.perms, pm(true, false, false));
    vmos.audit_maps(&[&a]).unwrap();
}

/// NR6 (T306 review, OD419): a replacement reserves its whole range, holes and all. A sibling's map into a hole of the range is refused with the replacement's token
/// (it waits for the end and is judged against what the replacement left: after the swap the range is one region, so the map is an overlap), a second replacement
/// over the hole waits for the first as well, and an unmap or a fault on the range meets the first's regions.
#[test]
fn a_map_into_a_hole_of_a_replaced_range_waits_for_the_replacement() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let id = vmos.create(&mut jobs, 8).id;
    let rw = pm(true, true, false);
    let vr = vmos.vr(id);
    a.map_region(&mut vmos, BASE, 2, vr, 0, rw).unwrap();
    // the replacement: pages 0..4, of which 2..4 is a hole
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    let first = a.replace_begin_in(&mut mem, BASE, 4 * PAGE).unwrap();
    let mut cursor = BASE;
    a.replace_clear_step(&mut mm, &mut cursor, BASE + 4 * PAGE, 64, 4096);
    // a sibling's map into the hole, a map that reaches into the range from outside, and a map beside it: the first two wait, the last does not
    let vr = vmos.vr(id);
    assert_eq!(
        a.map_region(&mut vmos, BASE + 2 * PAGE, 2, vr, 4, rw),
        Err(RegionError::Held)
    );
    assert_eq!(a.refused_by(), first);
    assert_eq!(
        a.map_region(&mut vmos, BASE + 3 * PAGE, 3, vr, 4, rw),
        Err(RegionError::Held)
    );
    assert_eq!(a.take_refused_by(), first);
    a.map_region(&mut vmos, BASE + 4 * PAGE, 2, vr, 4, rw)
        .expect("a map beside the range is not held off");
    assert_eq!(a.region_count(), 2);
    // a second replacement over the hole waits for the first as well
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(
        a.replace_begin_in(&mut mem, BASE + 2 * PAGE, 2 * PAGE),
        Err(RegionError::Held)
    );
    assert_eq!(a.refused_by(), first);
    // a fault on a page of the region it holds waits too, and maps nothing
    let r = a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Read);
    assert_eq!(r, Err(FaultError::Fenced));
    let need = vmos.take_need().expect("the need is posted");
    assert!(matches!(
        need.kind(),
        kcore::aspace::NeedKind::SpaceOp { token, .. } if token == first
    ));
    assert!(
        a.table().next_mapped(&mm, BASE, BASE + 4 * PAGE).is_none(),
        "the held fault mapped nothing"
    );
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    let ro = pm(true, false, false);
    finish(&mut a, &mut mem, (BASE, 4 * PAGE, first), (id, 0), (ro, rw)).unwrap();
    // after the swap the range is one region: the sibling's map is judged against it
    let vr = vmos.vr(id);
    assert_eq!(
        a.map_region(&mut vmos, BASE + 2 * PAGE, 2, vr, 4, rw),
        Err(RegionError::Overlap)
    );
    let r = a.region_at_or_after(BASE).unwrap();
    assert_eq!((r.start, r.pages, r.perms), (BASE, 4, ro));
    vmos.audit_maps(&[&a]).unwrap();
}

/// NR6 (T306 review, M9): after a replacement's abort the range is free again, and the regions are the minimal cover: a map into the hole that waited is made, and
/// merges with the old region where it agrees.
#[test]
fn an_abandoned_replacement_frees_its_range_for_a_map_that_waited() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let id = vmos.create(&mut jobs, 8).id;
    let rw = pm(true, true, false);
    let vr = vmos.vr(id);
    a.map_region(&mut vmos, BASE, 2, vr, 0, rw).unwrap();
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    let t = a.replace_begin_in(&mut mem, BASE, 4 * PAGE).unwrap();
    let vr = vmos.vr(id);
    assert_eq!(
        a.map_region(&mut vmos, BASE + 2 * PAGE, 2, vr, 2, rw),
        Err(RegionError::Held)
    );
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    a.replace_abort_in(&mut mem, (BASE, BASE + 4 * PAGE), t);
    assert_eq!(a.region_count(), 1);
    // (the reservation went with the abort: the same map is made now)
    let vr = vmos.vr(id);
    a.map_region(&mut vmos, BASE + 2 * PAGE, 2, vr, 2, rw)
        .expect("the range is free after the abort");
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    a.merge_near_in(&mut mem, BASE + 2 * PAGE, BASE + 4 * PAGE);
    assert_eq!(a.region_count(), 1, "the map merged with the old region");
    let r = a.region_at_or_after(BASE).unwrap();
    assert_eq!((r.start, r.pages, r.vmo_page), (BASE, 4, 0));
    vmos.audit_maps(&[&a]).unwrap();
}

/// NR7: an accessor that looks at a VMO's list of mappings at every change of section (what another hart can see between two sections: a locker of a shared PI
/// futex reads the family's list alone) and says whether the watched mapping was ever missing.
struct Probe<'a> {
    inner: Single<'a, FakeMem>,
    last: Option<u64>,
    watch: (kcore::aspace::VmoRef, u64, u64),
    missing: bool,
}

impl kcore::vmofam::MemAccess<FakeMem> for Probe<'_> {
    fn hold_nodes(&mut self) -> &mut dyn kcore::hold::HoldNodes {
        self.inner.hold_nodes()
    }
    fn fam_keyed(&mut self, r: kcore::aspace::VmoRef, key: u64) -> kcore::vmofam::Sec<'_, FakeMem> {
        let switch = self.last != Some(r.id);
        self.last = Some(r.id);
        let sec = self.inner.fam_keyed(r, key);
        let (v, o, off) = self.watch;
        if switch && !sec.vmos.maps_writable_by(v, o, off) {
            self.missing = true;
        }
        sec
    }
    fn family_of(&mut self, r: kcore::aspace::VmoRef) -> kcore::vmofam::Sec<'_, FakeMem> {
        self.last = Some(r.id);
        self.inner.family_of(r)
    }
    fn uids(&mut self, n: u64) -> Result<u64, abi::status::Status> {
        self.inner.uids(n)
    }
    fn fresh(&mut self) -> Result<kcore::vmofam::Sec<'_, FakeMem>, abi::status::Status> {
        self.last = None;
        self.inner.fresh()
    }
    fn jobs(&mut self) -> &Jobs {
        self.inner.jobs()
    }
    fn ledger(&mut self) -> &mut dyn kcore::job::JobsAt {
        self.inner.ledger()
    }
    fn end(&mut self) {
        self.last = None;
        self.inner.end()
    }
    fn mm(&mut self) -> &mut Mm<FakeMem> {
        self.inner.mm()
    }
    fn jobs_mm(&mut self) -> (&mut dyn kcore::job::JobsAt, &mut Mm<FakeMem>) {
        self.inner.jobs_mm()
    }
    fn transit(&mut self, delta: i64) {
        self.inner.transit(delta)
    }
    fn notices(&mut self) -> Option<kcore::vmofam::Sec<'_, FakeMem>> {
        self.inner.notices()
    }
    fn reclaimable(&mut self) -> Option<kcore::vmofam::Sec<'_, FakeMem>> {
        self.inner.reclaimable()
    }
    fn swappable(&mut self) -> Option<kcore::vmofam::Sec<'_, FakeMem>> {
        self.inner.swappable()
    }
}

/// NR7: a REPLACE that maps the same VMO again over a range that also holds a region of another family never leaves the owner's list of mappings without its
/// writable mapping of the word between two sections (a locker that found it missing would poison a healthy shared PI lock): the swap removes the entries of
/// the new region's family last and inserts the new one in the same hold.
#[test]
fn a_replacement_never_leaves_the_vmos_list_without_the_owners_mapping_between_sections() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 500),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let (ida, idb) = (vmos.create(&mut jobs, 4).id, vmos.create(&mut jobs, 4).id);
    let (va, vb) = (vmos.vr(ida), vmos.vr(idb));
    let rw = Perms::RW.user();
    a.map_region(&mut vmos, BASE, 1, va, 0, rw).unwrap();
    a.map_region(&mut vmos, BASE + PAGE, 1, vb, 0, rw).unwrap();
    assert!(vmos.maps_writable_by(va, a.owner(), 0));
    let token = a
        .replace_begin_in(
            &mut Single::new(&mut mm, &mut vmos, &mut jobs),
            BASE,
            2 * PAGE,
        )
        .unwrap();
    let mut cursor = BASE;
    a.replace_clear_step(&mut mm, &mut cursor, BASE + 2 * PAGE, 64, 4096);
    let owner = a.owner();
    let mut probe = Probe {
        inner: Single::new(&mut mm, &mut vmos, &mut jobs),
        last: None,
        watch: (va, owner, 0),
        missing: false,
    };
    let fam = a
        .replace_prepare_in(&mut probe, (BASE, 2 * PAGE, token), (va, 0), rw)
        .unwrap();
    a.replace_swap_in(
        &mut probe,
        (BASE, BASE + 2 * PAGE, token),
        (va, 0, 0, fam),
        (rw, rw),
        false,
    )
    .unwrap();
    assert!(
        !probe.missing,
        "the owner's mapping of the VMO was missing from its list between two sections"
    );
    drop(probe);
    assert!(vmos.maps_writable_by(va, owner, 0) && vmos.maps_writable_by(va, owner, PAGE));
}

/// T384: a VMO's mark for the code-creation policy. A claim to write is refused while any mapping of it is executable and marks it otherwise, for good: the unmap of the
/// writable mapping, a protect and the end of every mapping clear nothing. A child made of a marked VMO is marked as it is.
#[test]
fn a_vmo_written_under_the_policy_stays_written_and_is_not_claimed_while_it_executes() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 500),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let v = vmos.create(&mut jobs, 4);
    let (x, w) = (pm(true, false, true), pm(true, true, false));
    a.map_region(&mut vmos, BASE, 2, v, 0, x).unwrap();
    assert!(vmos.is_exec_mapped(v.id));
    assert!(!vmos.claim_code_write(v.id), "executable: no claim");
    assert!(!vmos.code_written(v.id), "and no mark");
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, 2 * PAGE)
        .unwrap();
    assert!(!vmos.is_exec_mapped(v.id));
    assert!(vmos.claim_code_write(v.id));
    assert!(vmos.code_written(v.id));
    // nothing clears it: a writable mapping made and unmapped, a mapping made read-only
    a.map_region(&mut vmos, BASE, 2, v, 0, w).unwrap();
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, 2 * PAGE)
        .unwrap();
    assert!(vmos.code_written(v.id));
    // a VMO that is gone is not claimed (and the call is not refused: the caller's lookup is)
    assert!(!vmos.code_written(u64::MAX));
    a.destroy(&mut mm, &mut vmos, &mut jobs);
}

/// NR5 (review finding 3): a killed unmapper's regions are orphans (dying, held by no live operation). A REPLACE that adopts them is one of the old mappings it
/// swaps. A sibling's fault on it waits for the REPLACE's end, as for any mapping a REPLACE takes (NR6; the unmapper's call never returned, so nobody was told the
/// range was gone). If the REPLACE aborts they are orphans again (dying: a fault is refused), and the next unmap takes them and gives every frame back.
#[test]
fn a_fault_on_an_adopted_orphan_waits_and_it_is_an_orphan_again_after_an_abort() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let total = mm.db.free_count();
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let id = vmos.create(&mut jobs, 8).id;
    let rw = Perms {
        user: true,
        ..pm(true, true, false)
    };
    let v = vmos.vr(id);
    a.map_region(&mut vmos, BASE, 3, v, 0, rw).unwrap();
    // an unmapper marks the range and is killed: its operation ends, nothing is cleared
    let unmapper = a.op_begin(OpKind::Unmap, 1).unwrap();
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    a.unmap_begin_op_in(&mut mem, BASE, 3 * PAGE, unmapper)
        .unwrap();
    a.op_end(unmapper);
    a.op_release(unmapper);
    assert!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Read)
            .is_err(),
        "a dying region is no mapping"
    );
    // a REPLACE adopts it: the old mapping is served meanwhile
    let token = a.op_begin(OpKind::Replace, 2).unwrap();
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    a.replace_begin_op_in(&mut mem, BASE, 3 * PAGE, token)
        .unwrap();
    assert_eq!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + PAGE, Access::Read),
        Err(FaultError::Fenced),
        "a fault on the adopted mapping waits for the REPLACE"
    );
    assert!(vmos.take_need().is_some());
    // it aborts: the regions are orphans again, and a fault is refused
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    a.replace_abort_in(&mut mem, (BASE, BASE + 3 * PAGE), token);
    a.op_end(token);
    a.op_release(token);
    assert!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 2 * PAGE, Access::Read)
            .is_err(),
        "an orphan again"
    );
    // the next unmap takes the orphans
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    a.unmap_range_in(&mut mem, BASE, 3 * PAGE).unwrap();
    let mut gone = Gone::new();
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    while !a
        .unmap_step_in(&mut mem, BASE, BASE + 3 * PAGE, 64, u64::MAX, &mut gone)
        .0
    {}
    gone.release(&mut mem);
    assert_eq!(a.region_count(), 0, "nothing is left");
    vmos.release(&mut mm, &mut jobs, id).ok();
    a.destroy(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(mm.db.free_count(), total, "every frame is back");
}
/// T306 (review, X4): a replacement takes at most `REPLACE_MAX_OLD` regions in its one swapping section; over more it is TOO_BIG before anything
/// changes.
#[test]
fn a_replacement_over_too_many_regions_is_refused() {
    use kcore::aspace::REPLACE_MAX_OLD;
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let id = vmos.create(&mut jobs, 4).id;
    let rw = pm(true, true, false);
    let n = REPLACE_MAX_OLD as u64 + 1;
    for i in 0..n {
        let vr_31104 = vmos.vr(id);
        a.map_region(&mut vmos, BASE + i * 2 * PAGE, 1, vr_31104, 0, rw)
            .unwrap();
    }
    let before = a.regions_info();
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(
        a.replace_begin_in(&mut mem, BASE, n * 2 * PAGE),
        Err(RegionError::Wide)
    );
    assert_eq!(a.regions_info(), before, "nothing changed");
    let t = a
        .replace_begin_in(&mut mem, BASE, (n - 1) * 2 * PAGE)
        .unwrap();
    a.replace_abort_in(&mut mem, (BASE, BASE + (n - 1) * 2 * PAGE), t);
    assert_eq!(a.regions_info(), before, "the abort put everything back");
}

/// NR6: a placement (`find_gap`: a stack, an ANYWHERE mapping) never lands in a range a replacement reserves, a hole of it included: the search goes on past it, so
/// the map that follows never waits for a replacement for a place it did not need.
#[test]
fn a_placement_goes_past_a_range_a_replacement_reserves() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 50),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let mut mem = Single::new(&mut mm, &mut vmos, &mut jobs);
    let hi = BASE + 64 * PAGE;
    assert_eq!(
        a.find_gap(BASE, hi, 2 * PAGE, BASE + 3 * PAGE),
        Some(BASE + 3 * PAGE)
    );
    // (nothing is mapped: the replacement reserves a hole)
    let t = a
        .replace_begin_in(&mut mem, BASE + 4 * PAGE, 4 * PAGE)
        .unwrap();
    assert_eq!(
        a.find_gap(BASE, hi, 2 * PAGE, BASE + 3 * PAGE),
        Some(BASE + 8 * PAGE),
        "the gap before the reserved range is too small, and the range is not placed into"
    );
    assert_eq!(
        a.find_gap(BASE, hi, 2 * PAGE, BASE),
        Some(BASE),
        "a gap below the range is still found"
    );
    a.replace_abort_in(&mut mem, (BASE + 4 * PAGE, BASE + 8 * PAGE), t);
    assert_eq!(
        a.find_gap(BASE, hi, 2 * PAGE, BASE + 3 * PAGE),
        Some(BASE + 3 * PAGE),
        "the abort frees the range"
    );
}

/// STR7: a REPLACE that maps a file through a view counts the new region and gives the old ones back in one section, and is refused (`NoSuchVmo`, the answer of a handle that is gone) when
/// the file shows no holder outside its maker, which is what the close of the view's last holder leaves: nothing is counted, no region is made, the reference is given back, and the maker is
/// not told again (the last close posted its note already).
#[test]
fn a_replace_through_a_view_counts_its_region_and_is_refused_when_the_views_close_came_first() {
    use kcore::aspace::{FileAt, Hold};
    use kcore::object::ObjId;
    let mut mm = Mm {
        db: FrameDb::new(2000, 500),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    vmos.reserve_one().unwrap();
    let id = vmos.create(&mut jobs, 4).id;
    let mut at = FileAt::NEW;
    assert!(vmos
        .set_content_size_step(&mut mm, &mut jobs, id, 4 * PAGE, 1, &mut at)
        .unwrap());
    let maker = ObjId::from_words([7, 0]).unwrap();
    assert_eq!(vmos.file_claim(id, maker, &mut 1), Ok(Some(0)));
    let vr = vmos.vr(id);
    let rw = Perms::RW.user();
    let replace = |a: &mut AddressSpace,
                   mm: &mut Mm<FakeMem>,
                   vmos: &mut Vmos,
                   jobs: &mut Jobs,
                   _t: u32|
     -> Result<(), RegionError> {
        let token = a
            .replace_begin_in(&mut Single::new(mm, vmos, jobs), BASE, 2 * PAGE)
            .unwrap();
        let mut cursor = BASE;
        a.replace_clear_step(mm, &mut cursor, BASE + 2 * PAGE, 64, 4096);
        let mut mem = Single::new(mm, vmos, jobs);
        let fam = a.replace_prepare_in(&mut mem, (BASE, 2 * PAGE, token), (vr, 0), rw)?;
        a.replace_swap_in(
            &mut mem,
            (BASE, BASE + 2 * PAGE, token),
            (vr, 0, 0, fam),
            (rw, rw),
            true,
        )
    };
    // (a view holds the file; a viewed mapping is there; a viewed replace over it leaves one region counted)
    assert!(vmos.file_out_add(id, Hold::NONE));
    a.map_region_max(&mut vmos, BASE, 2, vr, 0, rw, rw).unwrap();
    assert!(a.set_viewed(&mut vmos, BASE));
    assert_eq!(vmos.file_counts(id), Some((2, 0, 1)));
    replace(&mut a, &mut mm, &mut vmos, &mut jobs, 1).unwrap();
    assert_eq!(
        vmos.file_counts(id),
        Some((2, 0, 1)),
        "the old region went, the new one is counted"
    );
    // (the view's close, then the mapping's: the file shows none, and the maker was told once)
    vmos.file_out_drop(id, Hold::NONE);
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, 2 * PAGE)
        .unwrap();
    assert_eq!(vmos.file_counts(id), Some((0, 0, 0)));
    assert_eq!(
        vmos.take_holders().map(|(v, o)| (v.id, o)),
        Some((id, maker))
    );
    assert!(vmos.take_holders().is_none());
    // (a REPLACE resolved from the view before its close: refused now, nothing made or counted, no second note)
    let r = replace(&mut a, &mut mm, &mut vmos, &mut jobs, 2);
    assert_eq!(r, Err(RegionError::NoSuchVmo));
    assert!(a.regions_info().is_empty(), "no region was made");
    assert_eq!(vmos.file_counts(id), Some((0, 0, 0)));
    assert!(vmos.take_holders().is_none(), "no second note");
    a.destroy(&mut mm, &mut vmos, &mut jobs);
    vmos.file_unclaim(id, Some(maker));
    vmos.release(&mut mm, &mut jobs, id).unwrap();
}

/// OD426: a region made through a File is counted in the file's `exec_out` and `write_out` by its **ceiling**, not by what it allows now, which `protect` can raise
/// without asking the file; each half of a split one keeps it.
#[test]
fn a_viewed_region_is_counted_by_what_it_may_be_protected_to() {
    use kcore::aspace::FileAt;
    use kcore::object::ObjId;
    let mut mm = Mm {
        db: FrameDb::new(2000, 500),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    vmos.reserve_one().unwrap();
    let id = vmos.create(&mut jobs, 4).id;
    let mut at = FileAt::NEW;
    assert!(vmos
        .set_content_size_step(&mut mm, &mut jobs, id, 4 * PAGE, 1, &mut at)
        .unwrap());
    let maker = ObjId::from_words([7, 0]).unwrap();
    assert_eq!(vmos.file_claim(id, maker, &mut 1), Ok(Some(0)));
    let vr = vmos.vr(id);
    let all = pm(true, true, true);
    a.map_region_max(&mut vmos, BASE, 2, vr, 0, pm(true, false, false), all)
        .unwrap();
    assert!(a.set_viewed(&mut vmos, BASE));
    assert_eq!(vmos.file_counts(id), Some((1, 1, 1)), "read-only now");
    a.protect_range(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE,
        PAGE,
        pm(true, true, false),
    )
    .unwrap();
    assert_eq!(vmos.file_counts(id), Some((2, 2, 2)), "split, one raised");
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, 2 * PAGE)
        .unwrap();
    assert_eq!(vmos.file_counts(id), Some((0, 0, 0)));
    a.destroy(&mut mm, &mut vmos, &mut jobs);
}
