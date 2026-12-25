//! T254 (OD195 (1), OD201 (1), OD153 Q3): the kernel bytes a record is charged are no less than the kernel heap it holds, as the kernel's allocator
//! would give it (each block at its size class or its run of frames, `kcore::job::charged_bytes`). A counting global allocator adds up the blocks
//! the code under test holds (the fake machine's own frames are left out, `common::EXEMPT`), and each test builds many records of one kind and
//! compares what they hold with what they are charged:
//!
//! * a VMO's record (`VMO_RECORD_BYTES`: its slot in the store, its page index's own map, its list of mappings) and its index leaves (`LEAF_BYTES`);
//! * a region's record (`REGION_RECORD_BYTES`: its entry in the space's map of regions and its entry in its VMO's list of mappings);
//! * a thread's FP and vector state (`fp::FP_STATE_BYTES`, `fp::vec_state_bytes`: the boxed registers and the boxed record);
//! * the bounds the derivations use: `job::btree_entry_bytes` against `alloc`'s own `BTreeMap`.
//!
//! The thread's and the process's records are built by the syscall layer: `ksys/tests/record_bytes.rs`.
mod common;
use common::{FakeMem, EXEMPT};
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{
    btree_entry_bytes, charged_bytes, JobId, Jobs, Limits, Resource, JOB_RECORD_BYTES,
    REGION_RECORD_BYTES, VMO_RECORD_BYTES,
};
use kcore::pagemap::LEAF_BYTES;
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

// The heap held now by the code under test, each block as the kernel's allocator would charge it.
thread_local! {
    // (per thread: what the harness and other tests allocate on their own threads meanwhile is not counted)
    static HELD: Cell<i64> = const { Cell::new(0) };
}

/// Add `d` to this thread's count (nothing while the thread is being torn down).
fn add(d: i64) {
    let _ = HELD.try_with(|h| h.set(h.get() + d));
}
/// One measurement at a time (`common::EXEMPT` is the thread's own, and the test harness runs tests on several threads).
static ONE: Mutex<()> = Mutex::new(());

struct Counting;

fn counts() -> bool {
    EXEMPT.load(Ordering::Relaxed) == 0
}

// SAFETY: every call is passed to the system allocator unchanged; the counter is the thread's own cell.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if counts() {
            add(charged_bytes(l.size() as u64) as i64);
        }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if counts() {
            add(-(charged_bytes(l.size() as u64) as i64));
        }
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        if counts() {
            add(charged_bytes(new as u64) as i64 - charged_bytes(l.size() as u64) as i64);
        }
        System.realloc(p, l, new)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn held() -> i64 {
    HELD.with(Cell::get)
}

fn kernel_bytes(jobs: &Jobs) -> i64 {
    jobs.usage(JobId::ROOT).unwrap().get(Resource::KernelBytes) as i64
}

fn mm() -> Mm<FakeMem> {
    Mm {
        db: FrameDb::new(3000, 40_000),
        mem: FakeMem::default(),
    }
}

const READ: Perms = Perms {
    read: true,
    write: false,
    exec: false,
    user: true,
};

/// KLIM1: jobs made below the root, in fans of 50 (so that the parents' child lists grow too): what the directory's chunks, each job's place in its parent's list and
/// the lists' spare room hold is at most `JOB_RECORD_BYTES` for each job (charged with the job's object, which this test's ledger does not make: the figure is added).
#[test]
fn a_jobs_slot_and_place_in_its_parents_list_are_paid_for() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    for n in [8u64, 64, 700, 3000] {
        let jobs = Jobs::with_capacity(4096);
        // (the first chunk and the root's list's first room are the table's, before the count)
        let warm = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut ids = vec![warm];
        let mut parents = vec![JobId::ROOT];
        ids.reserve(n as usize);
        let h0 = held();
        for i in 0..n {
            let parent = parents[(i / 50) as usize % parents.len()];
            let id = jobs.create(parent, Limits::UNLIMITED).unwrap();
            if i % 50 == 0 && parents.len() < 8 {
                parents.push(id);
            }
            ids.push(id);
        }
        let heap = held() - h0;
        let paid = (n * JOB_RECORD_BYTES) as i64;
        println!(
            "{n} jobs: heap {heap}, charged {paid} ({} each)",
            heap / n as i64
        );
        assert!(
            heap <= paid,
            "{n} jobs hold {heap} heap bytes and are charged {paid} (JOB_RECORD_BYTES {JOB_RECORD_BYTES})"
        );
    }
}

