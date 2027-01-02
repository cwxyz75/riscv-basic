//! A fault on bytes fixed for good (`Vmos::frozen`: sealed against writes and shrinking, no parent, no pager) takes the frames' references under the family's
//! lock and puts the entries in after it, under the address space's lock alone (INVARIANTS M3). Between the two, swap-out may try to take a page: the
//! references must be what stops it. The control: with no reference taken before the entry, `a_write_out_between_the_references_and_the_entries_gives_up`
//! stages the page and fails.
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, VmoRef, Vmos};
use kcore::frame::{FrameDb, Pfn};
use kcore::job::{JobId, Jobs, JobsAt, Limits, SwapAttach};
use kcore::pagetable::{PageTable, Perms, PhysMem};
use kcore::swap::{self, Area, Stage};
use kcore::vmofam::{MemAccess, Sec, Single};
use kcore::Mm;

const PAGE: u64 = 4096;
const BASE: u64 = 0x4000_0000;
const PAGES: u64 = 16;
const AREA: u64 = 1;

/// A `Single` that runs `meanwhile` when the fault ends its family section, which it does only to map after the lock.
struct Meanwhile<'a, F: FnMut(&mut Single<'a, FakeMem>)> {
    inner: Single<'a, FakeMem>,
    meanwhile: F,
    ran: u32,
}

impl<'a, F: FnMut(&mut Single<'a, FakeMem>)> MemAccess<FakeMem> for Meanwhile<'a, F> {
    fn fam_keyed(&mut self, r: VmoRef, key: u64) -> Sec<'_, FakeMem> {
        self.inner.fam_keyed(r, key)
    }
    fn family_of(&mut self, r: VmoRef) -> Sec<'_, FakeMem> {
        self.inner.family_of(r)
    }
    fn uids(&mut self, n: u64) -> Result<u64, abi::status::Status> {
        self.inner.uids(n)
    }
    fn fresh(&mut self) -> Result<Sec<'_, FakeMem>, abi::status::Status> {
        self.inner.fresh()
    }
    fn jobs(&mut self) -> &Jobs {
        self.inner.jobs()
    }
    fn ledger(&mut self) -> &mut dyn JobsAt {
        self.inner.ledger()
    }
    fn end(&mut self) {
        self.inner.end();
        self.ran += 1;
        (self.meanwhile)(&mut self.inner);
    }
    fn mm(&mut self) -> &mut Mm<FakeMem> {
        self.inner.mm()
    }
    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<FakeMem>) {
        self.inner.jobs_mm()
    }
    fn transit(&mut self, delta: i64) {
        self.inner.transit(delta)
    }
    fn notices(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.notices()
    }
    fn reclaimable(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.reclaimable()
    }
    fn swappable(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.swappable()
    }
    fn hold_nodes(&mut self) -> &mut dyn kcore::hold::HoldNodes {
        self.inner.hold_nodes()
    }
}

#[test]
fn a_write_out_between_the_references_and_the_entries_gives_up() {
    write_out_in_the_gap(false);
}

/// (DL4: the same through a read-only child that only shows the sealed root; the pages are the root's, so the write-out is tried on the root)
#[test]
fn a_write_out_of_the_parents_page_gives_up_under_a_childs_fault() {
    write_out_in_the_gap(true);
}

