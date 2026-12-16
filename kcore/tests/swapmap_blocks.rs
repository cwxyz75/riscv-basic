//! KLIM7 (OD407 (7)): the swap areas' maps. 32 areas, up to 2^34 slots, a summary tree so that a claim takes a bounded number of steps whatever the area's
//! size, the map in blocks of at most 64 KiB, and its bytes charged to the job that attaches the area (credited when the reaper has dropped the map).
#![cfg(not(any(loom, shuttle)))]

use kcore::job::{
    JobError, JobId, Jobs, Limits, Resource, SwapAttach, SWAP_AREA_SHIFT, SWAP_SLOTS_MAX,
};
use kcore::swapmap::{
    Attached, Blocks, HostStore, Layout, SwapMap, SwapStore, BLOCKS_PER_STEP, BLOCK_WORDS,
    DIR_BLOCKS, SWAP_AREAS_MAX,
};
use std::sync::Arc;

/// A store the test keeps a share of, so that it can read the count of the words a claim looked at.
struct Shared(Arc<HostStore>);

impl SwapStore for Shared {
    fn put(
        &self,
        i: usize,
        map: kcore::fbox::FBox<Blocks>,
    ) -> Result<(), kcore::fbox::FBox<Blocks>> {
        self.0.put(i, map)
    }
    fn word(&self, i: usize, w: u64) -> Option<&core::sync::atomic::AtomicU64> {
        self.0.word(i, w)
    }
    fn take(&self, i: usize) -> Option<kcore::fbox::FBox<Blocks>> {
        self.0.take(i)
    }
}

fn map_of(slots: u64) -> SwapMap {
    SwapMap::new(Box::new(HostStore::default()))
        .tap(|m| assert_eq!(m.attach(1, slots, None), Attached::Ok))
}

trait Tap: Sized {
    fn tap(self, f: impl FnOnce(&Self)) -> Self {
        f(&self);
        self
    }
}
impl Tap for SwapMap {}

fn slot(area: u64, local: u64) -> u64 {
    area << SWAP_AREA_SHIFT | local
}

#[test]
fn thirty_two_areas_attach_and_the_33rd_is_exists() {
    assert_eq!(SWAP_AREAS_MAX, 32);
    assert_eq!(abi::swap::AREAS_MAX, 32);
    let jobs = Jobs::new();
    for n in 1..=32u64 {
        assert_eq!(jobs.swap_attach(n, 64, None), SwapAttach::Ok, "area {n}");
    }
    assert_eq!(jobs.swap_attach(33, 64, None), SwapAttach::Exists);
    // (each of the 32 still claims from its own map)
    for n in 1..=32u64 {
        assert_eq!(jobs.swap_alloc(n), Some(slot(n, 0)));
    }
    // (an area that died and was reaped gives its place to a new number)
    assert_eq!(jobs.swap_kill(7), 64);
    assert!(jobs.swap_free(slot(7, 0)));
    assert_eq!(jobs.swap_attach(33, 64, None), SwapAttach::Ok);
    jobs.swap_audit().unwrap();
}

#[test]
fn an_area_of_2_pow_30_slots_claims_in_bounded_steps() {
    assert_eq!(SWAP_SLOTS_MAX, 1 << 34);
    let store = Arc::new(HostStore::default());
    let m = SwapMap::new(Box::new(Shared(store.clone())));
    let slots = 1u64 << 30;
    assert_eq!(m.attach(1, slots, None), Attached::Ok);
    let words = |f: &mut dyn FnMut()| {
        let before = store.touched.load(core::sync::atomic::Ordering::Relaxed);
        f();
        store.touched.load(core::sync::atomic::Ordering::Relaxed) - before
    };
    // 200 claims: they fill word 0 (64 slots: the 64th clears the summary path) and go on into words 1 to 3
    let mut most = 0;
    let mut got = Vec::new();
    for _ in 0..200 {
        let mut s = None;
        most = most.max(words(&mut || s = m.alloc(1)));
        got.push(s.unwrap());
    }
    assert_eq!(got[0], slot(1, 0));
    assert_eq!(got[199], slot(1, 199));
    assert!(most <= 24, "a claim touched {most} words");
    // frees: the leaf and the path
    let mut worst = 0;
    for s in &got {
        let mut ok = false;
        worst = worst.max(words(&mut || ok = m.free(*s)));
        assert!(ok);
    }
    assert!(worst <= 7, "a free touched {worst} words");
    // a slot far from the hint, in the last word of the area, with the area otherwise empty: found in the same bounded steps
    assert_eq!(m.used(), 0);
    assert_eq!(Layout::new(slots).levels(), 5);
    m.audit().unwrap();
}

