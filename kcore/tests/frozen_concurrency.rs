//! DL10 (INVARIANTS M3): a fault on a frozen image takes the address space's lock and no family's. Under shuttle, against what can take the bytes
//! from under it: the unmap of the region it faults in, the release of the read-only child that shows the image, the removal of the other region
//! and the release of the image's root, with another hart taking every frame that comes free and writing over it.
//!
//! One family: a sealed root that is the frozen image and a read-only child of it. Space 0 maps the root, space 1 the child. The real kernel reads
//! the image through the family cell's pointer, published at each section's end; the model's `Published` is that cell. The oracle: every
//! translation, looked at under its space's lock, shows the byte of the page it stands for, which a frame that had been freed and reused would
//! not.
//!
//! The mutant: the fault has read the image and the region's references are then let go **without the space's lock**, the region still in the
//! space. The frames are freed and reused between the read and the reference, and the oracle catches it. It is what the order "the region goes,
//! under the space's lock, before its reference does" forbids.
//!
//! Run by `make os-test` with `RUSTFLAGS="--cfg shuttle"`; without the cfg this file is empty.
#![cfg(shuttle)]

mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, FaultError, Gone, VmoRef, Vmos};
use kcore::buddy::AuditError;
use kcore::frame::{FrameDb, FrameSource, Pfn, Record};
use kcore::job::{JobId, Jobs, JobsAt, Limits};
use kcore::pagetable::{PageTable, Perms, PhysMem};
use kcore::palloc::Palloc;
use kcore::vmofam::{MemAccess, Sec};
use kcore::Mm;
use shuttle::sync::atomic::AtomicBool;
use shuttle::sync::{Mutex, MutexGuard};
use shuttle::thread;
use std::sync::atomic::Ordering;

const PAGE: u64 = 4096;
const PAGES: u64 = 4;
const BASE: [u64; 2] = [0x4000_0000, 0x5000_0000];
const RANGE: (Pfn, usize) = (0x100, 64);

#[derive(Clone, Copy)]
struct SharedMem(&'static std::sync::Mutex<FakeMem>);

impl PhysMem for SharedMem {
    fn read_u64(&self, pa: u64) -> u64 {
        self.0.lock().unwrap().read_u64(pa)
    }
    fn write_u64(&mut self, pa: u64, value: u64) {
        self.0.lock().unwrap().write_u64(pa, value);
        // (a page-table entry written: another thread may run between the references and the entries, and between two entries)
        thread::yield_now();
    }
}

struct Leaf(&'static std::sync::Mutex<Palloc>);

impl FrameSource for Leaf {
    fn alloc(&mut self, order: usize) -> Option<Pfn> {
        FrameSource::alloc(&mut *self.0.lock().unwrap(), order)
    }
    fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
        FrameSource::alloc_contiguous(&mut *self.0.lock().unwrap(), n)
    }
    fn free(&mut self, pfn: Pfn, order: usize) {
        FrameSource::free(&mut *self.0.lock().unwrap(), pfn, order)
    }
    fn total(&self) -> usize {
        FrameSource::total(&*self.0.lock().unwrap())
    }
    fn free_count(&self) -> usize {
        FrameSource::free_count(&*self.0.lock().unwrap())
    }
    fn has_order(&self, order: usize) -> bool {
        FrameSource::has_order(&*self.0.lock().unwrap(), order)
    }
    fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), AuditError> {
        FrameSource::audit(&*self.0.lock().unwrap(), held)
    }
}

struct Sys {
    leaf: &'static std::sync::Mutex<Palloc>,
    mem: SharedMem,
    records: &'static [Record],
    family: Mutex<(Vmos, Jobs)>,
    /// What the family cell publishes: the image, as each section's end left it (`kernel::vmofam::FamCell::publish_image`).
    published: std::sync::Mutex<Option<Vec<Pfn>>>,
    spaces: [Mutex<AddressSpace>; 2],
    mutant: bool,
    /// The mutant's window: the fault has read the image (`read`), and holds until the references have gone and the frames are reused (`freed`).
    read: AtomicBool,
    freed: AtomicBool,
}

