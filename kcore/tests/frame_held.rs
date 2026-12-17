//! J6 L1 (T349): the frames no owner holds but a mapping does. A VMO that lets go of a frame while a space that maps it is not unmapped (a
//! process on its way out: its space is its teardown's) leaves the frame to that mapping, and the frame ledger counts it as such: the mappings of every
//! space are noted (`FrameDb::note_mapping`), then each frame is asked whether they are all it has (`FrameDb::take_held`).
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, Vmos, MERGED_HELD_SLICE};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const BASE: u64 = 0x4000_0000;

fn rw() -> Perms {
    Perms {
        read: true,
        write: true,
        exec: false,
        user: true,
    }
}

/// The ledger's reading over `spaces`: the frames their user mappings and no one else hold.
fn held(mm: &Mm<FakeMem>, spaces: &[&AddressSpace]) -> u64 {
    for a in spaces {
        a.table()
            .for_each_user_frame(&mm.mem, &mut |p| mm.db.note_mapping(p));
    }
    let mut n = 0;
    for a in spaces {
        a.table()
            .for_each_user_frame(&mm.mem, &mut |p| n += u64::from(mm.db.take_held(p)));
    }
    n
}

#[test]
fn a_frame_its_vmo_let_go_of_is_held_by_the_mappings_that_remain() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 300),
        mem: FakeMem::default(),
    };
    let (mut vmos, mut jobs) = (Vmos::new(), Jobs::new());
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let mut b = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let id = vmos.create(&mut jobs, 4).id;
    let mut frames = [0; 3];
    for (space, pages) in [(&mut a, 3u64), (&mut b, 2)] {
        let vr_1781 = vmos.vr(id);
        space
            .map_region(&mut vmos, BASE, 4, vr_1781, 0, rw())
            .unwrap();
        for p in 0..pages {
            let va = BASE + p * 4096;
            space
                .handle_fault_mapped(&mut mm, &mut vmos, &mut jobs, va, Access::Write)
                .unwrap();
            frames[p as usize] = space.table().translate(&mm, va).unwrap().pfn;
        }
    }
    assert_eq!(held(&mm, &[&a, &b]), 0, "the VMO holds every frame");

    // a reference that nothing shows (a leak) is not explained by the mappings, with the VMO's or without it
    mm.db.inc(frames[2]).unwrap();
    // the VMO lets go of the three pages with neither space unmapped
    vmos.decommit(&mut mm, &mut jobs, id, 0, 4).unwrap();
    assert_eq!(
        held(&mm, &[&a, &b]),
        2,
        "two frames are the mappings' alone (one mapped twice, counted once); the leaked one is not"
    );
    assert_eq!(held(&mm, &[&a, &b]), 2, "a reading leaves no mark behind");
    assert_eq!(
        held(&mm, &[&a]),
        0,
        "a frame another space maps too is not this one's alone, and a's own third page is the leak's"
    );

    // a pin beside the mappings
    mm.db.pin(frames[0]).unwrap();
    assert_eq!(held(&mm, &[&a, &b]), 2, "a pin beside the mappings");
    let _ = a.destroy_user_chunk(&mut mm, &mut vmos, &mut jobs, 16);
    let _ = b.destroy_user_chunk(&mut mm, &mut vmos, &mut jobs, 16);
    assert_eq!(held(&mm, &[&a, &b]), 0);
    mm.db.unpin(frames[0]).unwrap();
}