/// VMOs of one page, each committed and mapped once into a process's space (the space's own map of regions is the process's record, not the
/// VMO's: it is made before the count starts), and one VMO of 64 leaves: what the store, the indexes and the lists of mappings hold is at most the
/// records (`VMO_RECORD_BYTES`, charged with the object), the leaves and the regions they are charged.
#[test]
fn a_vmos_record_and_leaves_pay_for_what_it_holds() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    for n in [8u64, 64, 300] {
        let mut mm = mm();
        let mut jobs = Jobs::new();
        let mut vmos = Vmos::new();
        let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        space.set_meter(JobId::ROOT);
        // (the space's map of regions, and the store's first chunk, before the count: a region made and unmapped leaves them in place)
        let warm = vmos.create(&mut jobs, 1).id;
        space.reserve_regions(&mut jobs, 1).unwrap();
        let vr_6011 = vmos.vr(warm);
        space
            .map_region(&mut vmos, 0x10_0000, 1, vr_6011, 0, READ)
            .unwrap();
        let mut ids = Vec::with_capacity(n as usize);
        let (h0, k0) = (held(), kernel_bytes(&jobs));
        for i in 0..n {
            vmos.reserve_one().unwrap();
            let id = vmos.create(&mut jobs, 1).id;
            vmos.set_name(id, a_name()).unwrap();
            vmos.commit(&mut mm, &mut jobs, id, 0, 1).unwrap();
            // (mapped twice: the second mapping's `reserve` makes the list's spare chunk, which every list with an entry keeps)
            for k in 0..2 {
                space.reserve_regions(&mut jobs, 1).unwrap();
                let vr_6714 = vmos.vr(id);
                space
                    .map_region(
                        &mut vmos,
                        0x20_0000 + (2 * i + k) * 0x2000,
                        1,
                        vr_6714,
                        0,
                        READ,
                    )
                    .unwrap();
            }
            ids.push(id);
        }
        let heap = held() - h0;
        let paid = kernel_bytes(&jobs) - k0 + (n * VMO_RECORD_BYTES) as i64;
        println!(
            "{n} one-page VMOs, committed and mapped: heap {heap}, charged {paid} ({} each)",
            heap / n as i64
        );
        assert!(
            heap <= paid,
            "{n} VMOs hold {heap} heap bytes and are charged {paid} (VMO_RECORD_BYTES {VMO_RECORD_BYTES}, LEAF_BYTES {LEAF_BYTES}, REGION_RECORD_BYTES {REGION_RECORD_BYTES})"
        );
    }
    // the leaves of one large VMO: each is charged LEAF_BYTES, which pays for its slots and its share of the index's chunks
    let mut mm = mm();
    let mut jobs = Jobs::new();
    let mut vmos = Vmos::new();
    let pages = 64 * 200;
    // (the store's first block, before the count: a VMO made earlier left it)
    vmos.reserve_one().unwrap();
    let _warm = vmos.create(&mut jobs, 1).id;
    let (h0, k0) = (held(), kernel_bytes(&jobs));
    vmos.reserve_one().unwrap();
    let id = vmos.create(&mut jobs, pages).id;
    vmos.set_name(id, a_name()).unwrap();
    for chunk in 0..200 {
        vmos.commit(&mut mm, &mut jobs, id, chunk * 64, 1).unwrap();
    }
    let heap = held() - h0;
    let paid = kernel_bytes(&jobs) - k0 + VMO_RECORD_BYTES as i64;
    println!("a VMO of 200 leaves: heap {heap}, charged {paid}");
    assert!(
        heap <= paid,
        "200 leaves hold {heap} heap bytes, charged {paid} (LEAF_BYTES {LEAF_BYTES})"
    );
}

/// VID3: a parent's set of children (`kids::Kids`: two inline, then a map) and a hidden node's are paid for by the VMOs' records. Families of one parent with `c`
/// PRIVATE children (c = 1, 2, 3, 10, 100), and of a source with `c` SNAPSHOTs (a hidden node for each), built and counted as the VMOs above: the heap they hold
/// is at most what their records are charged, the parent and each child at `VMO_RECORD_BYTES`.
#[test]
fn a_set_of_children_pays_for_what_it_holds() {
    use kcore::aspace::ChildMode;
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    for mode in [ChildMode::Private, ChildMode::Snapshot] {
        for c in [1u64, 2, 3, 10, 100] {
            let mut jobs = Jobs::new();
            let mut vmos = Vmos::new();
            let warm = vmos.create(&mut jobs, 1).id;
            let _ = warm;
            let (h0, k0) = (held(), kernel_bytes(&jobs));
            vmos.reserve_one().unwrap();
            let src = vmos.create(&mut jobs, 4).id;
            let mut made = 1u64;
            for _ in 0..c {
                vmos.reserve_n(2).unwrap();
                let ch = vmos
                    .child_prepare(&mut jobs, src, 0, 4, JobId::ROOT, mode, vmos.host_uids(2))
                    .unwrap();
                vmos.child_attach(&mut jobs, ch.id, src, 0, 4, mode);
                // (a SNAPSHOT makes a hidden node as well: a record the child's charge pays for, which the count holds with the rest)
                made += 1;
            }
            let heap = held() - h0;
            let paid = kernel_bytes(&jobs) - k0 + (made * VMO_RECORD_BYTES) as i64;
            println!("{mode:?} source with {c} children: heap {heap}, charged {paid}");
            assert!(
                heap <= paid,
                "{mode:?} with {c} children hold {heap} heap bytes and are charged {paid} (VMO_RECORD_BYTES {VMO_RECORD_BYTES})"
            );
        }
    }
}

