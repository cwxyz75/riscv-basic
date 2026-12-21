//! FA1 follow-up: a REPLACE's swap makes the room for the new region's entry in the VMO's list of mappings in its own section, because the room
//! `replace_prepare_in` made can be used by another mapping of the same VMO between the two. When that room cannot be made, the swap is refused
//! **after** the old regions went: the range is then unmapped, no region of the new mapping is recorded, the VMO's list and the new region's
//! reference agree with the regions, and nothing is half done.
use kcore::aspace::{AddressSpace, RegionError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::Jobs;
use kcore::pagetable::{PageTable, Perms};
use kcore::vmofam::Single;
use kcore::Mm;

mod common;
use common::FakeMem;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

const BASE: u64 = 0x10_0000;
const PAGE: u64 = 4096;

#[test]
fn a_swap_that_finds_the_vmos_list_without_room_refuses_and_leaves_the_range_unmapped() {
    let mut mm = Mm {
        db: FrameDb::new(2000, 500),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let mut b = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let v = vmos.create(&mut jobs, 8);
    let rw = Perms::RW.user();
    a.map_region(&mut vmos, BASE, 1, v, 0, rw).unwrap();
    let token = a
        .replace_begin_in(&mut Single::new(&mut mm, &mut vmos, &mut jobs), BASE, PAGE)
        .unwrap();
    let mut cursor = BASE;
    a.replace_clear_step(&mut mm, &mut cursor, BASE + PAGE, 64, 4096);
    let fam = a
        .replace_prepare_in(
            &mut Single::new(&mut mm, &mut vmos, &mut jobs),
            (BASE, PAGE, token),
            (v, 0),
            rw,
        )
        .unwrap();
    // (another space maps the same VMO sixteen times in the meantime: with the REPLACE's old entry that is a full chunk of the list and a split, which
    // takes the spare chunk the prepare made; each of its reserves was a no-op while the room was there)
    for i in 0..16 {
        b.map_region(&mut vmos, BASE + (4 + i) * PAGE, 1, v, 0, rw)
            .unwrap();
    }
    let owner = a.owner();
    // (the first allocation of the swap fails: the room it makes for its own entry)
    failalloc::start(1);
    failalloc::arm();
    let r = a.replace_swap_in(
        &mut Single::new(&mut mm, &mut vmos, &mut jobs),
        (BASE, BASE + PAGE, token),
        (v, 0, 0, fam),
        (rw, rw),
        false,
    );
    let made = failalloc::disarm();
    failalloc::start(0);
    assert!(
        made >= 1,
        "the swap made no allocation, so the test refused nothing"
    );
    assert_eq!(r, Err(RegionError::TooMany));
    // (the callers abort after any refusal: with the reservation gone it finds nothing, and does not trip the assertion of an unreserve it has not)
    a.replace_abort_in(
        &mut Single::new(&mut mm, &mut vmos, &mut jobs),
        (BASE, BASE + PAGE),
        token,
    );
    assert!(
        a.region_marks().is_empty(),
        "the refused swap left a region: {:?}",
        a.region_marks()
    );
    assert!(
        !vmos.maps_writable_by(v, owner, 0),
        "the VMO's list still holds the old or the new mapping"
    );
    // (the other space's mapping is untouched, and the same swap with memory succeeds on a fresh replace of it)
    assert!(vmos.maps_writable_by(v, b.owner(), 0));
}