impl Sys {
    fn view(&self) -> Mm<SharedMem> {
        Mm {
            db: FrameDb::over(&[RANGE], self.records, Box::new(Leaf(self.leaf))).unwrap(),
            mem: self.mem,
        }
    }

    /// Every translation of `space` in space `i` shows its page (the caller holds the space's lock).
    fn oracle(&self, mm: &Mm<SharedMem>, space: &AddressSpace, i: usize) {
        for p in 0..PAGES {
            if let Some(t) = space
                .table()
                .translate_unlocked(&self.mem, BASE[i] + p * PAGE)
            {
                let mut b = [0u8; 1];
                self.mem.read_bytes(t.pfn << 12, &mut b);
                assert_eq!(b[0], 10 + p as u8, "a stale frame in space {i} at page {p}");
                assert!(
                    mm.db.refs(t.pfn).is_some_and(|r| r > 0),
                    "a free frame mapped"
                );
            }
        }
    }
}

struct Acc {
    sys: &'static Sys,
    mm: Mm<SharedMem>,
    held: Option<MutexGuard<'static, (Vmos, Jobs)>>,
    image: Vec<Pfn>,
    /// This fault read the image.
    read_image: bool,
    nodes: kcore::hold::UnlinkedNodes,
}

impl Acc {
    fn new(sys: &'static Sys) -> Acc {
        Acc {
            sys,
            mm: sys.view(),
            held: None,
            image: Vec::new(),
            read_image: false,
            nodes: kcore::hold::UnlinkedNodes::default(),
        }
    }

    fn close(&mut self) {
        if let Some(g) = self.held.take() {
            *self.sys.published.lock().unwrap() = g.0.frozen_image().map(<[Pfn]>::to_vec);
        }
    }

    fn section(&mut self) -> Sec<'_, SharedMem> {
        if self.held.is_none() {
            self.held = Some(self.sys.family.lock().unwrap());
        }
        let (vmos, jobs) = &mut **self.held.as_mut().unwrap();
        Sec {
            mm: &mut self.mm,
            vmos,
            jobs,
        }
    }
}

impl Drop for Acc {
    fn drop(&mut self) {
        self.close();
    }
}

impl MemAccess<SharedMem> for Acc {
    fn hold_nodes(&mut self) -> &mut dyn kcore::hold::HoldNodes {
        &mut self.nodes
    }
    fn fam_keyed(&mut self, _r: VmoRef, _key: u64) -> Sec<'_, SharedMem> {
        self.section()
    }
    fn family_of(&mut self, _r: VmoRef) -> Sec<'_, SharedMem> {
        self.section()
    }
    fn frozen_image(&mut self, _key: u64) -> Option<&[Pfn]> {
        let image = self.sys.published.lock().unwrap().clone()?;
        self.image = image;
        self.read_image = true;
        // (the window DL10 adds: the image read, no reference taken yet)
        thread::yield_now();
        if self.sys.mutant && !self.sys.read.swap(true, Ordering::SeqCst) {
            while !self.sys.freed.load(Ordering::SeqCst) {
                thread::yield_now();
            }
        }
        Some(&self.image)
    }
    fn uids(&mut self, n: u64) -> Result<u64, abi::status::Status> {
        Ok(Vmos::default().host_uids(n))
    }
    fn fresh(&mut self) -> Result<Sec<'_, SharedMem>, abi::status::Status> {
        Err(abi::status::Status::NoMemory)
    }
    fn jobs(&mut self) -> &Jobs {
        self.section();
        &self.held.as_ref().unwrap().1
    }
    fn ledger(&mut self) -> &mut dyn JobsAt {
        self.section().jobs
    }
    fn end(&mut self) {
        self.close();
    }
    fn mm(&mut self) -> &mut Mm<SharedMem> {
        &mut self.mm
    }
    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<SharedMem>) {
        if self.held.is_none() {
            self.held = Some(self.sys.family.lock().unwrap());
        }
        (&mut self.held.as_mut().unwrap().1, &mut self.mm)
    }
    fn transit(&mut self, _delta: i64) {}
    fn notices(&mut self) -> Option<Sec<'_, SharedMem>> {
        None
    }
    fn reclaimable(&mut self) -> Option<Sec<'_, SharedMem>> {
        None
    }
    fn swappable(&mut self) -> Option<Sec<'_, SharedMem>> {
        None
    }
}