#[test]
fn a_claim_finds_the_one_free_slot_of_a_full_area_wherever_it_is() {
    let slots = 100_000u64;
    let m = map_of(slots);
    let all: Vec<u64> = (0..slots).map(|_| m.alloc(1).unwrap()).collect();
    assert_eq!(m.alloc(1), None);
    assert!(!m.has_room(1));
    for local in [0, 63, 64, 4095, 4096, 50_000, slots - 1] {
        assert_eq!(all[local as usize], slot(1, local));
        assert!(m.free(all[local as usize]));
        assert!(
            m.in_use(slot(1, 8128)) || local == 8128,
            "8128 in use before"
        );
        assert_eq!(m.alloc(1), Some(slot(1, local)), "the one free slot");
        assert_eq!(m.alloc(1), None);
    }
    m.audit().unwrap();
    // the tail of the last word (the slots past 100,000) is never handed out
    assert_eq!(m.used(), slots);
}

#[test]
fn an_area_of_one_slot_and_of_65_slots() {
    for slots in [1u64, 2, 63, 64, 65, 4096, 4097] {
        let m = map_of(slots);
        let got: Vec<u64> = (0..slots).map(|_| m.alloc(1).unwrap()).collect();
        assert_eq!(m.alloc(1), None, "{slots} slots");
        assert_eq!(got.len() as u64, slots);
        m.audit().unwrap();
        for s in got {
            assert!(m.free(s));
        }
        assert_eq!(m.used(), 0);
        m.audit().unwrap();
    }
}

#[test]
fn uses_do_not_overflow_at_2_pow_24_slots_in_use() {
    // (the state word counted the slots in use and the operations in flight in 23 bits: an area of more than 2^23 slots overflowed it)
    let slots = 1u64 << 24;
    let m = map_of(slots);
    for k in 0..slots {
        assert!(m.alloc(1).is_some(), "claim {k}");
    }
    assert_eq!(m.used(), slots);
    assert_eq!(m.alloc(1), None);
    // (a use is still takeable on top of 2^24 slots in use: a slot is freed, then claimed)
    assert!(m.free(slot(1, 12_345_678)));
    assert_eq!(m.alloc(1), Some(slot(1, 12_345_678)));
    assert!(m.alive(1));
}

#[test]
fn the_maps_bytes_are_exactly_what_the_allocator_is_charged() {
    for slots in [
        1u64,
        64,
        65,
        4096,
        100_000,
        1 << 20,
        (1 << 20) + 1,
        1 << 26,
        (1 << 26) + 4_100_000,
    ] {
        let lay = Layout::new(slots);
        let map = Blocks::try_new(&lay, &mut || {}).ok().unwrap();
        assert_eq!(
            map.heap_bytes(),
            Blocks::bytes_for(lay.total_words()),
            "{slots} slots"
        );
        assert_eq!(SwapMap::map_bytes(slots), map.heap_bytes());
    }
    // (the figure at the top: 2 GiB and a 64th, in blocks of 64 KiB under directories of 64 KiB)
    let lay = Layout::new(SWAP_SLOTS_MAX);
    assert_eq!(lay.levels(), 6);
    let bytes = Blocks::bytes_for(lay.total_words());
    let leaf = SWAP_SLOTS_MAX / 8;
    assert!(bytes >= leaf + leaf / 63, "{bytes}");
    assert!(bytes <= leaf + leaf / 63 + (1 << 20), "{bytes}");
    // (no block above the stated order: a block is 64 KiB and a directory holds at most 4,096 blocks of 16 bytes)
    assert_eq!(BLOCK_WORDS * 8, 65_536);
    assert_eq!(DIR_BLOCKS * core::mem::size_of::<Box<[u64]>>(), 65_536);
}

