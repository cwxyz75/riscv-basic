//! T305 B (KERNEL-V1-SPEC 4.3, OD213 (7)): one lock per VMO family, under shuttle. Each family's store is behind a lock of its own and the
//! ledger and the frames behind another, taken after it, as the kernel's `vmofam::Session` takes them: a section is one family, then the
//! shared state, and asking for another family ends it (never two families held). Four model threads (harts) race:
//!
//! - family A: write faults on a source and its snapshot child (each mapped in its own space), with the copy log synced under A (COW1);
//! - family B: `vmo_create_child` of a VMO, then a decommit of the parent's pages under it, the child still reading the snapshot;
//! - `pager_supply`'s two phases (`kcore::vmofam::supply`): pages of a source in family D move to a pager's VMO in family C, a batch at a time,
//!   out of D, into C, back to D, the frames in transit between the sections;
//! - a read fault on the pager's VMO (the supply's target) through its mapping: absent (the pager is owed it) or the supplied contents.
//!
//! After every step a checker takes every lock (an oracle: the system never does) and checks that the frames in use are exactly the families'
//! published totals, the frames in transit, the page tables and the zero frame (no frame lost or counted twice, J6), and that every translation
//! of family A shows what its writer wrote (COW1). At the end everything is released and no frame or charge is left.
//!
//! Run by `make os-test` with `RUSTFLAGS="--cfg shuttle"`; without the cfg this file is empty.
#![cfg(shuttle)]

mod common;
use common::FakeMem;
use kcore::aspace::{
    invalidate_copies, Access, AddressSpace, ChildMode, FaultError, VmoTotals, Vmos,
};
use kcore::frame::{FrameDb, Pfn};
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms, PhysMem};
use kcore::vmofam::{MemAccess, Sec};
use kcore::Mm;
use shuttle::sync::{Arc, Mutex, MutexGuard};
use shuttle::thread;

const PAGE: u64 = 4096;
const PAGES: u64 = 4;
/// Where each space maps its member: space 0 A's source, space 1 A's child, space 2 the pager's VMO.
const BASE: [u64; 3] = [
    0xffff_ffd0_0000_0000,
    0xffff_ffd0_0100_0000,
    0xffff_ffd0_0200_0000,
];
const FAMS: usize = 4;
const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const D: usize = 3;

/// The ledger and the frames (`JOBS`, `FRAME`), and the frames between two families.
struct Shared {
    mm: Mm<FakeMem>,
    jobs: Jobs,
    transit: i64,
}

struct Sys {
    spaces: Vec<Mutex<AddressSpace>>,
    fams: Vec<Mutex<Vmos>>,
    shared: Mutex<Shared>,
    /// What each page of A's two members must read (the source, the child), written under the spaces' locks.
    expect: Mutex<[[u8; PAGES as usize]; 2]>,
}

/// One family at a time, then the shared state: the kernel's `Session`, over the model's locks.
struct Acc<'a> {
    sys: &'a Sys,
    // (dropped in this order: the shared state, then the family)
    shared: Option<MutexGuard<'a, Shared>>,
    fam: Option<(usize, MutexGuard<'a, Vmos>)>,
    transit: i64,
}

