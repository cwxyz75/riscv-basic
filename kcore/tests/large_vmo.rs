//! T318: a LARGE VMO is committed in 2 MiB blocks of contiguous frames and mapped by level-1 leaves (NT's large pages, OD235 (6)).
//!
//! The independent oracle is a walk of the page table (`translate`, `leaf_level`), the frame database's reference counts and the job's ledger:
//!
//! * a mapping whose address and offset agree modulo a block is one level-1 leaf for each whole block, with no level-0 table under it; any other
//!   mapping is 4 KiB leaves over the same frames;
//! * every frame of a mapped block holds one reference for the VMO and one for the leaf (M1/M3: the counts stay per 4 KiB frame), and an unmap of the
//!   block gives the leaf's back;
//! * a protect, an unmap or a replacement that would cut a block is refused, and nothing changes; one that cuts at block boundaries is made whole;
//! * the page-table frames charged are those of the levels above the leaves (a 64 MiB mapping is one level-1 table per gigabyte), and a job's
//!   large-page limit refuses one block more than it allows, and gets its pages back with the VMO;
//! * the VMO has no children, no decommit and no resize.
mod common;
use common::FakeMem;
use kcore::aspace::{
    Access, AddressSpace, ChildMode, ProtectError, RegionError, VmoError, Vmos, BLOCK_BYTES,
    BLOCK_PAGES, RANGE_STEP,
};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource, UNLIMITED};
use kcore::pagetable::{PageTable, Perms};
use kcore::unmapbatch::{Change, PAGE};
use kcore::Mm;

/// A user address aligned to a gigabyte, so that the level-1 table of a mapping at it is its own.
const BASE: u64 = 0x10_0000_0000;
const URW: Perms = Perms {
    read: true,
    write: true,
    exec: false,
    user: true,
};
const UR: Perms = Perms {
    read: true,
    write: false,
    exec: false,
    user: true,
};

fn world(frames: usize, limits: Limits) -> (Mm<FakeMem>, Vmos, Jobs, AddressSpace, JobId) {
    let mut mm = Mm {
        db: FrameDb::new(1024, frames),
        mem: FakeMem::default(),
    };
    let jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, limits).unwrap();
    let a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    (mm, Vmos::new(), jobs, a, job)
}

fn blocks(n: u64) -> u64 {
    n * BLOCK_PAGES
}

/// The VMOs that went wait to be given back in batches (a big one does, as any): all of them, now.
fn drain(mm: &mut Mm<FakeMem>, vmos: &mut Vmos, jobs: &mut Jobs) {
    while vmos.drain_dying(mm, jobs, RANGE_STEP) {}
}

/// Map `pages` pages of the LARGE VMO `id` from its page `vmo_page` at `at`, with the tables charged the way `process_map` does.
fn map(
    mm: &mut Mm<FakeMem>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    a: &mut AddressSpace,
    job: JobId,
    (at, pages, id, vmo_page): (u64, u64, u64, u64),
) {
    a.map_region(vmos, at, pages, vmos.vr(id), vmo_page, URW)
        .unwrap();
    let geo = vmos.large_geo(id, at, pages, vmo_page);
    a.reserve_tables_geo(mm, jobs, job, at, pages, geo).unwrap();
}

