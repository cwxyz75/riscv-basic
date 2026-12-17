//! T305 A: the free list of the VMO table (threaded through the free slots) against a reference model. Random makes and frees: no slot is handed
//! out twice (no two live VMOs share a slot), a freed slot is reused before the table grows, and a slot retired at the end of its 32-bit generation
//! (CNT1) is never handed out again. Large VMOs go through the dying list (their slot is freed by `drain_dying`, not by the release): such a
//! slot is never handed out before a drain has run, nor ever when it is retired.
mod common;
use common::FakeMem;
use kcore::aspace::{Vmos, RANGE_STEP};
use kcore::frame::FrameDb;
use kcore::job::Jobs;
use kcore::Mm;
use std::collections::{BTreeMap, BTreeSet};

/// A small deterministic generator (xorshift64*), so that a failure names its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// The slot an id names (`(generation << 32) | (index + 1)`).
fn slot(id: u64) -> u64 {
    (id & 0xffff_ffff) - 1
}

/// Pages of a large VMO: more than a batch, so its last release puts it on the dying list (`drain_dying` frees its slot later).
const BIG: u64 = RANGE_STEP as u64 + 16;

fn run(seed: u64, first_gen: u32, steps: usize) {
    let mut mm = Mm {
        db: FrameDb::new(6000, 3000),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut vmos = Vmos::new();
    vmos.set_first_generation(first_gen);
    let mut rng = Rng(seed);
    // the reference: live slot -> (id, large); the free slots; the retired slots; the dying slots (-> retired at the end, and whether a drain has
    // run since it was stashed: only then may its slot be free again); every id ever handed out; the table's size
    let mut live: BTreeMap<u64, (u64, bool)> = BTreeMap::new();
    let mut free: BTreeSet<u64> = BTreeSet::new();
    let mut retired: BTreeSet<u64> = BTreeSet::new();
    let mut dying: BTreeMap<u64, (bool, bool)> = BTreeMap::new();
    let mut ids: BTreeSet<u64> = BTreeSet::new();
    let mut table = 0u64;
    let mut stashed = 0u32;
    for step in 0..steps {
        let roll = rng.below(20);
        if roll == 0 && !dying.is_empty() {
            // a drain of one batch: any dying slot may have been freed by it; when nothing is left, all were
            let more = vmos.drain_dying(&mut mm, &mut jobs, rng.below(2 * RANGE_STEP) + 1);
            if more {
                for d in dying.values_mut() {
                    d.1 = true;
                }
            } else {
                for (s, (retire, _)) in core::mem::take(&mut dying) {
                    if retire {
                        retired.insert(s);
                    } else {
                        free.insert(s);
                    }
                }
            }
            continue;
        }
        let make = live.is_empty() || roll < 12;
        if make {
            // (at most 8 large VMOs hold frames at once, live or dying: 8 * BIG is well inside the frames)
            let large =
                live.values().filter(|v| v.1).count() + dying.len() < 8 && rng.below(4) == 0;
            vmos.reserve_one().unwrap();
            let id = vmos.create(&mut jobs, if large { BIG } else { 1 }).id;
            if large {
                vmos.commit(&mut mm, &mut jobs, id, 0, BIG).unwrap();
            }
            assert!(
                ids.insert(id),
                "seed {seed:#x} step {step}: id {id:#x} handed out twice"
            );
            let s = slot(id);
            assert!(
                !live.contains_key(&s),
                "seed {seed:#x} step {step}: slot {s} handed out twice"
            );
            assert!(
                !retired.contains(&s),
                "seed {seed:#x} step {step}: retired slot {s} reused"
            );
            if let Some((retire, drained)) = dying.remove(&s) {
                assert!(
                    drained && !retire,
                    "seed {seed:#x} step {step}: slot {s} reused while its VMO is dying (retired: {retire})"
                );
            } else if s == table {
                assert!(
                    free.is_empty(),
                    "seed {seed:#x} step {step}: the table grew with {} slots free",
                    free.len()
                );
                table += 1;
            } else {
                assert!(
                    free.remove(&s),
                    "seed {seed:#x} step {step}: slot {s} was neither free nor new"
                );
            }
            live.insert(s, (id, large));
        } else {
            let k = *live.keys().nth(rng.below(live.len())).unwrap();
            let (id, large) = live.remove(&k).unwrap();
            vmos.release(&mut mm, &mut jobs, id).unwrap();
            assert!(
                !vmos.exists(id),
                "seed {seed:#x} step {step}: the id of a freed VMO is invalid"
            );
            let retire = id >> 32 == u64::from(u32::MAX);
            if large {
                dying.insert(k, (retire, false));
                stashed += 1;
            } else if retire {
                retired.insert(k);
            } else {
                free.insert(k);
            }
        }
        assert_eq!(vmos.count(), live.len());
    }
    for (_, (id, _)) in live {
        assert!(vmos.exists(id));
        vmos.release(&mut mm, &mut jobs, id).unwrap();
    }
    assert!(stashed > 0, "seed {seed:#x}: the dying list was reached");
    while vmos.drain_dying(&mut mm, &mut jobs, RANGE_STEP) {}
    assert_eq!(vmos.count(), 0);
    assert_eq!(
        mm.db.free_count(),
        3000,
        "seed {seed:#x}: every frame is back"
    );
}

#[test]
fn no_slot_twice_and_freed_slots_reused_first() {
    for seed in 1..=16u64 {
        run(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), 0, 4000);
    }
}

#[test]
fn a_retired_slot_is_never_handed_out_again() {
    // generations start three short of the end: a slot retires after its fourth VMO, so most slots retire in the run
    for seed in 1..=16u64 {
        run(seed.wrapping_mul(0xbf58_476d_1ce4_e5b9), u32::MAX - 3, 4000);
    }
}