fn write_out_in_the_gap(through_child: bool) {
    let mut mm = Mm {
        db: FrameDb::new(4000, 2000),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut window = Vec::new();
    for _ in 0..4 {
        let f = mm.db.alloc().unwrap();
        mm.db.pin(f).unwrap();
        window.push(f);
    }
    let mut area = Area::new(AREA, VmoRef { id: 0, uid: 0 }, window).unwrap();
    assert_eq!(jobs.swap_attach(AREA, 64, None), SwapAttach::Ok);
    swap::set_on();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let v = vmos
        .create_in(&mut jobs, PAGES, job, vmos.host_uids(1))
        .unwrap();
    for p in 0..PAGES {
        vmos.write(&mut mm, &mut jobs, v.id, p * PAGE, &[p as u8 + 1])
            .unwrap();
    }
    vmos.seal(v.id, abi::vmo_seals::WRITE | abi::vmo_seals::SHRINK)
        .unwrap();
    assert!(vmos.frozen(v.id));
    let mapped = if through_child {
        vmos.reserve_n(2).unwrap();
        let c = vmos
            .child_prepare_as(
                &mut jobs,
                v.id,
                0,
                PAGES,
                job,
                ChildMode::Private,
                false,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, c.id, v.id, 0, PAGES, ChildMode::Private);
        assert!(vmos.frozen(c.id));
        c
    } else {
        v
    };
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let text = Perms {
        read: true,
        write: false,
        exec: true,
        user: true,
    };
    a.map_region(&mut vmos, BASE, PAGES, mapped, 0, text)
        .unwrap();

    let mut answers = Vec::new();
    let mut acc = Meanwhile {
        inner: Single::new(&mut mm, &mut vmos, &mut jobs),
        meanwhile: |one: &mut Single<'_, FakeMem>| {
            // (the faulting page and a neighbour: a reference on each, no entry yet)
            for page in [3, 7] {
                let pfn = swap::out_begin(one, v, page).expect("the page is the sweep's to take");
                let refs = one.mm().db.refs(pfn);
                answers.push((refs, swap::out_stage(one, &mut area, v, page, pfn)));
            }
        },
        ran: 0,
    };
    a.handle_fault_flushed_in(&mut acc, BASE + 3 * PAGE, Access::Exec, &mut |_| {})
        .unwrap();
    assert_eq!(acc.ran, 1, "the entries went in after the family's section");
    drop(acc);
    // (the index's reference, the fault's, and the write-out's pin)
    assert_eq!(
        answers,
        [(Some(3), Stage::GivenUp), (Some(3), Stage::GivenUp)]
    );
    for p in 0..PAGES {
        let pfn = a.table().translate(&mm, BASE + p * PAGE).unwrap().pfn;
        assert_eq!(vmos.frame_info(v.id, p).map(|f| f.0), Some(pfn), "page {p}");
        assert_eq!(
            mm.db.refs(pfn),
            Some(2),
            "page {p}: the index and the entry"
        );
    }
    a.unmap_region(&mut mm, &mut vmos, &mut jobs, BASE).unwrap();
    for p in 0..PAGES {
        let pfn = vmos.frame_info(v.id, p).unwrap().0;
        assert_eq!(mm.db.refs(pfn), Some(1), "page {p}: the index alone");
    }
}

/// A `Single` that counts the family sections a fault opens, and hands out the store's frozen image as the kernel's family cell does.
struct Counting<'a> {
    inner: Single<'a, FakeMem>,
    sections: u32,
}

impl<'a> MemAccess<FakeMem> for Counting<'a> {
    fn fam_keyed(&mut self, r: VmoRef, key: u64) -> Sec<'_, FakeMem> {
        self.sections += 1;
        self.inner.fam_keyed(r, key)
    }
    fn frozen_image(&mut self, key: u64) -> Option<&[Pfn]> {
        self.inner.frozen_image(key)
    }
    fn family_of(&mut self, r: VmoRef) -> Sec<'_, FakeMem> {
        self.inner.family_of(r)
    }
    fn uids(&mut self, n: u64) -> Result<u64, abi::status::Status> {
        self.inner.uids(n)
    }
    fn fresh(&mut self) -> Result<Sec<'_, FakeMem>, abi::status::Status> {
        self.inner.fresh()
    }
    fn jobs(&mut self) -> &Jobs {
        self.inner.jobs()
    }
    fn ledger(&mut self) -> &mut dyn JobsAt {
        self.inner.ledger()
    }
    fn end(&mut self) {
        self.inner.end()
    }
    fn mm(&mut self) -> &mut Mm<FakeMem> {
        self.inner.mm()
    }
    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<FakeMem>) {
        self.inner.jobs_mm()
    }
    fn transit(&mut self, delta: i64) {
        self.inner.transit(delta)
    }
    fn notices(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.notices()
    }
    fn reclaimable(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.reclaimable()
    }
    fn swappable(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.swappable()
    }
    fn hold_nodes(&mut self) -> &mut dyn kcore::hold::HoldNodes {
        self.inner.hold_nodes()
    }
}

/// Pages of the image test's root: more than one fault-around window.
const IMAGE: u64 = 40;
/// The child shows the image from this page of it, for this many pages.
const AT: u64 = 3;
const SHOWN: u64 = 30;