#[test]
fn a_large_mapping_at_an_aligned_address_is_one_level_one_leaf_per_block() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world(8192, Limits::UNLIMITED);
    let id = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(4), job, vmos.host_uids(1))
        .unwrap();
    assert!(vmos.is_large(id.id));
    map(
        &mut mm,
        &mut vmos,
        &mut jobs,
        &mut a,
        job,
        (BASE, blocks(4), id.id, 0),
    );
    // the tables: the one level-1 table that holds the four leaves, and no level-0 table
    assert_eq!(a.table_pages(), 1, "a level-1 table only");
    // a touch of a page in the second block maps the whole block, and nothing else
    a.handle_fault(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE + BLOCK_BYTES + 5 * PAGE,
        Access::Write,
    )
    .unwrap();
    assert_eq!(a.table().leaf_level(&mm, BASE + BLOCK_BYTES), Some(1));
    assert!(
        a.table().translate(&mm, BASE).is_none(),
        "the first block waits for its touch"
    );
    assert!(a.table().translate(&mm, BASE + 2 * BLOCK_BYTES).is_none());
    let first = vmos.frame(id.id, BLOCK_PAGES).unwrap();
    assert_eq!(
        first % BLOCK_PAGES,
        0,
        "the block is aligned as a leaf needs"
    );
    for k in 0..BLOCK_PAGES {
        let t = a
            .table()
            .translate(&mm, BASE + BLOCK_BYTES + k * PAGE)
            .unwrap_or_else(|| panic!("page {k} of the block is reached through the leaf"));
        assert_eq!(t.pfn, first + k, "the leaf is the VMO's contiguous frames");
        assert_eq!(vmos.frame(id.id, BLOCK_PAGES + k), Some(first + k));
        assert!(t.perms.write && t.perms.user);
        // (the VMO's reference and the leaf's: M1)
        assert_eq!(
            mm.db.refs(first + k),
            Some(2),
            "frame {k}: the VMO's and the leaf's"
        );
    }
    assert_eq!(a.table_pages(), 1, "a touch built no table");
    // the leaf is one entry in a batch (one sfence names the whole 2 MiB, TLB2)
    let _ = a.take_batch();
    a.unmap_range(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE + BLOCK_BYTES,
        BLOCK_BYTES,
    )
    .unwrap();
    let batch = a.take_batch();
    assert_eq!(batch.kind(), Some(Change::Removal));
    assert_eq!(
        batch
            .ranges()
            .iter()
            .map(|r| (r.start, r.pages))
            .collect::<Vec<_>>(),
        vec![(BASE + BLOCK_BYTES, 1)],
        "a 2 MiB leaf is one range of one entry"
    );
    assert!(a.table().translate(&mm, BASE + BLOCK_BYTES).is_none());
    for k in 0..BLOCK_PAGES {
        assert_eq!(
            mm.db.refs(first + k),
            Some(1),
            "frame {k}: the leaf's reference went"
        );
    }
    // the VMO's frames go with the VMO, whole
    let free = mm.db.free_count();
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, blocks(4) * PAGE)
        .unwrap();
    vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    drain(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(mm.db.free_count(), free + 4 * BLOCK_PAGES as usize);
}

#[test]
fn a_mapping_that_is_not_congruent_to_its_blocks_uses_level_zero() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world(8192, Limits::UNLIMITED);
    let id = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(4), job, vmos.host_uids(1))
        .unwrap();
    // two blocks' worth from the VMO's page 1: the address agrees with no block of the VMO, so every page is a 4 KiB leaf
    map(
        &mut mm,
        &mut vmos,
        &mut jobs,
        &mut a,
        job,
        (BASE, blocks(2), id.id, 1),
    );
    assert_eq!(a.table_pages(), 3, "a level-1 table and two level-0 tables");
    a.handle_fault(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE + BLOCK_BYTES,
        Access::Read,
    )
    .unwrap();
    assert_eq!(a.table().leaf_level(&mm, BASE + BLOCK_BYTES), Some(0));
    assert_eq!(
        a.table().translate(&mm, BASE + BLOCK_BYTES).unwrap().pfn,
        vmos.frame(id.id, 1 + BLOCK_PAGES).unwrap()
    );
}

#[test]
fn a_mapping_that_starts_inside_a_block_uses_leaves_for_the_whole_blocks_after_it() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world(8192, Limits::UNLIMITED);
    let id = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(4), job, vmos.host_uids(1))
        .unwrap();
    // from the VMO's page 1 at a page past the 2 MiB line: congruent, so the one whole block inside it is a leaf and the part block before it is pages
    let at = BASE + PAGE;
    map(
        &mut mm,
        &mut vmos,
        &mut jobs,
        &mut a,
        job,
        (at, blocks(1) + BLOCK_PAGES - 1, id.id, 1),
    );
    assert_eq!(
        a.table_pages(),
        2,
        "a level-1 table and the one level-0 table of the part block"
    );
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, at, Access::Read)
        .unwrap();
    assert_eq!(
        a.table().leaf_level(&mm, at),
        Some(0),
        "the part block is pages"
    );
    a.handle_fault(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE + BLOCK_BYTES + 7 * PAGE,
        Access::Read,
    )
    .unwrap();
    assert_eq!(
        a.table().leaf_level(&mm, BASE + BLOCK_BYTES),
        Some(1),
        "the whole block is a leaf"
    );
    assert_eq!(
        a.table()
            .translate(&mm, BASE + BLOCK_BYTES + 7 * PAGE)
            .unwrap()
            .pfn,
        vmos.frame(id.id, BLOCK_PAGES + 7).unwrap()
    );
}

