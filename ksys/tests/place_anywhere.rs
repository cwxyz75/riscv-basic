//! `place_anywhere` (MM7, HD2: ANYWHERE mappings, a static-PIE image, the system library) stays inside the mapping arena
//! `[MAP_ARENA_BASE, STACK_ARENA_BASE)` whatever the random draw and however full the arena is: one of the placers behind the promise that nothing
//! the kernel places lands above the stack arena, where the boot suite keeps its fixed-address mappings (T272). (`thread_spawn`'s stacks staying in
//! the stack arena is pinned by `spawn_calls.rs`; the loader's main stack is kernel code, `kernel/src/user/loader.rs`.)
use abi::user::{
    ANYWHERE_STACK_GAP_PAGES, MAP_ARENA_BASE, STACK_ARENA_BASE, STACK_ARENA_END,
    STACK_RESERVE_PAGES, STACK_TOP, TOP,
};
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use ksys::place_anywhere;

mod common;
use common::FakeMem;

const PERMS: Perms = Perms {
    read: true,
    write: false,
    exec: false,
    user: true,
};

/// A small deterministic generator (xorshift), so each case is the same on every run.
struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn inside_the_arena(at: u64, bytes: u64) -> bool {
    at >= MAP_ARENA_BASE
        && at.is_multiple_of(4096)
        && at
            .checked_add(bytes)
            .is_some_and(|end| end <= STACK_ARENA_BASE)
}