/// T305 B: a VMO made is a family made (`vmo_create`'s `fresh`), so its record pays for the family too: its store's first chunk of slots and
/// the kernel's cell (`vmofam::FAMILY_CELL_BYTES`, added for each family: the host keeps the stores in a vector, which the count holds as
/// well, so the bound is the looser). VMOs each in a family of their own, committed and mapped twice, as above.
#[test]
fn a_vmo_in_a_family_of_its_own_pays_for_the_family() {
    use kcore::vmofam::{Families, MemAccess, FAMILY_CELL_BYTES};
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut short = Vec::new();
    for n in [8u64, 64, 300] {
        let mut mm = mm();
        let mut jobs = Jobs::new();
        let mut fams = Families::new();
        let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        space.set_meter(JobId::ROOT);
        {
            // (the space's map of regions before the count, as above)
            let mut acc = fams.access(&mut mm, &mut jobs);
            let f = acc.fresh().unwrap();
            f.vmos.reserve_one().unwrap();
            let warm = f.vmos.create(f.jobs, 1).id;
            let vr_warm = f.vmos.vr(warm);
            space.reserve_regions(f.jobs, 1).unwrap();
            space
                .map_region(f.vmos, 0x10_0000, 1, vr_warm, 0, READ)
                .unwrap();
        }
        let (h0, k0) = (held(), kernel_bytes(&jobs));
        for i in 0..n {
            let mut acc = fams.access(&mut mm, &mut jobs);
            let f = acc.fresh().unwrap();
            f.vmos.reserve_one().unwrap();
            let id = f.vmos.create(f.jobs, 1).id;
            f.vmos.set_name(id, a_name()).unwrap();
            f.vmos.commit(f.mm, f.jobs, id, 0, 1).unwrap();
            let vr_id = f.vmos.vr(id);
            for k in 0..2 {
                space.reserve_regions(f.jobs, 1).unwrap();
                space
                    .map_region(f.vmos, 0x20_0000 + (2 * i + k) * 0x2000, 1, vr_id, 0, READ)
                    .unwrap();
            }
        }
        let cells = (n * FAMILY_CELL_BYTES as u64) as i64; // (already as the heap charges it)
        let heap = held() - h0 + cells;
        let paid = kernel_bytes(&jobs) - k0 + (n * VMO_RECORD_BYTES) as i64;
        println!(
            "{n} one-page VMOs, each a family: heap {heap} with the cells, charged {paid} ({} each)",
            heap / n as i64
        );
        if heap > paid {
            short.push(format!("{n} VMOs, each a family, hold {heap} heap bytes with their cells and are charged {paid}"));
        }
    }
    assert!(
        short.is_empty(),
        "{short:?} (VMO_RECORD_BYTES {VMO_RECORD_BYTES}, FAMILY_CELL_BYTES {FAMILY_CELL_BYTES})"
    );
}