impl<'a> Acc<'a> {
    fn new(sys: &'a Sys) -> Acc<'a> {
        Acc {
            sys,
            shared: None,
            fam: None,
            transit: 0,
        }
    }

    /// End the section: the frames it moved between families counted with the shared state held, then both let go.
    fn close(&mut self) {
        if let Some(s) = self.shared.as_mut() {
            s.transit += self.transit;
        }
        self.transit = 0;
        self.shared = None;
        self.fam = None;
    }

    fn tail(&mut self) {
        if self.shared.is_none() {
            self.shared = Some(self.sys.shared.lock().unwrap());
        }
    }
}

impl Drop for Acc<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

impl MemAccess<FakeMem> for Acc<'_> {
    fn fam_keyed(&mut self, id: u64, key: u64) -> Sec<'_, FakeMem> {
        // (a family's key is its tag here; a lookup by id reads the tag in its high half)
        let i = if key != 0 { key } else { id >> 32 } as usize - 1;
        if self.fam.as_ref().map(|f| f.0) != Some(i) {
            self.close();
            self.fam = Some((i, self.sys.fams[i].lock().unwrap()));
            self.tail();
        }
        let sh = &mut **self.shared.as_mut().unwrap();
        let (_, g) = self.fam.as_mut().unwrap();
        Sec {
            mm: &mut sh.mm,
            vmos: &mut **g,
            jobs: &mut sh.jobs,
        }
    }
    fn fresh(&mut self) -> Result<Sec<'_, FakeMem>, abi::status::Status> {
        Err(abi::status::Status::NoMemory) // (the families are made before the threads start)
    }
    fn jobs(&mut self) -> &mut Jobs {
        self.tail();
        &mut self.shared.as_mut().unwrap().jobs
    }
    fn mm(&mut self) -> &mut Mm<FakeMem> {
        self.tail();
        &mut self.shared.as_mut().unwrap().mm
    }
    fn jobs_mm(&mut self) -> (&mut Jobs, &mut Mm<FakeMem>) {
        self.tail();
        let s = &mut **self.shared.as_mut().unwrap();
        (&mut s.jobs, &mut s.mm)
    }
    fn transit(&mut self, delta: i64) {
        self.transit += delta;
    }
    fn copies(&mut self) -> Option<Sec<'_, FakeMem>> {
        None // (family A's copy log is synced by its writer, under A)
    }
}

impl Sys {
    /// Every lock, in the order (spaces, families, the shared state): the frames in use are the families' totals, the frames in transit, the
    /// tables and the zero frame (J6), and every translation of A shows what its writer wrote (COW1).
    fn check(&self) {
        let spaces: Vec<_> = self.spaces.iter().map(|s| s.lock().unwrap()).collect();
        let mut fams: Vec<_> = self.fams.iter().map(|f| f.lock().unwrap()).collect();
        let sh = self.shared.lock().unwrap();
        let expect = self.expect.lock().unwrap();
        let mut t = VmoTotals::default();
        for f in &mut fams {
            t += f.totals();
        }
        let tables: u64 = spaces
            .iter()
            .map(|s| s.table().table_frames(&sh.mm.mem, false))
            .sum();
        let used = (sh.mm.db.total() - sh.mm.db.free_count()) as u64;
        assert_eq!(
            used as i64,
            t.frames as i64 + sh.transit + tables as i64 + 1,
            "frames in use = the families' totals + in transit + tables + the zero frame"
        );
        for m in 0..2 {
            for p in 0..PAGES {
                if let Some(tr) = spaces[m].table().translate(&sh.mm, BASE[m] + p * PAGE) {
                    let mut b = [0u8; 1];
                    sh.mm.mem.read_bytes(tr.pfn << 12, &mut b);
                    assert_eq!(b[0], expect[m][p as usize], "A member {m} page {p} (COW1)");
                }
            }
        }
    }
}

/// A write of `v` to page `page` of A's member `m` (space `m`), the way hardware does it: a write fault until the translation allows it, the
/// copy log synced under A after each fault.
fn store(sys: &Sys, a_src: u64, m: usize, page: u64, v: u8) {
    let mut s0 = sys.spaces[0].lock().unwrap();
    let mut s1 = sys.spaces[1].lock().unwrap();
    let mut acc = Acc::new(sys);
    let va = BASE[m] + page * PAGE;
    for _ in 0..4 {
        let space = if m == 0 { &mut *s0 } else { &mut *s1 };
        if let Some(t) = space.table().translate(acc.mm(), va) {
            if t.perms.write {
                acc.mm().mem.write_bytes(t.pfn << 12, &[v]);
                sys.expect.lock().unwrap()[m][page as usize] = v;
                return;
            }
        }
        space
            .handle_fault_mapped_in(&mut acc, va, Access::Write)
            .unwrap();
        let f = acc.fam(a_src);
        invalidate_copies([&mut *s0, &mut *s1].into_iter(), f.mm, f.vmos);
    }
    panic!("the store never resolved");
}