#[test]
fn anywhere_placement_stays_inside_the_mapping_arena() {
    // (the window the suite uses is real: room above the stack arena, below the top of the user half)
    const {
        assert!(
            STACK_ARENA_END < TOP
                && MAP_ARENA_BASE < STACK_ARENA_BASE
                && STACK_ARENA_BASE < STACK_ARENA_END
        )
    };
    let mut mm = Mm {
        db: FrameDb::new(4000, 300),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let arena = STACK_ARENA_BASE - MAP_ARENA_BASE;
    // (the main stack's zone splits the arena in two, T208: the largest mapping is what fits on one side of it, a bit less than half)
    let sizes = [4096, 2 << 20, 2 << 30, arena / 2];
    // the draws at both ends and in between, on an empty arena
    let draws: [fn(u64) -> u64; 3] = [|_| 0, |n| n - 1, |n| n / 2];
    for &bytes in &sizes {
        for mut draw in draws {
            let at =
                place_anywhere(&mut draw, &space, bytes, None).expect("an empty arena has room");
            assert!(inside_the_arena(at, bytes), "{bytes:#x} at {at:#x}");
        }
    }
    for bytes in [arena + 4096, arena, arena - 4096] {
        assert_eq!(
            place_anywhere(&mut |_| 0, &space, bytes, None),
            None,
            "{bytes:#x}: bigger than the arena, or than what is left of it either side of the main stack's gap"
        );
    }
    // an arena with room for 2 GiB only at its top end: the random tries and the search find that room, never the window above the stack arena
    let v = vmos.create(&mut jobs, 1).id;
    let gib2 = 2u64 << 30;
    let hole = STACK_ARENA_BASE - gib2;
    let mut at = MAP_ARENA_BASE;
    while at < hole {
        let vr_3493 = vmos.vr(v);
        // (a page at the start of every 2 GiB: the gaps between are a page short of 2 GiB; above the last one, below the hole, 4 GiB less a page are free)
        space
            .map_region(&mut vmos, at, 1, vr_3493, 0, PERMS)
            .unwrap();
        at += gib2;
    }
    let mut rng = Rng(0x7272_7272);
    for _ in 0..200 {
        let mut draw = |n: u64| rng.below(n);
        let got = place_anywhere(&mut draw, &space, gib2, None).expect("the hole fits");
        assert!(inside_the_arena(got, gib2), "{got:#x}");
        assert!(
            !space.has_region_in(got, got + gib2),
            "{got:#x} overlaps a mapping"
        );
    }
    let vr_4035 = vmos.vr(v);
    // nothing more fits: NO room, not a place outside the arena
    space
        .map_region(&mut vmos, hole, 1, vr_4035, 0, PERMS)
        .unwrap();
    assert_eq!(
        place_anywhere(&mut |n| n - 1, &space, gib2, None),
        None,
        "no room left in the arena"
    );
}

const GAP: u64 = ANYWHERE_STACK_GAP_PAGES * 4096;
/// The main stack a fixed-address program has (the loader's and `rt::spawn`'s): `STACK_RESERVE_PAGES` pages below `STACK_TOP`.
const STACK_LO: u64 = STACK_TOP - STACK_RESERVE_PAGES * 4096;

/// A placement of `bytes` that keeps its gap from the main stack (below `STACK_TOP`) on both sides, and from the base of the stack arena (a position-independent
/// program's stack is above it): the slot the draw named, or the next that does.
fn keeps_the_gap(at: u64, bytes: u64) -> bool {
    let end = at + bytes;
    (end + GAP <= STACK_LO || at >= STACK_TOP + GAP) && end + GAP <= STACK_ARENA_BASE
}

#[test]
fn anywhere_keeps_its_gap_from_the_main_stack_on_both_sides() {
    assert_eq!(GAP, 1 << 20, "256 pages: Linux's stack_guard_gap");
    let mut mm = Mm {
        db: FrameDb::new(4000, 300),
        mem: FakeMem::default(),
    };
    let space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    // draws aimed at the stack: the slot flush below it, one page into it, flush above it, inside the gaps, and at the very top of the arena (against the stack
    // arena's base). A constant draw makes the eight random tries all the same one, so the search for a gap (the fallback) is what finds the place
    for bytes in [4096u64, 1 << 20, 2 << 20, 2 << 30] {
        let aims = [
            STACK_LO - bytes,
            STACK_LO - bytes + 4096,
            STACK_LO - bytes - GAP + 4096,
            STACK_LO - 4096,
            STACK_TOP,
            STACK_TOP + GAP - 4096,
            STACK_TOP - 4096,
            STACK_ARENA_BASE - bytes,
            STACK_ARENA_BASE - bytes - GAP + 4096,
        ];
        for aim in aims {
            let slot = (aim - MAP_ARENA_BASE) / 4096;
            let at = place_anywhere(&mut |n| slot.min(n - 1), &space, bytes, None)
                .expect("an empty arena has room");
            assert!(at >= MAP_ARENA_BASE && at.is_multiple_of(4096), "{at:#x}");
            assert!(
                keeps_the_gap(at, bytes),
                "{bytes:#x} bytes aimed at {aim:#x} went to {at:#x}: within the gap of the stack"
            );
        }
    }
    // random draws: never within the gap, and the places on both sides of the stack are used
    let mut rng = Rng(0x5eed_1234);
    let (mut below, mut above) = (0, 0);
    for _ in 0..3000 {
        let bytes = 4096 * (1 + rng.below(1 << 16));
        let mut draw = |n: u64| rng.below(n);
        let at = place_anywhere(&mut draw, &space, bytes, None).unwrap();
        assert!(keeps_the_gap(at, bytes), "{at:#x} + {bytes:#x}");
        if at < STACK_LO {
            below += 1;
        } else {
            above += 1;
        }
    }
    assert!(below > 100 && above > 100, "both sides: {below} {above}");
    // a space whose only free room is flush against the stack, on either side, is full as far as ANYWHERE goes: the room inside the gap is not a place
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let v = vmos.create(&mut jobs, 1).id;
    let mut full = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    // (one page every 1 GiB less a page: no gap of a GiB anywhere in the arena, except the stack's two gaps, which are 1 MiB each: too small for the 2 MiB asked)
    let mut at = MAP_ARENA_BASE;
    while at + (1 << 30) < STACK_ARENA_BASE {
        if !(STACK_LO - GAP..STACK_TOP + GAP).contains(&at) {
            let vr_7664 = vmos.vr(v);
            full.map_region(&mut vmos, at, 1, vr_7664, 0, PERMS)
                .unwrap();
        }
        at += 1 << 30;
    }
    assert_eq!(
        place_anywhere(&mut |n| n / 2, &full, 2 << 30, None),
        None,
        "no gap of 2 GiB outside the main stack's"
    );
    let big = place_anywhere(&mut |n| n / 2, &full, 1 << 29, None)
        .expect("512 MiB fit between the pages");
    assert!(keeps_the_gap(big, 1 << 29), "{big:#x}");
}

/// A position-independent program's main stack is where its spawner put it, in the mapping arena (`rt::spawn`): `process_start` notes the region the stack pointer
/// ends (`note_main_stack`), and ANYWHERE keeps its gap from that one too, on both sides.
#[test]
fn anywhere_keeps_its_gap_from_a_main_stack_the_spawner_put_in_the_arena() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 300),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let v = vmos.create(&mut jobs, STACK_RESERVE_PAGES).id;
    let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let lo = 0x15_0000_0000u64;
    let end = lo + STACK_RESERVE_PAGES * 4096;
    let vr_8849 = vmos.vr(v);
    space
        .map_region(&mut vmos, lo, STACK_RESERVE_PAGES, vr_8849, 0, PERMS)
        .unwrap();
    // (before the start nothing is noted: a spawner's own placements are not held to a stack that is not there)
    assert_eq!(space.main_stack(), None);
    space.note_main_stack(end);
    assert_eq!(space.main_stack(), Some((lo, end)));
    let near = |at: u64, bytes: u64| at < end + GAP && at + bytes > lo - GAP;
    let mut rng = Rng(0xfeed_5eed);
    let (mut below, mut above) = (0, 0);
    for bytes in [4096u64, 1 << 20, 2 << 20, 2 << 30, 40 << 30] {
        // aimed at the stack's two sides, and a constant draw so that the fallback search is what finds the place
        for aim in [lo - bytes, lo, end - 4096, end, lo - bytes - GAP + 4096] {
            let slot = (aim - MAP_ARENA_BASE) / 4096;
            let at = place_anywhere(&mut |n| slot.min(n - 1), &space, bytes, None).unwrap();
            assert!(
                !near(at, bytes),
                "{bytes:#x} bytes aimed at {aim:#x}: {at:#x}"
            );
            assert!(keeps_the_gap(at, bytes), "{at:#x}");
        }
    }
    for _ in 0..3000 {
        let bytes = 4096 * (1 + rng.below(1 << 16));
        let at = place_anywhere(&mut |n| rng.below(n), &space, bytes, None).unwrap();
        assert!(
            !near(at, bytes) && keeps_the_gap(at, bytes),
            "{at:#x} + {bytes:#x}"
        );
        if at < lo {
            below += 1;
        } else {
            above += 1;
        }
    }
    assert!(below > 100 && above > 100, "{below} {above}");
}

/// NR6: a draw that lands in a hole of a range a live REPLACE reserves is not taken: the mapping that follows would wait for the REPLACE for a place it did not need.
#[test]
fn anywhere_placement_avoids_a_range_a_replacement_reserves() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 300),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let reserved = 16 * 4096;
    {
        let mut mem = kcore::vmofam::Single::new(&mut mm, &mut vmos, &mut jobs);
        space
            .replace_begin_in(&mut mem, MAP_ARENA_BASE, reserved)
            .expect("a REPLACE over a hole begins");
    }
    // (a draw of 0 is the first page of the arena: the hole the REPLACE reserves)
    let got = place_anywhere(&mut |_| 0, &space, 4096, None).expect("room");
    assert!(inside_the_arena(got, 4096), "{got:#x}");
    assert!(
        !space.reserved_in(got, got + 4096),
        "{got:#x} is in the reserved range"
    );
}