#[test]
fn a_cut_inside_a_block_is_refused_and_a_cut_between_blocks_is_made_whole() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world(8192, Limits::UNLIMITED);
    let id = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(4), job, vmos.host_uids(1))
        .unwrap();
    map(
        &mut mm,
        &mut vmos,
        &mut jobs,
        &mut a,
        job,
        (BASE, blocks(4), id.id, 0),
    );
    for b in 0..4 {
        a.handle_fault(
            &mut mm,
            &mut vmos,
            &mut jobs,
            BASE + b * BLOCK_BYTES,
            Access::Write,
        )
        .unwrap();
    }
    let before = a.table().translate(&mm, BASE).unwrap();
    // a part of a block: protect and unmap say so, and change nothing
    for (at, len) in [
        (BASE + PAGE, PAGE),
        (BASE, BLOCK_BYTES / 2),
        (BASE + BLOCK_BYTES / 2, BLOCK_BYTES),
        (BASE + BLOCK_BYTES - PAGE, 2 * PAGE),
    ] {
        assert_eq!(
            a.protect_range(&mut mm, &mut vmos, &mut jobs, at, len, UR)
                .unwrap_err(),
            ProtectError::Block,
            "protect of {at:#x}+{len:#x}"
        );
        assert_eq!(
            a.unmap_range(&mut mm, &mut vmos, &mut jobs, at, len)
                .unwrap_err(),
            RegionError::Block,
            "unmap of {at:#x}+{len:#x}"
        );
    }
    assert_eq!(
        a.table().translate(&mm, BASE),
        Some(before),
        "nothing changed"
    );
    assert_eq!(a.region_count(), 1, "and nothing was split");
    // whole blocks: the leaf's permissions change in place, the entry is the same frame
    a.protect_range(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE + BLOCK_BYTES,
        2 * BLOCK_BYTES,
        UR,
    )
    .unwrap();
    let t = a.table().translate(&mm, BASE + BLOCK_BYTES).unwrap();
    assert!(!t.perms.write && t.perms.read, "the leaf is read-only now");
    assert_eq!(a.table().leaf_level(&mm, BASE + BLOCK_BYTES), Some(1));
    assert_eq!(t.pfn, vmos.frame(id.id, BLOCK_PAGES).unwrap());
    assert!(
        a.table().translate(&mm, BASE).unwrap().perms.write,
        "the neighbours are as they were"
    );
    // a whole block leaves: the regions around it stay, with their leaves
    a.unmap_range(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE + 2 * BLOCK_BYTES,
        BLOCK_BYTES,
    )
    .unwrap();
    assert!(a.table().translate(&mm, BASE + 2 * BLOCK_BYTES).is_none());
    assert!(a.table().translate(&mm, BASE + BLOCK_BYTES).is_some());
    assert!(a.table().translate(&mm, BASE + 3 * BLOCK_BYTES).is_some());
    // the two halves are one VMO's mapping at another address and are not merged across a block boundary that is not theirs
    assert_eq!(a.region_count(), 3);
}