/// Regions of one space, each of its own VMO or many of one VMO: the space's map of regions and the VMOs' lists of mappings hold at most the
/// records the regions are charged (`REGION_RECORD_BYTES`), once the space has its first region (the map's own first chunk is the process's).
#[test]
fn a_regions_record_pays_for_its_entries() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    for (n, shared) in [(64u64, true), (300, true), (64, false), (300, false)] {
        let mut mm = mm();
        let mut jobs = Jobs::new();
        let mut vmos = Vmos::new();
        let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        space.set_meter(JobId::ROOT);
        let one = vmos.create(&mut jobs, 1).id;
        let mut own = Vec::new();
        // (each VMO's first two mappings, in another space: a list's first chunk and its spare are its VMO's record, `a_vmos_record_and_leaves_pay_for_what_it_holds`)
        let mut first = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        first.set_meter(JobId::ROOT);
        for i in 0..n {
            vmos.reserve_one().unwrap();
            let v = vmos.create(&mut jobs, 1).id;
            vmos.set_name(v, a_name()).unwrap();
            for k in 0..2 {
                first.reserve_regions(&mut jobs, 1).unwrap();
                let vr_12327 = vmos.vr(v);
                first
                    .map_region(
                        &mut vmos,
                        0x20_0000 + (2 * i + k) * 0x2000,
                        1,
                        vr_12327,
                        0,
                        READ,
                    )
                    .unwrap();
            }
            own.push(v);
        }
        first.reserve_regions(&mut jobs, 1).unwrap();
        let vr_12545 = vmos.vr(one);
        first
            .map_region(&mut vmos, 0x10_0000, 1, vr_12545, 0, READ)
            .unwrap();
        // (the space's first region: the map's first chunk is the process's record)
        space.reserve_regions(&mut jobs, 1).unwrap();
        let vr_12793 = vmos.vr(one);
        space
            .map_region(&mut vmos, 0x10_0000, 1, vr_12793, 0, READ)
            .unwrap();
        let (h0, k0) = (held(), kernel_bytes(&jobs));
        for i in 0..n {
            let v = if shared { one } else { own[i as usize] };
            space.reserve_regions(&mut jobs, 1).unwrap();
            let vr_13123 = vmos.vr(v);
            space
                .map_region(&mut vmos, 0x20_0000 + i * 0x2000, 1, vr_13123, 0, READ)
                .unwrap();
        }
        let heap = held() - h0;
        let paid = kernel_bytes(&jobs) - k0;
        println!(
            "{n} regions ({}): heap {heap}, charged {paid}",
            if shared { "one VMO" } else { "a VMO each" }
        );
        assert!(
            heap <= paid,
            "{n} regions hold {heap} heap bytes and are charged {paid} (REGION_RECORD_BYTES {REGION_RECORD_BYTES})"
        );
    }
}

/// Maps that grew and shrank (T254): a VMO mapped many times into one space and unmapped down to its first two mappings, and a VMO whose index
/// grew to many leaves and was decommitted down to two. The vectors of the space's map of regions, the VMO's list of mappings and its page index
/// keep no more room than their entries and records pay for once the regions and leaves are gone (`FMap::trim`), however large they once were.
#[test]
fn a_map_that_shrank_holds_no_more_than_it_is_charged() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    for peak in [100u64, 1000, 3000] {
        let mut mm = mm();
        let mut jobs = Jobs::new();
        let mut vmos = Vmos::new();
        let mut space = AddressSpace::new(PageTable::new(&mut mm).unwrap());
        space.set_meter(JobId::ROOT);
        vmos.reserve_one().unwrap();
        let id = vmos.create(&mut jobs, 1).id;
        vmos.set_name(id, a_name()).unwrap();
        // (the first two mappings before the count: the maps' first chunks and spares are the records')
        for k in 0..2 {
            space.reserve_regions(&mut jobs, 1).unwrap();
            let vr_14798 = vmos.vr(id);
            space
                .map_region(&mut vmos, 0x10_0000 + k * 0x2000, 1, vr_14798, 0, READ)
                .unwrap();
        }
        let (h0, k0) = (held(), kernel_bytes(&jobs));
        for i in 0..peak {
            space.reserve_regions(&mut jobs, 1).unwrap();
            let vr_15081 = vmos.vr(id);
            space
                .map_region(&mut vmos, 0x100_0000 + i * 0x2000, 1, vr_15081, 0, READ)
                .unwrap();
        }
        for i in 0..peak {
            space
                .unmap_region(&mut mm, &mut vmos, &mut jobs, 0x100_0000 + i * 0x2000)
                .unwrap();
        }
        let heap = held() - h0;
        let paid = kernel_bytes(&jobs) - k0;
        println!("{peak} mappings made and unmapped: heap {heap}, charged {paid}");
        assert!(
            heap <= paid,
            "after a peak of {peak} mappings the maps hold {heap} heap bytes more than before, charged {paid}"
        );
    }
    for peak in [100u64, 1000, 3000] {
        let mut mm = mm();
        let mut jobs = Jobs::new();
        let mut vmos = Vmos::new();
        vmos.reserve_one().unwrap();
        let _warm = vmos.create(&mut jobs, 1).id;
        let (h0, k0) = (held(), kernel_bytes(&jobs));
        vmos.reserve_one().unwrap();
        // (a RESERVE VMO: an ordinary one keeps its leaves' charge, `leaf_floor`, so its index shrinking would show nothing)
        let id = vmos
            .create_with(&mut jobs, 64 * peak, JobId::ROOT, true, vmos.host_uids(1))
            .unwrap();
        for chunk in 0..peak {
            vmos.commit(&mut mm, &mut jobs, id.id, chunk * 64, 1)
                .unwrap();
        }
        assert_eq!(
            vmos.decommit(&mut mm, &mut jobs, id.id, 2 * 64, (peak - 2) * 64),
            Ok(peak - 2)
        );
        let heap = held() - h0;
        let paid = kernel_bytes(&jobs) - k0 + VMO_RECORD_BYTES as i64;
        println!("a VMO of {peak} leaves decommitted to 2: heap {heap}, charged {paid}");
        assert!(
            heap <= paid,
            "after a peak of {peak} leaves the index holds {heap} heap bytes, charged {paid}"
        );
    }
}

