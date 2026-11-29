//! T82: the trap path's lock-free walk (`PageTable::translate_unlocked`, reads of the physical memory only, no `Mm`) against the locked
//! walk the rest of the kernel uses (`PageTable::translate`) and against a reference model of what was mapped, over random tables of 4 KiB
//! pages, 2 MiB and 1 GiB leaves, unmaps (which free tables) and permission changes, in both formats; then over the same tables with
//! random words written into their entries (what a walk racing an edit could read: the two walks must still agree, entry for entry).
mod common;
use common::{FakeMem, Rng, TestFmt48, SEEDS, STEPS};
use kcore::frame::FrameDb;
use kcore::pagetable::{PageTable, PageTableFormat, Perms, Sv39};
use kcore::Mm;
use std::collections::BTreeMap;

fn perms(rng: &mut Rng) -> Perms {
    match rng.below(4) {
        0 => Perms::R,
        1 => Perms::RW,
        2 => Perms::RX,
        _ => Perms::RW.user(),
    }
}

/// An address from a few chosen indices per level, so tables are shared and huge leaves overlap small ones.
fn address<F: PageTableFormat>(rng: &mut Rng) -> u64 {
    let top = rng.below(3) * 200 + rng.below(2);
    let (i2, i1, i0) = (rng.below(2), rng.below(3), rng.below(4));
    let mut va = (i2 << 30) | (i1 << 21) | (i0 << 12) | rng.below(4096);
    va |= top << (12 + 9 * (F::LEVELS - 1));
    F::extend(va)
}

/// The reference model's answer for `va`: the leaf covering it (4 KiB, 2 MiB or 1 GiB), if any.
fn model_lookup(model: &BTreeMap<(u64, u32), (u64, Perms)>, va: u64) -> Option<(u64, Perms)> {
    (0..3u32).find_map(|level| {
        let span = 4096u64 << (9 * level);
        let base = va & !(span - 1);
        model
            .get(&(base, level))
            .map(|&(pfn, p)| (pfn + ((va - base) >> 12), p))
    })
}

#[test]
fn the_unlocked_walk_agrees_with_translate_sv39() {
    walk_model::<Sv39>();
}

#[test]
fn the_unlocked_walk_agrees_with_translate_testfmt48() {
    walk_model::<TestFmt48>();
}

fn walk_model<F: PageTableFormat>() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed ^ 0x82);
        let mut mm = Mm {
            db: FrameDb::new(1 << 20, 4000),
            mem: FakeMem::default(),
        };
        let mut pt = PageTable::<F>::create(&mut mm).expect("a root");
        // (va of the leaf's base, level) -> (first frame, permissions)
        let mut model: BTreeMap<(u64, u32), (u64, Perms)> = BTreeMap::new();
        let mut probes: Vec<u64> = Vec::new();
        for step in 0..STEPS {
            let va = address::<F>(&mut rng);
            probes.push(va);
            match rng.below(10) {
                0..=4 => {
                    let page = va & !0xfff;
                    let pfn = 1000 + rng.below(1 << 18);
                    let p = perms(&mut rng);
                    if pt.map(&mut mm, page, pfn, p).is_ok() {
                        model.insert((page, 0), (pfn, p));
                    }
                }
                5 => {
                    let level = 1 + rng.below(2) as u32;
                    let span = 4096u64 << (9 * level);
                    let base = va & !(span - 1);
                    let pfn = (1 + rng.below(4)) << (9 * level);
                    let p = perms(&mut rng);
                    if pt.map_large(&mut mm, base, pfn, level, p).is_ok() {
                        model.insert((base, level), (pfn, p));
                    }
                }
                6..=7 => {
                    let page = va & !0xfff;
                    if pt.unmap(&mut mm, page).is_some() {
                        model.remove(&(page, 0));
                    }
                }
                _ => {
                    let page = va & !0xfff;
                    let p = perms(&mut rng);
                    if pt.protect(&mut mm, page, p).is_some() {
                        if let Some(e) = model.get_mut(&(page, 0)) {
                            e.1 = p;
                        }
                    }
                }
            }
            // every address seen so far, a fresh one and a non-canonical one
            let fresh = address::<F>(&mut rng);
            for &a in probes.iter().chain([fresh, 1u64 << 62].iter()) {
                let locked = pt.translate(&mm, a);
                let unlocked = pt.translate_unlocked(&mm.mem, a);
                assert_eq!(unlocked, locked, "seed {seed} step {step} va {a:#x}");
                let want = model_lookup(&model, a);
                assert_eq!(
                    unlocked.map(|t| (t.pfn, t.perms)),
                    want,
                    "seed {seed} step {step} va {a:#x}: the model"
                );
            }
        }
        // a walk racing an edit reads some entry, old or new or (with a table freed under it) anything: write random words into the
        // tables' entries and the two walks still agree on every address (neither follows more than the entries it reads)
        let mut tables: Vec<u64> = Vec::new();
        let mut frontier = vec![pt.root()];
        while let Some(t) = frontier.pop() {
            tables.push(t);
            for i in 0..512u64 {
                let pte = kcore::pagetable::PhysMem::read_u64(&mm.mem, (t << 12) + i * 8);
                if F::is_valid(pte)
                    && !F::is_leaf(pte, 0)
                    && !tables.contains(&F::pfn_of(pte))
                    && tables.len() < 64
                {
                    frontier.push(F::pfn_of(pte));
                }
            }
        }
        for _ in 0..200 {
            let t = tables[rng.below(tables.len() as u64) as usize];
            let slot = (t << 12) + rng.below(512) * 8;
            let word = match rng.below(3) {
                0 => rng.next(),
                1 => F::table_entry(tables[rng.below(tables.len() as u64) as usize]),
                _ => 0,
            };
            kcore::pagetable::PhysMem::write_u64(&mut mm.mem, slot, word);
        }
        for &a in &probes {
            assert_eq!(
                pt.translate_unlocked(&mm.mem, a),
                pt.translate(&mm, a),
                "seed {seed} va {a:#x}, entries scribbled"
            );
        }
    }
}