/// A merge of a hidden node, while a copy's invalidation is pending, keeps the frame a stale mapping still names until the copy's walk ends: freed
/// under it, the frame would be the mapping's alone, and the walk that takes the mapping away would free it before its shootdown (T349, TLB2). The
/// node goes all the same: nothing would try the merge again.
#[test]
fn a_merge_keeps_a_frame_a_stale_mapping_still_names() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 300),
        mem: FakeMem::default(),
    };
    let (mut vmos, mut jobs) = (Vmos::new(), Jobs::new());
    let mut stale = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let src = vmos.create(&mut jobs, 4).id;
    vmos.write(&mut mm, &mut jobs, src, 0, &[1]).unwrap();
    vmos.reserve_n(2).unwrap();
    let child = vmos
        .child_prepare_as(
            &mut jobs,
            src,
            0,
            4,
            JobId::ROOT,
            ChildMode::Snapshot,
            true,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, child.id, src, 0, 4, ChildMode::Snapshot);
    let vr_4264 = vmos.vr(src);
    stale
        .map_region(&mut vmos, BASE, 4, vr_4264, 0, rw())
        .unwrap();
    stale
        .handle_fault_mapped(&mut mm, &mut vmos, &mut jobs, BASE, Access::Read)
        .unwrap();
    let shared = stale.table().translate(&mm, BASE).unwrap().pfn;
    // the write copies the page for `src`; `stale` is not synced
    vmos.write(&mut mm, &mut jobs, src, 0, &[2]).unwrap();
    assert!(
        vmos.copy_log_len() > 0,
        "the copy's invalidation is pending"
    );
    vmos.release(&mut mm, &mut jobs, child.id).unwrap();
    assert_eq!(vmos.totals().live, 1, "the node merged");
    assert_eq!(
        mm.db.refs(shared),
        Some(2),
        "the store keeps the frame the stale mapping names"
    );
    assert_eq!(vmos.totals().frames, 2, "and counts it");
    let _walk = vmos.copy_sync_begin(0).unwrap();
    assert_eq!(stale.unmap_vmo_pages(&mut mm, vmos.vr(src), 0, 4), 1);
    assert_eq!(mm.db.refs(shared), Some(1), "the store's alone");
    assert!(!vmos.copy_sync_end(&mut mm), "nothing left");
    assert_eq!(mm.db.refs(shared), None, "freed when the walk ends");
    assert_eq!(vmos.totals().frames, 1);
    stale
        .unmap_region(&mut mm, &mut vmos, &mut jobs, BASE)
        .unwrap();
    vmos.release(&mut mm, &mut jobs, src).unwrap();
}

/// What merges kept goes back a slice a call (KW1), the walk staying under way until none is left; a frame no mapping names any more is kept
/// too while a copy is pending (it may not be flushed yet), and each is uncounted once.
#[test]
fn the_frames_a_merge_kept_go_back_in_slices() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 1000),
        mem: FakeMem::default(),
    };
    let (mut vmos, mut jobs) = (Vmos::new(), Jobs::new());
    let n = MERGED_HELD_SLICE as u64 + 16;
    let src = vmos.create(&mut jobs, n).id;
    for p in 0..n {
        vmos.write(&mut mm, &mut jobs, src, p * 4096, &[1]).unwrap();
    }
    vmos.reserve_n(2).unwrap();
    let child = vmos
        .child_prepare_as(
            &mut jobs,
            src,
            0,
            n,
            JobId::ROOT,
            ChildMode::Snapshot,
            true,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, child.id, src, 0, n, ChildMode::Snapshot);
    // (a mapper, so that the copies are logged; it maps nothing yet, so no frame has a reference but the node's)
    let mut other = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let vr_6606 = vmos.vr(src);
    other
        .map_region(&mut vmos, BASE, n, vr_6606, 0, rw())
        .unwrap();
    for p in 0..n {
        vmos.write(&mut mm, &mut jobs, src, p * 4096, &[2]).unwrap();
    }
    vmos.release(&mut mm, &mut jobs, child.id).unwrap();
    assert_eq!(vmos.totals().frames, 2 * n, "the source's and the kept");
    while vmos.copy_log_len() > 1 {
        vmos.take_copy_of(0).unwrap();
    }
    let _walk = vmos.copy_sync_begin(0).unwrap();
    assert!(vmos.copy_sync_end(&mut mm), "a slice, and more to do");
    assert_eq!(vmos.totals().frames, n + 16);
    assert!(!vmos.copy_sync_end(&mut mm), "the rest");
    assert_eq!(vmos.totals().frames, n);
    other
        .unmap_region(&mut mm, &mut vmos, &mut jobs, BASE)
        .unwrap();
    vmos.release(&mut mm, &mut jobs, src).unwrap();
}