fn run() {
    let mut mm = Mm {
        db: FrameDb::new(0, 400),
        mem: FakeMem::default(),
    };
    let total = mm.db.free_count();
    let zero: Pfn = mm.db.alloc().unwrap();
    mm.mem.zero_frame(zero);
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut fams: Vec<Vmos> = (1..=FAMS as u32)
        .map(|tag| Vmos::new_family(tag, u64::from(tag), Some(zero)))
        .collect();
    let mut spaces: Vec<AddressSpace> = (0..3)
        .map(|_| AddressSpace::new(PageTable::new(&mut mm).unwrap()))
        .collect();
    // A: a source written, a snapshot child of it; each mapped in its own space
    let a_src = fams[A].create_in(&mut jobs, PAGES, job).unwrap();
    for p in 0..PAGES {
        fams[A]
            .write(&mut mm, &mut jobs, a_src, p * PAGE, &[10 + p as u8])
            .unwrap();
    }
    fams[A].reserve_n(2).unwrap();
    let a_child = fams[A]
        .child_prepare(&mut jobs, a_src, 0, PAGES, job, ChildMode::Snapshot)
        .unwrap();
    fams[A].child_attach(&mut jobs, a_child, a_src, 0, PAGES, ChildMode::Snapshot);
    spaces[0]
        .map_region(&mut fams[A], BASE[0], PAGES, a_src, 0, Perms::RW)
        .unwrap();
    spaces[1]
        .map_region(&mut fams[A], BASE[1], PAGES, a_child, 0, Perms::RW)
        .unwrap();
    // B: a VMO written (its child is made by a thread)
    let b_vmo = fams[B].create_in(&mut jobs, PAGES, job).unwrap();
    for p in 0..PAGES {
        fams[B]
            .write(&mut mm, &mut jobs, b_vmo, p * PAGE, &[50 + p as u8])
            .unwrap();
    }
    // C: a pager's VMO, mapped in space 2; D: the supply's source, written
    let pager = 7;
    let c_vmo = fams[C].create_pager_in(&mut jobs, PAGES, job, pager, 0);
    spaces[2]
        .map_region(&mut fams[C], BASE[2], PAGES, c_vmo, 0, Perms::R)
        .unwrap();
    let d_vmo = fams[D].create_in(&mut jobs, PAGES, job).unwrap();
    for p in 0..PAGES {
        fams[D]
            .write(&mut mm, &mut jobs, d_vmo, p * PAGE, &[90 + p as u8])
            .unwrap();
    }
    let sys = Arc::new(Sys {
        spaces: spaces.into_iter().map(Mutex::new).collect(),
        fams: fams.into_iter().map(Mutex::new).collect(),
        shared: Mutex::new(Shared {
            mm,
            jobs,
            transit: 0,
        }),
        expect: Mutex::new([[10, 11, 12, 13], [10, 11, 12, 13]]),
    });
    sys.check();
    let mut hs = vec![];
    // family A: writes through both members
    {
        let sys = sys.clone();
        hs.push(thread::spawn(move || {
            for (step, (m, page)) in [(1usize, 0u64), (0, 0), (1, 2), (0, 3)]
                .into_iter()
                .enumerate()
            {
                store(&sys, a_src, m, page, 100 + step as u8);
                sys.check();
            }
        }));
    }
    // family B: a snapshot child, then the parent's first two pages decommitted; the child still reads the snapshot
    let b_child = {
        let sys = sys.clone();
        thread::spawn(move || {
            let child = {
                let mut acc = Acc::new(&sys);
                let f = acc.fam(b_vmo);
                f.vmos.reserve_n(2).unwrap();
                let c = f
                    .vmos
                    .child_prepare(f.jobs, b_vmo, 0, PAGES, job, ChildMode::Snapshot)
                    .unwrap();
                f.vmos
                    .child_attach(f.jobs, c, b_vmo, 0, PAGES, ChildMode::Snapshot);
                c
            };
            sys.check();
            {
                let mut acc = Acc::new(&sys);
                let f = acc.fam(b_vmo);
                f.vmos.decommit(f.mm, f.jobs, b_vmo, 0, 2).unwrap();
            }
            sys.check();
            let mut acc = Acc::new(&sys);
            let f = acc.fam(child);
            for p in 0..PAGES {
                let mut b = [0u8; 1];
                f.vmos.read(f.mm, child, p * PAGE, &mut b).unwrap();
                assert_eq!(b[0], 50 + p as u8, "B's child page {p} keeps the snapshot");
            }
            child
        })
    };
    // the supply, two-phase: D's pages to C's
    let supplied = {
        let sys = sys.clone();
        thread::spawn(move || {
            let mut acc = Acc::new(&sys);
            let r = kcore::vmofam::supply(&mut acc, (c_vmo, 0), PAGES, (d_vmo, 0));
            drop(acc);
            sys.check();
            r
        })
    };
    // a read fault on the supply's target: owed by the pager, or the supplied page
    {
        let sys = sys.clone();
        hs.push(thread::spawn(move || {
            for p in [1u64, 3] {
                let mut s2 = sys.spaces[2].lock().unwrap();
                let mut acc = Acc::new(&sys);
                match s2.handle_fault_mapped_in(&mut acc, BASE[2] + p * PAGE, Access::Read) {
                    Ok(_) => {
                        let t = s2.table().translate(acc.mm(), BASE[2] + p * PAGE).unwrap();
                        let mut b = [0u8; 1];
                        acc.mm().mem.read_bytes(t.pfn << 12, &mut b);
                        assert_eq!(b[0], 90 + p as u8, "the target's page {p} is the source's");
                    }
                    Err(FaultError::NeedPager(n)) => {
                        assert_eq!((n.vmo, n.page), (c_vmo, p));
                        let f = acc.fam(c_vmo);
                        let _ = f.vmos.take_need();
                    }
                    Err(e) => panic!("the target's fault: {e:?}"),
                }
                drop(acc);
                drop(s2);
                sys.check();
            }
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    let b_child = b_child.join().unwrap();
    assert_eq!(supplied.join().unwrap(), Ok(PAGES), "every page supplied");
    sys.check();
    // the target reads the source's pages now, through its mapping
    {
        let mut s2 = sys.spaces[2].lock().unwrap();
        let mut acc = Acc::new(&sys);
        for p in 0..PAGES {
            s2.handle_fault_mapped_in(&mut acc, BASE[2] + p * PAGE, Access::Read)
                .unwrap();
            let t = s2.table().translate(acc.mm(), BASE[2] + p * PAGE).unwrap();
            let mut b = [0u8; 1];
            acc.mm().mem.read_bytes(t.pfn << 12, &mut b);
            assert_eq!(b[0], 90 + p as u8);
        }
    }
    sys.check();
    // everything goes: no frame and no charge is left
    let Sys {
        spaces,
        fams,
        shared,
        ..
    } = Arc::try_unwrap(sys).ok().unwrap();
    let mut fams: Vec<Vmos> = fams.into_iter().map(|f| f.into_inner().unwrap()).collect();
    let Shared {
        mut mm,
        mut jobs,
        transit,
    } = shared.into_inner().unwrap();
    assert_eq!(transit, 0, "nothing is left in transit");
    let mut spaces: Vec<AddressSpace> = spaces
        .into_iter()
        .map(|s| s.into_inner().unwrap())
        .collect();
    spaces[0]
        .unmap_region(&mut mm, &mut fams[A], &mut jobs, BASE[0])
        .unwrap();
    spaces[1]
        .unmap_region(&mut mm, &mut fams[A], &mut jobs, BASE[1])
        .unwrap();
    spaces[2]
        .unmap_region(&mut mm, &mut fams[C], &mut jobs, BASE[2])
        .unwrap();
    for (f, id) in [
        (A, a_src),
        (A, a_child),
        (B, b_vmo),
        (B, b_child),
        (C, c_vmo),
        (D, d_vmo),
    ] {
        fams[f].release(&mut mm, &mut jobs, id).unwrap();
    }
    for f in fams.iter_mut() {
        f.drain_all(&mut mm, &mut jobs);
        assert!(f.is_empty(), "every family is empty");
    }
    for s in spaces {
        s.destroy(&mut mm, &mut Vmos::new(), &mut jobs);
    }
    let _ = mm.db.dec(zero);
    assert_eq!(mm.db.free_count(), total, "no frame left");
    assert_eq!(
        jobs.usage(job).unwrap().get(Resource::Pages),
        0,
        "no charge left"
    );
}

#[test]
fn families_with_their_own_locks_lose_no_frame_and_keep_cow1() {
    shuttle::check_random(run, 300);
}