#[test]
fn a_large_vmo_has_no_children_no_decommit_and_no_resize() {
    let (mut mm, mut vmos, mut jobs, _a, job) = world(8192, Limits::UNLIMITED);
    let id = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(2), job, vmos.host_uids(1))
        .unwrap();
    assert_eq!(
        vmos.child_prepare(
            &mut jobs,
            id.id,
            0,
            BLOCK_PAGES,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2)
        )
        .unwrap_err(),
        VmoError::NotCopyable
    );
    assert_eq!(
        vmos.range_begin(&mut jobs, id.id, 0, BLOCK_PAGES, None)
            .unwrap_err(),
        VmoError::Fixed
    );
    assert_eq!(
        vmos.range_begin(&mut jobs, id.id, 0, blocks(2), Some(BLOCK_PAGES))
            .unwrap_err(),
        VmoError::Fixed
    );
    // a size that is not whole blocks is not a LARGE VMO
    assert_eq!(
        vmos.create_large_in(&mut mm, &mut jobs, BLOCK_PAGES + 1, job, vmos.host_uids(1))
            .unwrap_err(),
        VmoError::OutOfRange
    );
    assert_eq!(
        vmos.create_large_in(&mut mm, &mut jobs, 0, job, vmos.host_uids(1))
            .unwrap_err(),
        VmoError::OutOfRange
    );
}

#[test]
fn the_page_tables_of_a_big_large_mapping_are_the_level_one_tables_only() {
    // 16 MiB here (the suite maps 64 MiB in QEMU): eight leaves in one level-1 table, where 4 KiB pages would need eight level-0 tables more
    let (mut mm, mut vmos, mut jobs, mut a, job) = world(8192, Limits::UNLIMITED);
    let id = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(8), job, vmos.host_uids(1))
        .unwrap();
    let kernel_before = jobs.usage(job).unwrap().get(Resource::KernelBytes);
    map(
        &mut mm,
        &mut vmos,
        &mut jobs,
        &mut a,
        job,
        (BASE, blocks(8), id.id, 0),
    );
    let charged = jobs.usage(job).unwrap().get(Resource::KernelBytes) - kernel_before;
    assert_eq!(charged, 4096, "one table frame: the level-1 table");
    assert_eq!(a.table_pages(), 1);
    // the same mapping of an ordinary VMO at another gigabyte costs a level-0 table per 2 MiB
    let plain = vmos.create(&mut jobs, blocks(8)).id;
    let at = BASE + (1 << 30);
    let before = jobs.usage(job).unwrap().get(Resource::KernelBytes);
    let vr_13537 = vmos.vr(plain);
    a.map_region(&mut vmos, at, blocks(8), vr_13537, 0, URW)
        .unwrap();
    a.reserve_tables(&mut mm, &mut jobs, job, at, blocks(8))
        .unwrap();
    assert_eq!(
        jobs.usage(job).unwrap().get(Resource::KernelBytes) - before,
        (1 + 8) * 4096
    );
    // unmapped, the tables are given back
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, blocks(8) * PAGE)
        .unwrap();
    a.release_tables(&mut mm, &mut jobs, job, BASE, blocks(8));
    assert_eq!(
        jobs.usage(job).unwrap().get(Resource::KernelBytes) - before,
        8 * 4096,
        "the large mapping's one table is credited (the plain mapping's nine are still charged)"
    );
}

#[test]
fn the_jobs_large_page_limit_refuses_one_block_more_and_is_credited_back() {
    let limits = Limits {
        large_pages: blocks(2),
        ..Limits::UNLIMITED
    };
    let (mut mm, mut vmos, mut jobs, _a, job) = world(8192, limits);
    let one = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(1), job, vmos.host_uids(1))
        .unwrap();
    let two = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(1), job, vmos.host_uids(1))
        .unwrap();
    assert_eq!(
        jobs.usage(job).unwrap().get(Resource::LargePages),
        blocks(2)
    );
    let free = mm.db.free_count();
    assert_eq!(
        vmos.create_large_in(&mut mm, &mut jobs, blocks(1), job, vmos.host_uids(1))
            .unwrap_err(),
        VmoError::Quota
    );
    assert_eq!(mm.db.free_count(), free, "the refusal took no frame");
    assert_eq!(
        jobs.usage(job).unwrap().get(Resource::LargePages),
        blocks(2),
        "and no charge"
    );
    // an ordinary VMO is not counted
    vmos.create_in(&mut jobs, BLOCK_PAGES, job, vmos.host_uids(1))
        .unwrap();
    // a release gives the pages back, and the next block fits
    vmos.release(&mut mm, &mut jobs, one.id).unwrap();
    assert_eq!(
        jobs.usage(job).unwrap().get(Resource::LargePages),
        blocks(1)
    );
    let three = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(1), job, vmos.host_uids(1))
        .unwrap();
    for id in [two, three] {
        vmos.release(&mut mm, &mut jobs, id.id).unwrap();
    }
    assert_eq!(jobs.usage(job).unwrap().get(Resource::LargePages), 0);
    // a limit of 0 is none at all
    let none = Limits {
        large_pages: 0,
        ..Limits::UNLIMITED
    };
    let nojob = jobs.create(JobId::ROOT, none).unwrap();
    assert_eq!(
        vmos.create_large_in(&mut mm, &mut jobs, blocks(1), nojob, vmos.host_uids(1))
            .unwrap_err(),
        VmoError::Quota
    );
    assert_eq!(UNLIMITED, u64::MAX);
}