/// A copy made of a VMO nothing else holds (its handle closed, one region, no child), by a caller that flushes later (a kernel copy), is logged all
/// the same: until the writer has flushed, its harts may cache the node's frame, and a merge must not free it (TLB2).
#[test]
fn a_sole_holders_copy_keeps_a_merge_from_freeing_the_frame_it_replaced() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 300),
        mem: FakeMem::default(),
    };
    let (mut vmos, mut jobs) = (Vmos::new(), Jobs::new());
    let src = vmos.create(&mut jobs, 4).id;
    vmos.write(&mut mm, &mut jobs, src, 0, &[1]).unwrap();
    vmos.reserve_n(2).unwrap();
    let child = vmos
        .child_prepare_as(
            &mut jobs,
            src,
            0,
            4,
            JobId::ROOT,
            ChildMode::Snapshot,
            true,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, child.id, src, 0, 4, ChildMode::Snapshot);
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    a.map_region(&mut vmos, BASE, 4, child, 0, rw()).unwrap();
    vmos.release(&mut mm, &mut jobs, child.id).unwrap();
    a.handle_fault_mapped(&mut mm, &mut vmos, &mut jobs, BASE, Access::Read)
        .unwrap();
    let shared = a.table().translate(&mm, BASE).unwrap().pfn;
    a.handle_fault_mapped(&mut mm, &mut vmos, &mut jobs, BASE, Access::Write)
        .unwrap();
    assert_eq!(
        a.take_replaced(),
        1,
        "a translation went, and is owed a flush"
    );
    assert!(vmos.copy_log_len() > 0, "the writer has a sync to make");
    // the other child of the hidden node goes: a merge
    vmos.release(&mut mm, &mut jobs, src).unwrap();
    assert_eq!(mm.db.refs(shared), Some(1), "kept until the writer's sync");
    let mut walk = vmos.copy_sync_begin(0).unwrap();
    while let Some(v) = walk.next_visit(&vmos) {
        let (first, count) = v.span();
        a.unmap_vmo_pages(&mut mm, v.node, first, count);
    }
    assert!(!vmos.copy_sync_end(&mut mm));
    assert_eq!(mm.db.refs(shared), None);
    a.unmap_region(&mut mm, &mut vmos, &mut jobs, BASE).unwrap();
}

/// The same write by a page fault, which flushes before its family's section ends, costs that one flush and logs nothing: a sync of its own would
/// take the fresh translation away and make the thread fault again.
#[test]
fn a_sole_holders_cow_fault_flushes_in_the_fault_and_logs_nothing() {
    use kcore::vmofam::{Families, MemAccess};
    let mut mm = Mm {
        db: FrameDb::new(4000, 300),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut fams = Families::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let mut acc = fams.access(&mut mm, &mut jobs);
    let f = acc.fresh().unwrap();
    f.vmos.reserve_n(3).unwrap();
    let src = f.vmos.create(f.jobs, 4).id;
    f.vmos.write(f.mm, f.jobs, src, 0, &[1]).unwrap();
    let child = f
        .vmos
        .child_prepare_as(
            f.jobs,
            src,
            0,
            4,
            JobId::ROOT,
            ChildMode::Snapshot,
            true,
            f.vmos.host_uids(2),
        )
        .unwrap();
    f.vmos
        .child_attach(f.jobs, child.id, src, 0, 4, ChildMode::Snapshot);
    let vr_src0 = f.vmos.vr(src);
    a.map_region(f.vmos, BASE, 4, child, 0, rw()).unwrap();
    f.vmos.release(f.mm, f.jobs, child.id).unwrap();
    let mut flushed = 0;
    a.handle_fault_flushed_in(&mut acc, BASE, Access::Read, &mut |_| flushed += 1)
        .unwrap();
    assert_eq!(flushed, 0, "a read replaces nothing");
    a.handle_fault_flushed_in(&mut acc, BASE, Access::Write, &mut |batch| {
        assert!(!batch.is_empty());
        flushed += 1;
    })
    .unwrap();
    assert_eq!(flushed, 1, "the replaced translation, once");
    assert_eq!(a.take_replaced(), 0, "nothing is left to flush");
    let vr_src = vr_src0;
    assert_eq!(
        acc.fam(vr_src).vmos.copy_log_len(),
        0,
        "and nothing to sync"
    );
}

#[test]
fn every_frame_of_a_user_mapping_is_named_and_no_table_and_no_kernel_half() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 2000),
        mem: FakeMem::default(),
    };
    let mut t = PageTable::new(&mut mm).unwrap();
    t.map(&mut mm, BASE, 5000, rw()).unwrap();
    t.map_large(&mut mm, BASE + (1 << 21), 8192, 1, rw())
        .unwrap();
    let kernel = Perms {
        user: false,
        ..rw()
    };
    t.map(&mut mm, 0xffff_ffd0_0000_0000, 5001, kernel).unwrap();
    let mut seen = Vec::new();
    t.for_each_user_frame(&mm.mem, &mut |p| seen.push(p));
    let want: Vec<u64> = std::iter::once(5000).chain(8192..8192 + 512).collect();
    assert_eq!(seen, want);
}
