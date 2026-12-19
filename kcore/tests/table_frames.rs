//! T294: `PageTable::table_frames` counts the frames a table occupies by reading it as the hardware would: the frames the database has handed out, less the
//! ones the VMOs hold, are exactly the tables (the root and every table below a non-leaf entry), as pages are mapped at places far apart. With
//! `user_half_only` the tables under the root's upper half (the kernel's, shared) are left out.
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::job::Jobs;
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

fn rw() -> Perms {
    Perms {
        read: true,
        write: true,
        exec: false,
        user: false,
    }
}

#[test]
fn the_frames_of_a_table_are_the_ones_that_are_not_pages() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 300),
        mem: FakeMem::default(),
    };
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let (mut vmos, mut jobs) = (Vmos::new(), Jobs::new());
    let all = |mm: &Mm<FakeMem>, a: &AddressSpace| a.table().table_frames(&mm.mem, false);
    let user = |mm: &Mm<FakeMem>, a: &AddressSpace| a.table().table_frames(&mm.mem, true);
    let used = |mm: &Mm<FakeMem>| (mm.db.total() - mm.db.free_count()) as u64;
    assert_eq!(
        (all(&mm, &a), user(&mm, &a)),
        (1, 1),
        "a new table is its root"
    );
    // one page each in regions a gigabyte apart: each needs a table of its own at the levels below the root
    let bases = [
        0xffff_ffd0_0000_0000u64,
        0xffff_ffd0_4000_0000,
        0xffff_ffd0_8000_0000,
    ];
    for (i, base) in bases.iter().enumerate() {
        let id = vmos.create(&mut jobs, 4).id;
        let vr_1743 = vmos.vr(id);
        a.map_region(&mut vmos, *base, 4, vr_1743, 0, rw()).unwrap();
        a.handle_fault_mapped(&mut mm, &mut vmos, &mut jobs, *base, Access::Write)
            .unwrap();
        a.handle_fault_mapped(&mut mm, &mut vmos, &mut jobs, base + 4096, Access::Write)
            .unwrap();
        assert_eq!(
            all(&mm, &a),
            used(&mm) - vmos.frames_held(),
            "after region {i}: every frame that is not a page is a table"
        );
    }
    assert!(
        all(&mm, &a) >= 1 + 3 + 2,
        "a root and tables below it for the regions apart"
    );
    // the regions are in the upper half: a process's own tables are the root alone
    assert_eq!(user(&mm, &a), 1);
    // a region of the lower half is the process's own
    let low = 0x1_0000_0000u64;
    let id = vmos.create(&mut jobs, 4).id;
    let vr_2569 = vmos.vr(id);
    a.map_region(&mut vmos, low, 4, vr_2569, 0, rw()).unwrap();
    a.handle_fault_mapped(&mut mm, &mut vmos, &mut jobs, low, Access::Write)
        .unwrap();
    assert!(user(&mm, &a) >= 3, "the root and two tables below it");
    assert_eq!(all(&mm, &a), used(&mm) - vmos.frames_held());
}