/// The FP and vector state of many threads as the kernel holds it (`kernel/src/arch/riscv64/fp.rs`: a boxed record in the thread's own part, the
/// registers in a box of their own): at most `FP_STATE_BYTES` and `vec_state_bytes(vlenb)` each.
#[test]
fn a_threads_fp_and_vector_state_pay_for_what_they_hold() {
    use kcore::fp::{FpRegs, FpThread, Tokens, VecRegs, VecThread, FP_STATE_BYTES};
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    for n in [16u64, 64, 500] {
        let tokens = Tokens::new();
        let mut states: Vec<Box<FpThread>> = Vec::with_capacity(n as usize);
        let h0 = held();
        for _ in 0..n {
            let mut t = Box::new(FpThread::with_spare(
                kcore::fbox::FBox::try_new(FpRegs::ZERO).unwrap(),
            ));
            assert!(t.enable_spare(&tokens));
            states.push(t);
        }
        let heap = held() - h0;
        println!("{n} FP states: heap {heap}, charged {}", n * FP_STATE_BYTES);
        assert!(
            heap <= (n * FP_STATE_BYTES) as i64,
            "{n} FP states hold {heap} (FP_STATE_BYTES {FP_STATE_BYTES})"
        );
        for vlenb in [16usize, 32, 64] {
            let per = kcore::fp::vec_state_bytes(vlenb);
            let mut states: Vec<Box<VecThread>> = Vec::with_capacity(n as usize);
            let h0 = held();
            for _ in 0..n {
                let mut t = Box::new(VecThread::with_spare(
                    kcore::fbox::FBox::try_new(VecRegs::zero(vlenb)).unwrap(),
                ));
                assert!(t.enable_spare(&tokens));
                states.push(t);
            }
            let heap = held() - h0;
            assert!(
                heap <= (n * per) as i64,
                "{n} vector states of vlenb {vlenb} hold {heap} (vec_state_bytes {per})"
            );
        }
    }
}

/// `btree_entry_bytes` bounds what an entry of `alloc`'s `BTreeMap` holds, for entries small and large, maps filled in order and out of order, and
/// after half the entries are removed (the nodes stay at least half full but for the root).
#[test]
fn a_btree_entry_is_no_more_than_its_bound() {
    use std::collections::BTreeMap;
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    fn check<V: Default>(n: u64, step: u64) {
        let bound = btree_entry_bytes(8, std::mem::size_of::<V>());
        let mut m: BTreeMap<u64, V> = BTreeMap::new();
        let h0 = held();
        for i in 0..n {
            m.insert((i * step) % (n * 7 + 1), V::default());
        }
        let heap = held() - h0;
        let len = m.len() as i64;
        assert!(
            heap <= len * bound as i64,
            "{len} entries of {} bytes hold {heap} (bound {bound} each)",
            std::mem::size_of::<V>()
        );
        let keys: Vec<u64> = m.keys().copied().step_by(2).collect();
        for k in keys {
            m.remove(&k);
        }
        let heap = held() - h0;
        let len = m.len() as i64;
        assert!(
            heap <= len.max(1) * bound as i64 + charged_bytes(bound * 4) as i64,
            "after removals: {len} entries hold {heap} (bound {bound})"
        );
    }
    for n in [12u64, 64, 1000] {
        for step in [1u64, 7919] {
            check::<u64>(n, step);
            check::<[u64; 4]>(n, step);
            check::<[u64; 20]>(n, step);
            check::<(u64, u64)>(n, step);
        }
    }
}

/// A display name of the longest length (OF6): every VMO these tests measure has one, since the cell it is kept in is part of what a VMO's record pays for.
fn a_name() -> kcore::name::DisplayName {
    kcore::name::DisplayName::new(b"a display name of exactly 32 by!").unwrap()
}