#[test]
fn no_contiguous_block_is_no_memory_and_nothing_stays() {
    // 600 frames cannot hold an aligned 512-frame block after the tables: the allocator has no block for the second
    let (mut mm, mut vmos, mut jobs, _a, job) = world(1100, Limits::UNLIMITED);
    let free = mm.db.free_count();
    let r = vmos.create_large_in(&mut mm, &mut jobs, blocks(3), job, vmos.host_uids(1));
    assert_eq!(r.unwrap_err(), VmoError::NoMemory);
    drain(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(mm.db.free_count(), free, "the blocks taken went back");
    assert_eq!(jobs.usage(job).unwrap().get(Resource::LargePages), 0);
    assert_eq!(jobs.usage(job).unwrap().get(Resource::Pages), 0);
}

/// A REPLACE over a faulted-in block leaf takes the leaf whole (one noted address, a reference dropped on each of its 512 frames), as an unmap does:
/// nothing of the old mapping stays reachable (review of T318).
#[test]
fn a_replace_over_a_touched_block_takes_the_leaf() {
    let (mut mm, mut vmos, mut jobs, mut a, job) = world(8192, Limits::UNLIMITED);
    let id = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(2), job, vmos.host_uids(1))
        .unwrap();
    map(
        &mut mm,
        &mut vmos,
        &mut jobs,
        &mut a,
        job,
        (BASE, blocks(2), id.id, 0),
    );
    a.handle_fault(
        &mut mm,
        &mut vmos,
        &mut jobs,
        BASE + 3 * PAGE,
        Access::Write,
    )
    .unwrap();
    assert_eq!(a.table().leaf_level(&mm, BASE), Some(1));
    let first = vmos.frame(id.id, 0).unwrap();
    let held = mm.db.refs(first);
    assert_eq!(held, Some(2), "the VMO's reference and the leaf's");
    let token = a
        .replace_begin_in(
            &mut kcore::vmofam::Single::new(&mut mm, &mut vmos, &mut jobs),
            BASE,
            BLOCK_BYTES,
        )
        .unwrap();
    let mut cursor = BASE;
    let mut cleared = 0;
    while cursor < BASE + BLOCK_BYTES {
        cleared += a.replace_clear_step(&mut mm, &mut cursor, BASE + BLOCK_BYTES, 64, 4096);
    }
    assert_eq!(cleared, 1, "one leaf");
    assert!(a.table().translate(&mm, BASE).is_none(), "the leaf is gone");
    assert_eq!(mm.db.refs(first), Some(1), "only the VMO's reference stays");
    assert_eq!(mm.db.refs(first + 511), Some(1));
    a.replace_abort_in(
        &mut kcore::vmofam::Single::new(&mut mm, &mut vmos, &mut jobs),
        (BASE, BASE + BLOCK_BYTES),
        token,
    );
}

/// A pager does not take frames out of a LARGE VMO: it is not an "own" source of a supply (review of T318).
#[test]
fn a_large_vmo_is_not_a_source_of_a_supply() {
    let (mut mm, mut vmos, mut jobs, _a, job) = world(8192, Limits::UNLIMITED);
    let id = vmos
        .create_large_in(&mut mm, &mut jobs, blocks(1), job, vmos.host_uids(1))
        .unwrap();
    let side = vmos.supply_side(id.id, 0, 1).unwrap();
    assert!(!side.own);
}
