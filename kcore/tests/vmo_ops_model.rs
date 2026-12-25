//! MM6: `decommit` and `set_size` against a byte-level reference. Random create (resizable), map (into two address spaces), write, touch
//! (a fault maps the page), decommit, grow, shrink and unmap, and a write of several pages refused for want of frames (T307 B: it changes
//! nothing). The model keeps, for each VMO, the byte every page was last written with (`None`: never written or decommitted: it reads zero).
//! After every operation: what the VMO reads equals the model, the job ledger's page usage equals the committed pages, no translation of a decommitted
//! page survives in either address space, and a page past the end of a shrunk VMO is refused at the fault. At the end everything is returned: no frame is lost.
//!
//! DSC4: `seals_hold_against_a_byte_level_model` below is the same kind of test for the four seals (random seals on a family of three VMOs, a writable mapping, a supply).
mod common;
use common::{FakeMem, Rng};
use kcore::aspace::{Access, AddressSpace, ChildMode, FaultError, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const PAGE: u64 = 4096;
const MAXP: u64 = 12;
const BASES: [u64; 3] = [
    0xffff_ffd0_0000_0000,
    0xffff_ffd0_0020_0000,
    0xffff_ffd0_0040_0000,
];

struct Model {
    /// per VMO: the byte each page was last written with
    pages: Vec<Option<u8>>,
}

fn read_page(mm: &mut Mm<FakeMem>, vmos: &mut Vmos, id: u64, page: u64) -> u8 {
    let mut b = [0u8; 1];
    vmos.read(mm, id, page * PAGE, &mut b).unwrap();
    b[0]
}

#[test]
fn decommit_and_resize_agree_with_a_byte_level_model_and_the_ledger_is_exact() {
    for seed in 1..=40u64 {
        let mut rng = Rng::new(seed);
        let mut mm = Mm {
            db: FrameDb::new(2000, 500),
            mem: FakeMem::default(),
        };
        let total = mm.db.free_count();
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        // a job with a page limit: its VMOs are charged whole when they are made and when they grow (OD192)
        let mut lim = Limits::UNLIMITED;
        lim.pages = 400;
        let job = jobs.create(JobId::ROOT, lim).unwrap();
        let mut asp: Vec<AddressSpace> = (0..2)
            .map(|_| AddressSpace::new(PageTable::new(&mut mm).unwrap()))
            .collect();
        let tables = total - mm.db.free_count();
        let mut ids = vec![];
        // (vmo index, base, pages) of the offset mappings in space 0, each starting at VMO page 1
        let mut offset_maps: Vec<(usize, u64, u64)> = vec![];
        let mut models: Vec<Model> = vec![];
        for (slot, &base) in BASES.iter().enumerate() {
            let pages = 2 + rng.below(MAXP - 2);
            let id = vmos
                .create_in(&mut jobs, pages, job, vmos.host_uids(1))
                .unwrap();
            vmos.set_resizable(id.id);
            assert!(vmos.is_resizable(id.id));
            for a in asp.iter_mut() {
                a.map_region(&mut vmos, base, pages, id, 0, Perms::RW)
                    .unwrap();
            }
            // and the same VMO again in the first space, from page 1, right after the first region (so a range that is not clipped to its own
            // region would reach into this one): an offset mapping and a double mapping
            if pages > 2 {
                asp[0]
                    .map_region(&mut vmos, base + pages * PAGE, pages - 1, id, 1, Perms::RW)
                    .unwrap();
                offset_maps.push((slot, base + pages * PAGE, pages - 1));
            }
            ids.push(id);
            models.push(Model {
                pages: vec![None; pages as usize],
            });
            let _ = slot;
        }
        let mut sizes: Vec<u64> = models.iter().map(|m| m.pages.len() as u64).collect();
        // the length each region was made with: it does not follow the VMO's size
        let reglen: Vec<u64> = sizes.clone();
        for step in 0..600 {
            let ctx = format!("seed {seed} step {step}");
            let v = rng.below(3) as usize;
            let (id, base) = (ids[v], BASES[v]);
            let size = sizes[v];
            match rng.below(7) {
                0 if rng.below(2) == 0 => {
                    // T307 B (V2): write several pages while the machine has only a few frames left: done whole, or refused (NO_MEMORY) with
                    // nothing changed (the frames here; the bytes, the committed pages and the ledger in the checks below)
                    let first = rng.below(size);
                    let n = 1 + rng.below(size - first);
                    let val = 1 + rng.below(250) as u8;
                    let mut held = vec![];
                    let free = rng.below(3) as usize;
                    while mm.db.free_count() > free {
                        held.push(mm.db.alloc().unwrap());
                    }
                    let data = vec![val; (n * PAGE) as usize];
                    match vmos.write(&mut mm, &mut jobs, id.id, first * PAGE, &data) {
                        Ok(()) => {
                            for p in first..first + n {
                                models[v].pages[p as usize] = Some(val);
                            }
                        }
                        Err(kcore::aspace::VmoError::NoMemory) => {
                            assert_eq!(
                                mm.db.free_count(),
                                free,
                                "{ctx}: a refused write kept a frame"
                            )
                        }
                        Err(e) => panic!("{ctx}: write {e:?}"),
                    }
                    for pfn in held {
                        mm.db.dec(pfn).unwrap();
                    }
                }
                0 | 1 => {
                    // write a byte to a page
                    let p = rng.below(size);
                    let val = 1 + rng.below(250) as u8;
                    vmos.write(&mut mm, &mut jobs, id.id, p * PAGE, &[val])
                        .unwrap();
                    models[v].pages[p as usize] = Some(val);
                }
                2 => {
                    // touch through an address space: the fault commits and maps a zero page
                    let mut p = rng.below(size.min(reglen[v]));
                    let mut ai = rng.below(2) as usize;
                    let mut va = base + p * PAGE;
                    // sometimes through the offset mapping (space 0, VMO page 1 and up)
                    if let Some(&(_, ob, on)) = offset_maps.iter().find(|m| m.0 == v) {
                        if rng.below(2) == 0 && size > 1 && on > 0 {
                            p = 1 + rng.below((size - 1).min(on));
                            ai = 0;
                            va = ob + (p - 1) * PAGE;
                        }
                    }
                    let r = asp[ai].handle_fault(&mut mm, &mut vmos, &mut jobs, va, Access::Read);
                    assert!(r.is_ok(), "{ctx}: touch {r:?}");
                    if models[v].pages[p as usize].is_none() {
                        models[v].pages[p as usize] = Some(0); // committed, reads zero
                    }
                }
                3 | 4 => {
                    // decommit a range: unmap it everywhere first (the caller's duty), then give the pages back
                    let first = rng.below(size);
                    let n = 1 + rng.below(size - first);
                    for a in asp.iter_mut() {
                        a.unmap_vmo_pages(&mut mm, id, first, n);
                    }
                    vmos.decommit(&mut mm, &mut jobs, id.id, first, n).unwrap();
                    for p in first..first + n {
                        models[v].pages[p as usize] = None;
                        // (only inside the base region: past its end the address belongs to the offset mapping, checked below)
                        for a in asp.iter().filter(|_| p < reglen[v]) {
                            assert!(
                                a.table().translate(&mm, base + p * PAGE).is_none(),
                                "{ctx}: a decommitted page is still mapped"
                            );
                        }
                    }
                }
                5 => {
                    // resize
                    let new = 1 + rng.below(MAXP);
                    if new < size {
                        for a in asp.iter_mut() {
                            a.unmap_vmo_pages(&mut mm, id, new, size - new);
                        }
                    }
                    vmos.set_size(&mut mm, &mut jobs, id.id, new).unwrap();
                    models[v].pages.resize(new as usize, None);
                    sizes[v] = new;
                    // a touch past the new end, inside the mapping (which kept its length), is refused and maps nothing
                    if new < reglen[v] {
                        let p = new + rng.below(reglen[v] - new);
                        let r = asp[0].handle_fault(
                            &mut mm,
                            &mut vmos,
                            &mut jobs,
                            base + p * PAGE,
                            Access::Read,
                        );
                        assert_eq!(
                            r,
                            Err(FaultError::NoRegion),
                            "{ctx}: a page past the end was served"
                        );
                        assert!(asp[0].table().translate(&mm, base + p * PAGE).is_none());
                    }
                }
                _ => {
                    // a non-resizable VMO refuses to resize (checked on a fresh one)
                    let plain = vmos.create(&mut jobs, 2).id;
                    assert_eq!(
                        vmos.set_size(&mut mm, &mut jobs, plain, 4),
                        Err(kcore::aspace::VmoError::NotResizable)
                    );
                    vmos.release(&mut mm, &mut jobs, plain).unwrap();
                }
            }
            // after every step: the bytes, the ledger
            let mut committed = 0u64;
            for (i, m) in models.iter().enumerate() {
                for (p, expect) in m.pages.iter().enumerate() {
                    let got = read_page(&mut mm, &mut vmos, ids[i].id, p as u64);
                    assert_eq!(got, expect.unwrap_or(0), "{ctx}: vmo {i} page {p}");
                    if expect.is_some() {
                        committed += 1;
                    }
                }
                assert_eq!(
                    vmos.committed_pages(ids[i].id),
                    Some(m.pages.iter().filter(|x| x.is_some()).count() as u64),
                    "{ctx}"
                );
            }
            // ML1: the two spaces' regions are exactly the VMOs' lists of mappings
            vmos.audit_maps(&asp.iter().collect::<Vec<_>>())
                .unwrap_or_else(|e| panic!("{ctx}: {e}"));
            // (OD192) the ledger is what the VMOs were charged: their whole sizes, whatever is committed; a touch charges nothing more
            let sizes: u64 = ids.iter().map(|&id| vmos.pages(id.id).unwrap()).sum();
            assert_eq!(
                jobs.usage(job).unwrap().get(Resource::Pages),
                sizes,
                "{ctx}: the ledger is the sizes of the VMOs"
            );
            assert_eq!(
                jobs.usage(job).unwrap().get(Resource::Pages),
                vmos.charged_pages(),
                "{ctx}: and the charges the VMOs hold"
            );
            assert!(
                committed <= sizes,
                "{ctx}: frames held pass what is charged"
            );
            // T249: the index is charged exactly: one leaf of kernel bytes per leaf it holds
            assert_eq!(
                jobs.usage(job).unwrap().get(Resource::KernelBytes),
                vmos.index_bytes_of_job(job),
                "{ctx}: the ledger holds the index leaves"
            );
            // every translation is the VMO's own frame (no stale mapping), and each frame's count is the VMO's reference plus its mappings
            let mut mappers: std::collections::BTreeMap<u64, u64> = Default::default();
            for (ai, a) in asp.iter().enumerate() {
                for (i, &base) in BASES.iter().enumerate() {
                    for p in 0..reglen[i] {
                        if let Some(t) = a.table().translate(&mm, base + p * PAGE) {
                            assert_eq!(
                                Some(t.pfn),
                                vmos.frame(ids[i].id, p),
                                "{ctx}: space {ai} vmo {i} page {p} maps a frame the VMO does not hold"
                            );
                            *mappers.entry(t.pfn).or_default() += 1;
                        }
                    }
                }
                if ai == 0 {
                    for &(i, base, n) in &offset_maps {
                        for p in 0..n {
                            if let Some(t) = a.table().translate(&mm, base + p * PAGE) {
                                assert_eq!(
                                    Some(t.pfn),
                                    vmos.frame(ids[i].id, p + 1),
                                    "{ctx}: the offset mapping of vmo {i} page {}",
                                    p + 1
                                );
                                *mappers.entry(t.pfn).or_default() += 1;
                            }
                        }
                    }
                }
            }
            for (&pfn, &n) in &mappers {
                assert_eq!(
                    mm.db.refs(pfn),
                    Some(1 + n as u32),
                    "{ctx}: frame {pfn}: the VMO's reference plus {n} mappings"
                );
            }
        }
        // everything back
        for &(_, base, _) in &offset_maps {
            asp[0]
                .unmap_region(&mut mm, &mut vmos, &mut jobs, base)
                .unwrap();
        }
        for (v, &base) in BASES.iter().enumerate() {
            for a in asp.iter_mut() {
                a.unmap_region(&mut mm, &mut vmos, &mut jobs, base).unwrap();
            }
            vmos.release(&mut mm, &mut jobs, ids[v].id).unwrap();
        }
        for a in asp {
            a.destroy(&mut mm, &mut vmos, &mut jobs);
        }
        assert_eq!(
            mm.db.free_count(),
            total,
            "seed {seed}: no frame lost (tables were {tables})"
        );
        assert_eq!(
            jobs.usage(job).unwrap().get(Resource::Pages),
            0,
            "seed {seed}: every VMO's charge went back"
        );
        assert_eq!(
            jobs.usage(job).unwrap().get(Resource::KernelBytes),
            0,
            "seed {seed}: every leaf was credited"
        );
        mm.db.audit().unwrap();
    }
}

/// One VMO of the seals model: its seals as the model keeps them, and the bytes it showed when WRITE was sealed.
struct Sealed {
    id: u64,
    seals: u64,
    frozen: Option<Vec<u8>>,
}

fn page_bytes(mm: &mut Mm<FakeMem>, vmos: &mut Vmos, id: u64, pages: u64) -> Vec<u8> {
    let mut b = vec![0u8; (pages * PAGE) as usize];
    vmos.read(mm, id, 0, &mut b).unwrap();
    b
}

/// DSC4 (OD428): random seals on a family (a resizable root `R0` with a PRIVATE child `C`, and a second root `R1` that a writable mapping comes and goes on), against what the seals
/// promise: **no byte seen through a VMO sealed against writes ever changes** (whoever writes, decommits or supplies, and whatever the other VMOs of the family do), its size moves only as
/// SHRINK and GROW allow, seals never come off, and each operation is refused exactly when the model says: a write, a commit, a decommit and a supply's hold by WRITE; a resize by SHRINK or
/// GROW; `WRITE` by a writable mapping (BAD_STATE) or, for the child, by a parent not sealed itself; every seal once SEAL is set. Nothing changes on a refusal.
#[test]
fn seals_hold_against_a_byte_level_model() {
    use abi::vmo_seals::{GROW, SEAL, SHRINK, WRITE};
    for seed in 1..=30u64 {
        let mut rng = Rng::new(0x5ea1 + seed);
        let mut mm = Mm {
            db: FrameDb::new(3000, 600),
            mem: FakeMem::default(),
        };
        let mut vmos = Vmos::new();
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let r0 = vmos
            .create_in(&mut jobs, 6, job, vmos.host_uids(1))
            .unwrap();
        vmos.set_resizable(r0.id);
        let r1 = vmos
            .create_in(&mut jobs, 6, job, vmos.host_uids(1))
            .unwrap();
        vmos.set_resizable(r1.id);
        vmos.reserve_n(2).unwrap();
        let c = vmos
            .child_prepare_as(
                &mut jobs,
                r0.id,
                0,
                6,
                job,
                ChildMode::Private,
                true,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, c.id, r0.id, 0, 6, ChildMode::Private);
        let mut m = [
            Sealed {
                id: r0.id,
                seals: 0,
                frozen: None,
            },
            Sealed {
                id: r1.id,
                seals: 0,
                frozen: None,
            },
            Sealed {
                id: c.id,
                seals: 0,
                frozen: None,
            },
        ];
        // (the second root is the one a writable mapping of the whole VMO comes and goes on)
        let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        let mut mapped = false;
        let mut size = [6u64, 6, 6];
        // (the size when SHRINK, and when GROW, was first sealed: the size may not pass it)
        let mut floor = [None::<u64>; 3];
        let mut ceiling = [None::<u64>; 3];
        for step in 0..300 {
            let ctx = format!("seed {seed} step {step}");
            let v = rng.below(3) as usize;
            let id = m[v].id;
            let held = |i: usize| mapped && i == 1;
            match rng.below(9) {
                0 | 1 => {
                    // a write of a byte in a random page: refused exactly when WRITE is sealed
                    let off = rng.below(size[v]) * PAGE + rng.below(PAGE);
                    let r = vmos.write(&mut mm, &mut jobs, id, off, &[1 + rng.below(250) as u8]);
                    if m[v].seals & WRITE != 0 {
                        assert_eq!(r, Err(VmoError::Sealed), "{ctx}: a write of a sealed VMO");
                    } else {
                        r.unwrap_or_else(|e| panic!("{ctx}: write {e:?}"));
                    }
                }
                2 if !held(v) => {
                    let first = rng.below(size[v]);
                    let n = 1 + rng.below(size[v] - first);
                    let r = vmos.decommit(&mut mm, &mut jobs, id, first, n);
                    if m[v].seals & WRITE != 0 {
                        assert_eq!(
                            r,
                            Err(VmoError::Sealed),
                            "{ctx}: a decommit counts as a write"
                        );
                    } else {
                        r.unwrap_or_else(|e| panic!("{ctx}: decommit {e:?}"));
                    }
                }
                3 => {
                    let first = rng.below(size[v]);
                    let n = 1 + rng.below(size[v] - first);
                    let r = vmos.commit(&mut mm, &mut jobs, id, first, n);
                    if m[v].seals & WRITE != 0 {
                        assert_eq!(
                            r,
                            Err(VmoError::Sealed),
                            "{ctx}: a commit counts as a write"
                        );
                    } else {
                        r.unwrap_or_else(|e| panic!("{ctx}: commit {e:?}"));
                    }
                }
                4 if v != 2 && !held(v) => {
                    let new = 1 + rng.below(MAXP);
                    let r = vmos.set_size(&mut mm, &mut jobs, id, new);
                    let barred = new < size[v] && m[v].seals & SHRINK != 0
                        || new > size[v] && m[v].seals & GROW != 0;
                    if barred {
                        assert_eq!(r, Err(VmoError::Sealed), "{ctx}: a resize the seals refuse");
                    } else if v == 0 && new < size[v] {
                        assert_eq!(r, Err(VmoError::HasChildren), "{ctx}: the root has a child");
                    } else {
                        r.unwrap_or_else(|e| panic!("{ctx}: set_size {e:?}"));
                        size[v] = new;
                    }
                }
                5 => {
                    // a supply takes its source's pages: refused by WRITE; an unsealed source with its pages committed is held, and the hold ends
                    let n = 1 + rng.below(size[v]);
                    match vmos.supply_hold(id, 0, n) {
                        Err(VmoError::Sealed) => {
                            assert!(
                                m[v].seals & WRITE != 0,
                                "{ctx}: refused as sealed, and it is not"
                            )
                        }
                        Ok(()) => {
                            assert!(
                                m[v].seals & WRITE == 0,
                                "{ctx}: a sealed VMO was held as a supply's source"
                            );
                            vmos.supply_end(id);
                        }
                        Err(VmoError::NotSuppliable) => assert!(m[v].seals & WRITE == 0, "{ctx}"),
                        Err(e) => panic!("{ctx}: supply_hold {e:?}"),
                    }
                }
                6 if v == 1 => {
                    // the writable mapping of the second root comes and goes
                    if mapped {
                        space
                            .unmap_region(&mut mm, &mut vmos, &mut jobs, BASES[0])
                            .unwrap();
                    } else if m[1].seals & WRITE == 0 {
                        space
                            .map_region(&mut vmos, BASES[0], size[1], r1, 0, Perms::RW)
                            .unwrap();
                    } else {
                        continue;
                    }
                    mapped = !mapped;
                }
                _ => {
                    // seal: random bits (SEAL rarely, so that the family is not shut at once)
                    let mut bits = rng.below(8);
                    if rng.below(8) == 0 {
                        bits |= SEAL;
                    }
                    let before = vmos.seals(id);
                    let r = vmos.seal(id, bits);
                    let want = if m[v].seals & SEAL != 0 {
                        Err(VmoError::Sealed)
                    } else if bits & WRITE != 0 && m[v].seals & WRITE == 0 && held(v) {
                        Err(VmoError::Mapped)
                    } else if bits & WRITE != 0
                        && m[v].seals & WRITE == 0
                        && v == 2
                        && m[0].seals & WRITE == 0
                    {
                        Err(VmoError::ParentOpen)
                    } else {
                        Ok(())
                    };
                    assert_eq!(
                        r, want,
                        "{ctx}: seal {bits:#x} of vmo {v} (had {:#x})",
                        m[v].seals
                    );
                    if r.is_ok() {
                        m[v].seals |= bits;
                        if bits & SHRINK != 0 {
                            floor[v].get_or_insert(size[v]);
                        }
                        if bits & GROW != 0 {
                            ceiling[v].get_or_insert(size[v]);
                        }
                        if bits & WRITE != 0 && m[v].frozen.is_none() {
                            m[v].frozen = Some(page_bytes(&mut mm, &mut vmos, id, size[v]));
                        }
                    } else {
                        assert_eq!(
                            u64::from(vmos.seals(id)),
                            u64::from(before),
                            "{ctx}: nothing changes on a refusal"
                        );
                    }
                }
            }
            // after every step: the seals are what the model says (they never come off), the sizes are where they allow, and no byte of a VMO sealed against writes moved
            for (i, e) in m.iter().enumerate() {
                assert_eq!(u64::from(vmos.seals(e.id)), e.seals, "{ctx}: vmo {i}");
                assert_eq!(vmos.pages(e.id), Some(size[i]), "{ctx}: vmo {i} size");
                if let Some(frozen) = &e.frozen {
                    let now = page_bytes(&mut mm, &mut vmos, e.id, size[i]);
                    let k = now.len().min(frozen.len());
                    assert!(
                        now[..k] == frozen[..k],
                        "{ctx}: a byte of vmo {i}, sealed against writes, changed"
                    );
                }
                if let Some(f) = floor[i] {
                    assert!(size[i] >= f, "{ctx}: vmo {i} shrank under SHRINK");
                }
                if let Some(c) = ceiling[i] {
                    assert!(size[i] <= c, "{ctx}: vmo {i} grew under GROW");
                }
            }
        }
        if mapped {
            space
                .unmap_region(&mut mm, &mut vmos, &mut jobs, BASES[0])
                .unwrap();
        }
        space.destroy(&mut mm, &mut vmos, &mut jobs);
    }
}