/// KLIM6, KLIM15: a channel end's two maps (its queue and the index by transaction number) are paid for. A pair is made (an end holds no block of its maps: only
/// `CHANNEL_RECORD_BYTES` with the object, `OBJECT_BYTES`) and then written to on both ends with empty messages (no data, no handles: what a message adds to
/// the heap is its two map entries, which `MSG_OVERHEAD` is derived for), and what the code holds is at most what the ends are charged (`CHANNEL_FLOOR_BYTES`
/// with the first message of each end, and `MSG_OVERHEAD` for each message queued beyond the first room).
#[test]
fn a_channel_ends_maps_and_queued_messages_pay_for_what_they_hold() {
    use kcore::handle::HandleTable;
    use kcore::ipc::{
        channel_create, channel_write, KOwned, CHANNEL_FLOOR_BYTES, CHANNEL_RECORD_BYTES,
        MSG_OVERHEAD, OBJECT_BYTES,
    };
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut own = KOwned::new();
    let mut reg = own.cx();
    reg.set_object_cap(1 << 20);
    let mut t = HandleTable::new(1 << 16);
    // (the table's and the store's first rooms are made before the count)
    let (wa, _wb) = channel_create(&mut reg, &mut t).unwrap();
    channel_write(&mut reg, &mut t, wa, b"", &[]).unwrap();
    let mut pairs = Vec::new();
    for n in [4u64, 32, 200] {
        let h0 = held();
        let first = pairs.len();
        for _ in 0..n {
            pairs.push(channel_create(&mut reg, &mut t).unwrap());
        }
        let heap = held() - h0;
        let paid = (n * 2 * (CHANNEL_RECORD_BYTES + OBJECT_BYTES)) as i64;
        println!(
            "{n} empty pairs: heap {heap}, charged {paid} ({} a pair)",
            heap / n as i64
        );
        // (beside the bodies and the maps' boxes, the heap holds what the registry's vector and the handle table's entries are: not a record's, `OBJECT_BYTES`)
        assert!(
            heap <= paid + (n * 2 * 256) as i64,
            "{n} empty channel pairs hold {heap} heap bytes and are charged {paid} (CHANNEL_RECORD_BYTES {CHANNEL_RECORD_BYTES})"
        );
        // the first message of each end makes its floor
        let h1 = held();
        for &(a, b) in &pairs[first..] {
            channel_write(&mut reg, &mut t, a, b"", &[]).unwrap();
            channel_write(&mut reg, &mut t, b, b"", &[]).unwrap();
        }
        let floors = held() - h1;
        let paid = (n * 2 * CHANNEL_FLOOR_BYTES) as i64;
        println!(
            "{n} pairs' first messages: heap {floors}, charged {paid} ({} a pair)",
            floors / n as i64
        );
        assert!(
            floors <= paid,
            "{n} channel pairs' floors hold {floors} heap bytes and are charged {paid} (CHANNEL_FLOOR_BYTES {CHANNEL_FLOOR_BYTES})"
        );
    }
    // messages queued on one end, beyond the first room: each is charged MSG_OVERHEAD (and nothing else, being empty)
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    kcore::ipc::channel_set_capacity(&mut reg, &t, b, 1 << 40).unwrap();
    // (the end's floor is made by its first message, charged above)
    channel_write(&mut reg, &mut t, a, b"", &[]).unwrap();
    for n in [50u64, 1000, 5000] {
        let h0 = held();
        for _ in 0..n {
            channel_write(&mut reg, &mut t, a, b"", &[]).unwrap();
        }
        let heap = held() - h0;
        let paid = (n * MSG_OVERHEAD as u64) as i64;
        println!(
            "{n} messages: heap {heap}, charged {paid} ({} each)",
            heap / n as i64
        );
        assert!(
            heap <= paid,
            "{n} queued messages hold {heap} heap bytes and are charged {paid} (MSG_OVERHEAD {MSG_OVERHEAD})"
        );
    }
}