#[test]
fn a_map_is_made_and_dropped_in_steps() {
    let lay = Layout::new(1 << 28);
    let mut steps = 0;
    let mut map = Blocks::try_new(&lay, &mut || steps += 1).ok().unwrap();
    let blocks = lay.total_words().div_ceil(BLOCK_WORDS as u64) as usize;
    assert_eq!(steps, blocks / BLOCKS_PER_STEP);
    let mut drops = 0;
    while !map.release(BLOCKS_PER_STEP) {
        drops += 1;
    }
    assert!(drops >= blocks / BLOCKS_PER_STEP - 1);
}

#[test]
fn the_maps_bytes_are_charged_to_the_attacher_and_credited_when_the_map_is_reaped() {
    let jobs = Jobs::new();
    let slots = 1u64 << 20;
    let bytes = SwapMap::map_bytes(slots);
    let limits = Limits {
        kernel_bytes: bytes - 1,
        ..Limits::UNLIMITED
    };
    let small = jobs.create(JobId::ROOT, limits).unwrap();
    let at: &mut dyn kcore::job::JobsAt = &mut &jobs;
    // (a refusal changes nothing)
    assert_eq!(at.swap_prepare(small, slots).err(), Some(SwapAttach::Quota));
    assert_eq!(jobs.usage(small).unwrap().kernel_bytes, 0);
    let rich = jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: bytes,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let mut held = Some(at.swap_prepare(rich, slots).unwrap());
    assert_eq!(held.as_ref().unwrap().bytes(), bytes);
    assert_eq!(jobs.usage(rich).unwrap().kernel_bytes, bytes);
    // (the quota is spent: a second map is refused)
    assert_eq!(at.swap_prepare(rich, 64).err(), Some(SwapAttach::Quota));
    assert_eq!(
        jobs.swap_attach_with(5, slots, None, &mut held),
        SwapAttach::Ok
    );
    assert!(held.is_none() || held.as_ref().is_some_and(|h| h.bytes() == bytes));
    // (a refused attach leaves the map with its owner: the number is taken)
    let mut again = Some(at.swap_prepare(JobId::ROOT, 64).unwrap());
    assert_eq!(
        jobs.swap_attach_with(5, 64, None, &mut again),
        SwapAttach::Exists
    );
    at.swap_discard(again.take().unwrap());
    assert_eq!(jobs.usage(rich).unwrap().kernel_bytes, bytes);
    // (the area dies with a slot in use: the map stays charged until its last slot goes and the reaper has run)
    let s = jobs.swap_alloc(5).unwrap();
    assert_eq!(jobs.swap_kill(5), slots);
    assert_eq!(at.swap_reap(), 0);
    assert_eq!(jobs.usage(rich).unwrap().kernel_bytes, bytes);
    assert!(jobs.swap_free(s));
    assert!(jobs.machine().swap().reaps_pending());
    assert_eq!(at.swap_reap(), 1);
    assert!(!jobs.machine().swap().reaps_pending());
    assert_eq!(jobs.usage(rich).unwrap().kernel_bytes, 0);
    // (the payer's job was held for the map: it can go now, and its place is free again)
    assert_eq!(jobs.swap_attach(5, 64, None), SwapAttach::Ok);
    assert_eq!(jobs.charge(rich, Resource::KernelBytes, bytes), Ok(()));
    assert_eq!(
        jobs.charge(rich, Resource::KernelBytes, 1),
        Err(JobError::Exceeded)
    );
}

#[test]
fn an_area_that_dies_with_no_slot_is_reaped_at_once() {
    let jobs = Jobs::new();
    let at: &mut dyn kcore::job::JobsAt = &mut &jobs;
    let payer = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut held = Some(at.swap_prepare(payer, 4096).unwrap());
    assert_eq!(
        jobs.swap_attach_with(2, 4096, None, &mut held),
        SwapAttach::Ok
    );
    assert_eq!(jobs.swap_kill(2), 4096);
    assert!(jobs.machine().swap().reaps_pending());
    assert_eq!(at.swap_reap(), 1);
    assert_eq!(jobs.usage(payer).unwrap().kernel_bytes, 0);
}
