//! T305 A: the free list of the VMO table (threaded through the free slots) against a reference model. Random makes and frees: no slot is handed
//! out twice (no two live VMOs share a slot), a freed slot is reused before the table grows, and a slot retired at the end of its 32-bit generation
//! (CNT1) is never handed out again.
mod common;
use common::FakeMem;
use kcore::aspace::Vmos;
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

fn run(seed: u64, first_gen: u32, steps: usize) {
    let mut mm = Mm {
        db: FrameDb::new(64, 4),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut vmos = Vmos::new();
    vmos.set_first_generation(first_gen);
    let mut rng = Rng(seed);
    // the reference: live slot -> id; the free slots; the retired slots; the table's size
    let mut live: BTreeMap<u64, u64> = BTreeMap::new();
    let mut free: BTreeSet<u64> = BTreeSet::new();
    let mut retired: BTreeSet<u64> = BTreeSet::new();
    let mut table = 0u64;
    for step in 0..steps {
        let make = live.is_empty() || rng.below(5) < 3;
        if make {
            vmos.reserve_one().unwrap();
            let id = vmos.create(&mut jobs, 1);
            let s = slot(id);
            assert!(
                !live.contains_key(&s),
                "seed {seed:#x} step {step}: slot {s} handed out twice"
            );
            assert!(
                !retired.contains(&s),
                "seed {seed:#x} step {step}: retired slot {s} reused"
            );
            if s == table {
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
            live.insert(s, id);
        } else {
            let k = *live.keys().nth(rng.below(live.len())).unwrap();
            let id = live.remove(&k).unwrap();
            vmos.release(&mut mm, &mut jobs, id).unwrap();
            assert!(
                !vmos.exists(id),
                "seed {seed:#x} step {step}: the id of a freed VMO is invalid"
            );
            if id >> 32 == u64::from(u32::MAX) {
                retired.insert(k);
            } else {
                free.insert(k);
            }
        }
        assert_eq!(vmos.count(), live.len());
    }
    for (_, id) in live {
        assert!(vmos.exists(id));
        vmos.release(&mut mm, &mut jobs, id).unwrap();
    }
    assert_eq!(vmos.count(), 0);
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