/// IPK4 (OD443 (1)): a queued message is charged what it holds of the heap, each block at the allocator's size for it (`ipc::message_cost`: its data block, its block of
/// handle entries and `MSG_OVERHEAD`): messages of many sizes, with and without handles, hold no more than they are charged, and not much less for the large ones.
#[test]
fn a_queued_message_pays_for_its_data_and_its_handles() {
    use kcore::handle::HandleTable;
    use kcore::ipc::{
        channel_create, channel_read, channel_set_capacity, channel_write, event_create,
        message_cost, KOwned,
    };
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut own = KOwned::new();
    let mut reg = own.cx();
    reg.set_object_cap(1 << 20);
    let mut t = HandleTable::new(1 << 16);
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    channel_set_capacity(&mut reg, &t, b, 1 << 40).unwrap();
    // (the floor, the first chunks and the lists of chunks are made before the count)
    for _ in 0..200 {
        channel_write(&mut reg, &mut t, a, b"", &[]).unwrap();
    }
    for _ in 0..200 {
        channel_read(&mut reg, &mut t, b, 0, 0).unwrap();
    }
    let n = 20usize;
    for len in [
        0usize, 1, 7, 8, 40, 100, 255, 256, 513, 1000, 2048, 2049, 4096, 5000, 65_536,
    ] {
        for handles in [0usize, 1, 3, 17, 253] {
            // (the events are made first: a handle of the table is not the message's)
            let evs: Vec<_> = (0..n * handles)
                .map(|_| event_create(&mut reg, &mut t).unwrap())
                .collect();
            let data = vec![9u8; len];
            let h0 = held();
            for k in 0..n {
                channel_write(
                    &mut reg,
                    &mut t,
                    a,
                    &data,
                    &evs[k * handles..(k + 1) * handles],
                )
                .unwrap();
            }
            let heap = held() - h0;
            let paid = (n * message_cost(len, handles)) as i64;
            println!(
                "{n} messages of {len} bytes and {handles} handles: heap {heap}, charged {paid} ({} each)",
                heap / n as i64
            );
            assert!(
                heap <= paid,
                "{n} messages of {len} bytes and {handles} handles hold {heap} heap bytes and are charged {paid}"
            );
            for _ in 0..n {
                let m = channel_read(&mut reg, &mut t, b, len, handles).unwrap();
                for h in m.handles {
                    t.close(&mut reg, h).unwrap();
                }
            }
        }
    }
}

/// IPK4 (OD443 (1)): a port's binding (its slot, its entry in the port's index of keys and its entry in the object's list: `ipc::BINDING_COST`) and a queued packet
/// (its slot: `ipc::PACKET_COST`) are charged what they hold of the heap, at every count (the slab doubles, and the allocator rounds its blocks up).
#[test]
fn a_ports_bindings_and_packets_pay_for_what_they_hold() {
    use kcore::handle::HandleTable;
    use kcore::ipc::{
        event_create, port_bind, port_create, port_queue, KOwned, BINDING_COST, KEYS_FLOOR_BYTES,
        PACKET_COST,
    };
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut own = KOwned::new();
    let mut reg = own.cx();
    reg.set_object_cap(1 << 20);
    let mut t = HandleTable::new(1 << 16);
    // bindings: one object each (the object's list is its own), and many on one object
    for (name, per_object) in [("one object each", 1usize), ("one object", usize::MAX)] {
        for n in [
            1usize, 2, 3, 4, 5, 8, 9, 16, 17, 33, 100, 129, 500, 1025, 5000,
        ] {
            let port = port_create(&mut reg, &mut t).unwrap();
            let evs: Vec<_> = if per_object == 1 {
                (0..n)
                    .map(|_| event_create(&mut reg, &mut t).unwrap())
                    .collect()
            } else {
                vec![event_create(&mut reg, &mut t).unwrap()]
            };
            let h0 = held();
            for k in 0..n {
                let e = if per_object == 1 { evs[k] } else { evs[0] };
                port_bind(&mut reg, &t, port, e, 1 << 24, k as u64).unwrap();
            }
            let heap = held() - h0;
            // (the port's first binding makes the index of keys: `KEYS_FLOOR_BYTES`, charged with it)
            let paid = (n * BINDING_COST) as i64 + KEYS_FLOOR_BYTES as i64;
            println!(
                "{n} bindings, {name}: heap {heap}, charged {paid} ({} each)",
                heap / n as i64
            );
            assert!(
                heap <= paid,
                "{n} bindings ({name}) hold {heap} heap bytes and are charged {paid} (BINDING_COST {BINDING_COST})"
            );
            t.close(&mut reg, port).unwrap();
            for e in evs {
                t.close(&mut reg, e).unwrap();
            }
        }
    }
    for n in [
        1usize, 2, 3, 4, 5, 8, 9, 16, 17, 33, 100, 129, 500, 1025, 5000, 20_000,
    ] {
        let port = port_create(&mut reg, &mut t).unwrap();
        let h0 = held();
        for k in 0..n {
            port_queue(&mut reg, &t, port, k as u64, [0; 32]).unwrap();
        }
        let heap = held() - h0;
        let paid = (n * PACKET_COST) as i64;
        println!(
            "{n} packets: heap {heap}, charged {paid} ({} each)",
            heap / n as i64
        );
        assert!(
            heap <= paid,
            "{n} packets hold {heap} heap bytes and are charged {paid} (PACKET_COST {PACKET_COST})"
        );
        t.close(&mut reg, port).unwrap();
    }
}