/// Fault every page of space `i`'s region, then look at the space (the space's lock held from the fault to the look, as the hart that runs on).
fn toucher(sys: &'static Sys, i: usize) {
    for p in 0..PAGES {
        let mut space = sys.spaces[i].lock().unwrap();
        let mut acc = Acc::new(sys);
        let r =
            space.handle_fault_flushed_in(&mut acc, BASE[i] + p * PAGE, Access::Read, &mut |_| {});
        match r {
            Ok(_) | Err(FaultError::NoRegion) => {}
            Err(e) => panic!("a fault on frozen bytes: {e:?}"),
        }
        // (the image a fault read is there until the fault is over: its region keeps the root; the kernel's reader holds a pointer into it)
        if acc.read_image && !sys.mutant {
            assert!(
                sys.published.lock().unwrap().is_some(),
                "the image went under a fault that reads it"
            );
        }
        drop(acc);
        sys.oracle(&sys.view(), &space, i);
    }
}

/// Unmap space `i`'s region as the kernel does: the region and its entries go under the space's lock, its reference after it; then the handle.
fn remover(sys: &'static Sys, i: usize, vmo: VmoRef) {
    let mut gone = Gone::new();
    {
        let mut space = sys.spaces[i].lock().unwrap();
        let mut acc = Acc::new(sys);
        let len = PAGES * PAGE;
        space.unmap_begin_in(&mut acc, BASE[i], len).unwrap();
        while !space
            .unmap_step_in(&mut acc, BASE[i], BASE[i] + len, 1, 16, &mut gone)
            .0
        {}
    }
    let mut acc = Acc::new(sys);
    while gone.release_one(&mut acc) {}
    let s = acc.fam(vmo);
    s.vmos.release(s.mm, s.jobs, vmo.id).unwrap();
}

/// Take every free frame and write over it: what a freed frame's next holder does. Given back after.
fn reuse(sys: &'static Sys) {
    let mut mm = sys.view();
    let mut taken = Vec::new();
    while let Some(f) = mm.db.alloc() {
        mm.mem.write_bytes(f << 12, &[0xee]);
        taken.push(f);
        thread::yield_now();
    }
    for f in taken {
        mm.db.dec(f).unwrap();
    }
}