/// What every read fault of a root's and a child's regions leaves in the page table, and the sections those faults opened; with the image made
/// (`freeze`) or without, which is the locked path: the independent answer.
fn faults_of(freeze: bool, order: &[u64]) -> (Vec<Option<u64>>, u32) {
    use abi::vmo_seals::{GROW, SEAL, SHRINK, WRITE};
    let mut mm = Mm {
        db: FrameDb::new(4000, 2000),
        mem: FakeMem::default(),
    };
    let total = mm.db.free_count();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_n(3).unwrap();
    let root = vmos
        .create_in(&mut jobs, IMAGE, job, vmos.host_uids(1))
        .unwrap();
    for p in 0..IMAGE {
        vmos.write(&mut mm, &mut jobs, root.id, p * PAGE, &[p as u8 + 1])
            .unwrap();
    }
    vmos.seal(root.id, SEAL | WRITE | SHRINK | GROW).unwrap();
    if freeze {
        vmos.freeze_image(&mut mm, root.id).unwrap();
    }
    let uids = vmos.host_uids(2);
    let child = vmos
        .child_prepare_as(
            &mut jobs,
            root.id,
            AT,
            SHOWN,
            job,
            ChildMode::Private,
            false,
            uids,
        )
        .unwrap();
    vmos.child_attach(&mut jobs, child.id, root.id, AT, SHOWN, ChildMode::Private);
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let text = Perms {
        read: true,
        write: false,
        exec: true,
        user: true,
    };
    let far = BASE + 0x100_0000;
    a.map_region(&mut vmos, BASE, IMAGE, root, 0, text).unwrap();
    a.map_region(&mut vmos, far, SHOWN, child, 0, text).unwrap();
    let mut acc = Counting {
        inner: Single::new(&mut mm, &mut vmos, &mut jobs),
        sections: 0,
    };
    for &p in order {
        for (base, pages) in [(BASE, IMAGE), (far, SHOWN)] {
            if p < pages {
                a.handle_fault_flushed_in(&mut acc, base + p * PAGE, Access::Exec, &mut |_| {})
                    .unwrap();
            }
        }
    }
    let sections = acc.sections;
    drop(acc);
    let mut seen = Vec::new();
    for (base, pages) in [(BASE, IMAGE), (far, SHOWN)] {
        for p in 0..pages {
            let t = a.table().translate(&mm, base + p * PAGE);
            seen.push(t.map(|t| {
                // (each entry holds a reference, beside the index's and the image's pin)
                assert!(mm.db.refs(t.pfn).unwrap() >= 2);
                // (PIN1: a frame of the image is never a write-out's to take)
                assert_eq!(mm.db.pins(t.pfn), Some(u32::from(freeze)));
                mm.mem.read_u64(t.pfn << 12) & 0xff
            }));
        }
    }
    a.unmap_region(&mut mm, &mut vmos, &mut jobs, BASE).unwrap();
    a.unmap_region(&mut mm, &mut vmos, &mut jobs, far).unwrap();
    vmos.release(&mut mm, &mut jobs, child.id).unwrap();
    vmos.release(&mut mm, &mut jobs, root.id).unwrap();
    vmos.drain_all(&mut mm, &mut jobs);
    assert!(
        vmos.frozen_image().is_none(),
        "the image goes with its root"
    );
    a.destroy(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(mm.db.free_count(), total, "every frame back, no pin left");
    (seen, sections)
}

/// DL10: a fault on a frozen image, through the root or through a child that shows part of it, opens no family section, and maps what the
/// locked path maps, neighbours and all.
#[test]
fn a_fault_on_a_frozen_image_opens_no_section_and_maps_what_the_locked_path_maps() {
    for order in [&[0u64][..], &[17, 2], &[29, 39, 0, 16], &[35, 31, 5]] {
        let (want, locked) = faults_of(false, order);
        let (got, free) = faults_of(true, order);
        assert_eq!(got, want, "faults at {order:?}");
        assert!(locked > 0, "the locked path takes the family's section");
        assert_eq!(free, 0, "no section for a fault on the image: {order:?}");
    }
}

/// DL10, PIN1: the swap-out sweep does not name the image's pages (they are pinned, so a pick would stage nothing, round after round, and age
/// every program's mappings of them), neither the root's nor those a SNAPSHOT of it moved to a hidden node.
#[test]
fn the_swap_sweep_leaves_the_images_pages_alone() {
    use abi::vmo_seals::{GROW, SEAL, SHRINK, WRITE};
    for snapshot in [false, true] {
        let mut mm = Mm {
            db: FrameDb::new(4000, 2000),
            mem: FakeMem::default(),
        };
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut vmos = Vmos::new();
        vmos.reserve_n(3).unwrap();
        let root = vmos
            .create_in(&mut jobs, PAGES, job, vmos.host_uids(1))
            .unwrap();
        for p in 0..PAGES {
            vmos.write(&mut mm, &mut jobs, root.id, p * PAGE, &[1])
                .unwrap();
        }
        vmos.seal(root.id, SEAL | WRITE | SHRINK | GROW).unwrap();
        vmos.freeze_image(&mut mm, root.id).unwrap();
        if snapshot {
            let uids = vmos.host_uids(2);
            let c = vmos
                .child_prepare(&mut jobs, root.id, 0, PAGES, job, ChildMode::Snapshot, uids)
                .unwrap();
            vmos.child_attach(&mut jobs, c.id, root.id, 0, PAGES, ChildMode::Snapshot);
        }
        vmos.mark_swap_due();
        let picked = vmos.swap_scan(&mut |_| false);
        assert!(
            picked.is_none(),
            "snapshot {snapshot}: {:?}",
            picked.map(|p| p.vmo)
        );
        assert!(!vmos.has_swap(), "and the family's sweep is not due again");
    }
}

/// DL10: the view a region keeps stays right when the region is split, cut, merged and replaced, and when its root is snapshotted: the faults
/// after each map what the locked path maps, with no family section.
#[test]
fn a_regions_view_follows_the_region_operations() {
    let (want, locked) = after_region_ops(false);
    let (got, free) = after_region_ops(true);
    assert_eq!(got, want);
    assert!(locked > 0);
    assert_eq!(free, 0, "no section for a fault on the image");
}

fn after_region_ops(freeze: bool) -> (Vec<Vec<Option<u64>>>, u32) {
    use abi::vmo_seals::{GROW, SEAL, SHRINK, WRITE};
    let mut mm = Mm {
        db: FrameDb::new(4000, 2000),
        mem: FakeMem::default(),
    };
    let total = mm.db.free_count();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_n(3).unwrap();
    let root = vmos
        .create_in(&mut jobs, IMAGE, job, vmos.host_uids(1))
        .unwrap();
    for p in 0..IMAGE {
        vmos.write(&mut mm, &mut jobs, root.id, p * PAGE, &[p as u8 + 1])
            .unwrap();
    }
    vmos.seal(root.id, SEAL | WRITE | SHRINK | GROW).unwrap();
    if freeze {
        vmos.freeze_image(&mut mm, root.id).unwrap();
    }
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let rx = Perms {
        read: true,
        write: false,
        exec: true,
        user: true,
    };
    let r = Perms { exec: false, ..rx };
    // (from page 2 of the VMO, so that a region's page is not the VMO's)
    let pages = IMAGE - 2;
    a.map_region(&mut vmos, BASE, pages, root, 2, rx).unwrap();
    let mut seen = Vec::new();
    let mut sections = 0;
    let mut look = |a: &mut AddressSpace,
                    mm: &mut Mm<FakeMem>,
                    vmos: &mut Vmos,
                    jobs: &mut Jobs,
                    at: &[u64]| {
        let mut acc = Counting {
            inner: Single::new(mm, vmos, jobs),
            sections: 0,
        };
        for &p in at {
            a.handle_fault_flushed_in(&mut acc, BASE + p * PAGE, Access::Read, &mut |_| {})
                .unwrap();
        }
        sections += acc.sections;
        drop(acc);
        seen.push(
            (0..pages)
                .map(|p| {
                    let t = a.table().translate(mm, BASE + p * PAGE);
                    t.map(|t| mm.mem.read_u64(t.pfn << 12) & 0xff)
                })
                .collect(),
        );
    };
    // a split in the middle
    a.protect_range(&mut mm, &mut vmos, &mut jobs, BASE + 5 * PAGE, 3 * PAGE, r)
        .unwrap();
    look(&mut a, &mut mm, &mut vmos, &mut jobs, &[0, 6, 9]);
    // and merged again
    a.protect_range(&mut mm, &mut vmos, &mut jobs, BASE + 5 * PAGE, 3 * PAGE, rx)
        .unwrap();
    look(&mut a, &mut mm, &mut vmos, &mut jobs, &[17]);
    // a hole: the part above starts further into the VMO
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE + 20 * PAGE, 3 * PAGE)
        .unwrap();
    look(&mut a, &mut mm, &mut vmos, &mut jobs, &[23, 33]);
    // a snapshot of the root moves its frames to a hidden node
    let uids = vmos.host_uids(2);
    let c = vmos
        .child_prepare(&mut jobs, root.id, 0, IMAGE, job, ChildMode::Snapshot, uids)
        .unwrap();
    vmos.child_attach(&mut jobs, c.id, root.id, 0, IMAGE, ChildMode::Snapshot);
    look(&mut a, &mut mm, &mut vmos, &mut jobs, &[36]);
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, pages * PAGE)
        .unwrap();
    vmos.release(&mut mm, &mut jobs, c.id).unwrap();
    vmos.release(&mut mm, &mut jobs, root.id).unwrap();
    vmos.drain_all(&mut mm, &mut jobs);
    a.destroy(&mut mm, &mut vmos, &mut jobs);
    assert_eq!(mm.db.free_count(), total, "every frame back, no pin left");
    (seen, sections)
}