/// KLIM6 (review M1): a queue drained by one-section reads (`hot::read_once` and `done`: the hot path, which takes the end's lock but never frees a spare chunk
/// at its end) gives its room back, so a drained end holds no more than a fresh one beside a bounded rest, not what its longest queue needed.
#[test]
fn a_queue_drained_by_hot_reads_gives_its_room_back() {
    use kcore::handle::HandleTable;
    use kcore::ipc::{channel_create, channel_set_capacity, hot, KOwned};
    use kcore::observe::{Answer, View};
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut own = KOwned::new();
    let mut reg = own.cx();
    reg.set_object_cap(1 << 20);
    let mut jobs = kcore::job::Jobs::new();
    let mut t = HandleTable::new(1 << 16);
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    channel_set_capacity(&mut reg, &t, b, 1 << 40).unwrap();
    // (warm: the lists and the first chunks are made before the count)
    for _ in 0..4 {
        kcore::ipc::channel_write(&mut reg, &mut t, a, b"", &[]).unwrap();
    }
    let mut ans = Answer::new();
    let drain = |own: &mut KOwned,
                 t: &mut HandleTable,
                 jobs: &mut kcore::job::Jobs,
                 ans: &mut Answer,
                 n: u64| {
        for _ in 0..n {
            ans.fit(own.reg.shared()).unwrap();
            let mut v = View::new(own.reg.shared(), &own.reg.timers, ans);
            let at = hot::once_end(&v, t, b).unwrap();
            let ask = hot::OnceAsk {
                reply: None,
                max: (16, 4),
                calls_only: false,
            };
            let mut read = hot::OnceRead::new();
            hot::read_once(&mut v, Some(&mut *t), at, &ask, jobs, &mut read).unwrap();
            read.done(&mut v, Some(&mut *t), jobs);
        }
    };
    // everything the first queue held is read back by the hot path
    let h0 = held();
    for _ in 0..5000 {
        let mut r = own.cx();
        kcore::ipc::channel_write(&mut r, &mut t, a, b"", &[]).unwrap();
    }
    let peak = held() - h0;
    drain(&mut own, &mut t, &mut jobs, &mut ans, 5004);
    let after = held() - h0;
    println!("peak {peak}, after the drain {after}");
    assert!(
        // (what is left is the lists of chunks' room: `trim` allocates, so it is the next full-path write's, `fit_maps`; the chunks themselves are all back)
        after < peak / 10,
        "a drained queue holds {after} heap bytes of the {peak} it needed"
    );
}

/// STR1, STR18: a VMO whose file record was made (by its first stream) holds it (the VMO's own charge, `VMO_RECORD_BYTES`, which covers it), and each stream of it a record in the file's map
/// (what `STREAM_RECORD_BYTES` charges with the stream's object).
#[test]
fn a_file_vmo_and_its_streams_pay_for_what_they_hold() {
    use kcore::aspace::FileAt;
    use kcore::job::STREAM_RECORD_BYTES;
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    for n in [8u64, 64] {
        let mut mm = mm();
        let mut jobs = Jobs::new();
        let mut vmos = Vmos::new();
        vmos.reserve_one().unwrap();
        let warm = vmos.create(&mut jobs, 1).id;
        let mut nodes = kcore::hold::UnlinkedNodes::default();
        let mut node = || kcore::hold::HoldNodes::make(&mut nodes).unwrap();
        let mut at = FileAt::NEW;
        assert!(vmos
            .set_content_size_step(&mut mm, &mut jobs, warm, 10, 1, &mut at)
            .unwrap());
        // (STR18: the first stream makes the file's record, with the node made before the section)
        let mut rec = node();
        let _ = vmos.stream_new(warm, (3, 0), (node(), &mut rec)).unwrap();
        let mut ids = Vec::new();
        let (h0, k0) = (held(), kernel_bytes(&jobs));
        for _ in 0..n {
            vmos.reserve_one().unwrap();
            let id = vmos.create(&mut jobs, 1).id;
            vmos.set_name(id, a_name()).unwrap();
            let mut at = FileAt::NEW;
            assert!(vmos
                .set_content_size_step(&mut mm, &mut jobs, id, 10, 1, &mut at)
                .unwrap());
            let mut rec = node();
            vmos.stream_new(id, (3, 0), (node(), &mut rec)).unwrap();
            vmos.stream_new(id, (3, 0), (node(), &mut rec)).unwrap();
            ids.push(id);
        }
        let heap = held() - h0;
        let paid =
            kernel_bytes(&jobs) - k0 + (n * (VMO_RECORD_BYTES + 2 * STREAM_RECORD_BYTES)) as i64;
        println!("{n} file VMOs with two streams each: heap {heap}, charged {paid}");
        assert!(
            heap <= paid,
            "{n} file VMOs hold {heap} heap bytes and are charged {paid} (VMO_RECORD_BYTES {VMO_RECORD_BYTES}, STREAM_RECORD_BYTES {STREAM_RECORD_BYTES})"
        );
    }
}