fn run(mutant: bool) {
    let leaf: &'static std::sync::Mutex<Palloc> = Box::leak(Box::new(std::sync::Mutex::new(
        Palloc::new(RANGE.0, RANGE.1),
    )));
    let mem = SharedMem(Box::leak(Box::new(std::sync::Mutex::new(
        FakeMem::default(),
    ))));
    let records: &'static [Record] = Box::leak((0..RANGE.1).map(|_| Record::new()).collect());
    let mut mm = Mm {
        db: FrameDb::over(&[RANGE], records, Box::new(Leaf(leaf))).unwrap(),
        mem,
    };
    let total = mm.db.free_count();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_n(3).unwrap();
    let root = vmos
        .create_in(&mut jobs, PAGES, job, vmos.host_uids(1))
        .unwrap();
    for p in 0..PAGES {
        vmos.write(&mut mm, &mut jobs, root.id, p * PAGE, &[10 + p as u8])
            .unwrap();
    }
    use abi::vmo_seals::{GROW, SEAL, SHRINK, WRITE};
    vmos.seal(root.id, SEAL | WRITE | SHRINK | GROW).unwrap();
    vmos.freeze_image(&mut mm, root.id).unwrap();
    let uids = vmos.host_uids(2);
    let child = vmos
        .child_prepare_as(
            &mut jobs,
            root.id,
            0,
            PAGES,
            job,
            ChildMode::Private,
            false,
            uids,
        )
        .unwrap();
    vmos.child_attach(&mut jobs, child.id, root.id, 0, PAGES, ChildMode::Private);
    let mut spaces = [0, 1].map(|_| AddressSpace::new(PageTable::new(&mut mm).unwrap()));
    let r = Perms {
        read: true,
        write: false,
        exec: false,
        user: true,
    };
    spaces[0]
        .map_region(&mut vmos, BASE[0], PAGES, root, 0, r)
        .unwrap();
    spaces[1]
        .map_region(&mut vmos, BASE[1], PAGES, child, 0, r)
        .unwrap();
    let published = std::sync::Mutex::new(vmos.frozen_image().map(<[Pfn]>::to_vec));
    drop(mm);
    let sys: &'static Sys = Box::leak(Box::new(Sys {
        leaf,
        mem,
        records,
        family: Mutex::new((vmos, jobs)),
        published,
        spaces: spaces.map(Mutex::new),
        mutant,
        read: AtomicBool::new(false),
        freed: AtomicBool::new(false),
    }));
    if mutant {
        let image = sys.published.lock().unwrap().clone().unwrap();
        let t = thread::spawn(move || toucher(sys, 1));
        while !sys.read.load(Ordering::SeqCst) {
            thread::yield_now();
        }
        {
            // (every reference, the regions' too, with the regions still in their spaces and no space's lock)
            let mut acc = Acc::new(sys);
            let s = acc.fam(root);
            for id in [child.id, child.id, root.id, root.id] {
                s.vmos.release(s.mm, s.jobs, id).unwrap();
            }
        }
        // (the image's frames to their next holder; the others go back, for the fault's page tables)
        let mut mm = sys.view();
        let mut held = Vec::new();
        while let Some(f) = mm.db.alloc() {
            held.push(f);
        }
        let mut reused = 0;
        for f in held {
            if image.contains(&f) {
                mm.mem.write_bytes(f << 12, &[0xee]);
                reused += 1;
            } else {
                mm.db.dec(f).unwrap();
            }
        }
        assert_eq!(reused, image.len(), "every frame of the image was free");
        sys.freed.store(true, Ordering::SeqCst);
        t.join().unwrap();
        return;
    }
    let hs = [
        thread::spawn(move || toucher(sys, 0)),
        thread::spawn(move || toucher(sys, 1)),
        thread::spawn(move || remover(sys, 1, child)),
        thread::spawn(move || remover(sys, 0, root)),
        thread::spawn(move || reuse(sys)),
    ];
    for h in hs {
        h.join().unwrap();
    }
    let mut mm = sys.view();
    let mut fam = sys.family.lock().unwrap();
    let (vmos, jobs) = &mut *fam;
    assert!(vmos.is_empty(), "the root and the child are gone");
    assert!(vmos.frozen_image().is_none(), "and the image with its root");
    for s in &sys.spaces {
        let t = core::mem::replace(
            &mut *s.lock().unwrap(),
            AddressSpace::new(PageTable::from_root(0)),
        );
        t.destroy(&mut mm, &mut Vmos::new(), jobs);
    }
    assert_eq!(mm.db.free_count(), total, "no frame left");
}

#[test]
fn a_fault_on_a_frozen_image_races_unmap_and_release_and_maps_no_freed_frame() {
    shuttle::check_random(|| run(false), 2000);
}

/// The negative control: the regions' references let go with no space's lock while the fault holds the frames it read.
#[test]
#[should_panic(expected = "stale frame")]
fn references_let_go_without_the_space_lock_are_caught() {
    shuttle::check_random(|| run(true), 100);
}
