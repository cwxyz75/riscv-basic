//! ODV4 (H7, P19, OD170): the store split into the unit (`IOMMU`) and a lock per domain (`IODOM`), on one domain, with loom exploring the schedules of three
//! threads as the kernel runs them:
//!
//! * a map's steps: `IODOM` per step, and `IOMMU` inside the last to submit its invalidation and fence;
//! * a destroy: its step 1 (`IODOM`, then `IOMMU` inside: the quarantine and the fence), then (the fence seen done, with no lock) its completion (`IODOM`, then
//!   `IOMMU` inside: the soft-context id, the slot, the index);
//! * a fault record's two holds: `IOMMU` (the record's domain from the unit's index), then, let go, `IODOM` (the record into the ring).
//!
//! Properties: no record lands in the ring of a domain whose destruction has begun (`Io::fault_audit`); a map that loses to the destruction ends BAD_STATE
//! (refused, or rolled back) or `Dropped` (OD170); the lock order is never inverted (each thread's takes checked: `IODOM` never under `IOMMU`, never two `IODOM`).
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test iodomain_cells --target-dir target/loom
//! Negative control: `--features fault-fault-store-any-state` (the fault's second hold does not look at the domain's state again): a record lands in a
//! detaching domain's ring, and this fails.
#![cfg(loom)]

use iommucore::cmdq::CmdQueue;
use iommucore::ddt::{Ddt, Format, Levels};
use iommucore::faultq::{FaultRecord, TransactionType};
use iommucore::iopt::{Access, Iopt, PtMode};
use iommucore::{PhysMem64, Regs, TableFrames};
use kcore::iodomain::*;
use kcore::job::JobId;
use loom::sync::{Arc, Mutex, MutexGuard};
use loom::thread;
use std::cell::Cell;
use std::collections::HashMap;

const DID: u32 = 3;
const SLOTS: u32 = 64;
const ENTRIES: u32 = 64;

/// Physical memory (the directory, the tables, the queue): a map of words behind a host mutex (never held across a step of the model).
#[derive(Default)]
struct Mem(std::sync::Mutex<HashMap<u64, u64>>);

impl PhysMem64 for Mem {
    fn read(&self, pa: u64) -> u64 {
        *self.0.lock().unwrap().get(&pa).unwrap_or(&0)
    }
    fn write(&self, pa: u64, v: u64) {
        self.0.lock().unwrap().insert(pa, v);
    }
    fn fetch_or(&self, pa: u64, b: u64) -> u64 {
        let mut m = self.0.lock().unwrap();
        let o = *m.get(&pa).unwrap_or(&0);
        m.insert(pa, o | b);
        o
    }
    fn fetch_and(&self, pa: u64, b: u64) -> u64 {
        let mut m = self.0.lock().unwrap();
        let o = *m.get(&pa).unwrap_or(&0);
        m.insert(pa, o & b);
        o
    }
}

/// Frames from a counter (never given back: the model's frames are plenty).
struct Frames(std::sync::atomic::AtomicU64);

impl TableFrames for &Frames {
    fn alloc(&mut self) -> Option<u64> {
        Some(self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) << 12)
    }
    fn free(&mut self, _pa: u64) {}
}

impl IoFrames for &Frames {
    fn alloc_root(&mut self) -> Option<u64> {
        let f = self.0.fetch_add(8, std::sync::atomic::Ordering::Relaxed);
        Some(f.div_ceil(4) * 4 << 12)
    }
    fn free_root(&mut self, _pa: u64) {}
    fn alloc_msi(&mut self) -> Option<u64> {
        let f = self.0.fetch_add(16, std::sync::atomic::Ordering::Relaxed);
        Some(f.div_ceil(8) * 8 << 12)
    }
    fn free_msi(&mut self, _pa: u64) {}
}

/// The IOMMU's registers as the model needs them: a head that never moves (nothing is consumed), a tail written.
#[derive(Default)]
struct Regs0;

impl Regs for Regs0 {
    fn read32(&mut self, _offset: usize) -> u32 {
        0
    }
    fn write32(&mut self, _offset: usize, _value: u32) {}
    fn read64(&mut self, _offset: usize) -> u64 {
        0
    }
    fn write64(&mut self, _offset: usize, _value: u64) {}
}

loom::thread_local! {
    /// The classes this thread holds: 1 a domain's `IODOM`, 2 the unit's `IOMMU` (the order's oracle).
    static HELD: Cell<(u32, u32)> = Cell::new((0, 0));
}

fn take(class: u32) {
    HELD.with(|h| {
        let (iodom, iommu) = h.get();
        match class {
            1 => {
                assert_eq!(iommu, 0, "IODOM taken under IOMMU: the order inverted");
                assert_eq!(iodom, 0, "two IODOM held");
                h.set((1, iommu));
            }
            _ => {
                assert_eq!(iommu, 0, "IOMMU taken twice");
                h.set((iodom, 1));
            }
        }
    });
}

fn release(class: u32) {
    HELD.with(|h| {
        let (iodom, iommu) = h.get();
        h.set(if class == 1 { (0, iommu) } else { (iodom, 0) });
    });
}

/// A domain's lock: the model checker's mutex, its takes checked against the order.
struct Lock(Mutex<DomSlot>);

struct G<'a>(MutexGuard<'a, DomSlot>);

impl Drop for G<'_> {
    fn drop(&mut self) {
        release(1);
    }
}

impl std::ops::Deref for G<'_> {
    type Target = DomSlot;
    fn deref(&self) -> &DomSlot {
        &self.0
    }
}

impl std::ops::DerefMut for G<'_> {
    fn deref_mut(&mut self) -> &mut DomSlot {
        &mut self.0
    }
}

impl DomLock for Lock {
    type Guard<'a> = G<'a>;
    fn lock(&self) -> G<'_> {
        take(1);
        G(self.0.lock().unwrap())
    }
}

/// The cells, all made at the start (the kernel's chunks are published by the create's first hold; here they exist).
struct Dir(Vec<DomainCell<Lock>>);

impl DomDir for Dir {
    type L = Lock;
    fn cell(&self, s: u32) -> Option<&DomainCell<Lock>> {
        self.0.get(s as usize)
    }
    fn publish(&self, s: u32) -> bool {
        s < SLOTS
    }
}

/// The machine: the unit under its lock, the cells, the shared words, memory and frames.
struct K {
    unit: Mutex<(IoUnit, Regs0)>,
    dir: Dir,
    sh: IoShared,
    mem: Mem,
    frames: Frames,
}

/// The unit's lock as a step reaches it: taken at the first `get`, `PUSHED` published and let go at `let_go`.
struct LoomUnit<'a> {
    k: &'a K,
    g: Option<MutexGuard<'a, (IoUnit, Regs0)>>,
}

impl UnitAt<Regs0> for LoomUnit<'_> {
    fn get(&mut self) -> (&mut IoUnit, &mut Regs0) {
        if self.g.is_none() {
            take(2);
            self.g = Some(self.k.unit.lock().unwrap());
        }
        let g = self.g.as_mut().unwrap();
        let (u, r) = &mut **g;
        (u, r)
    }
    fn let_go(&mut self) {
        if let Some(mut g) = self.g.take() {
            g.0.publish(&self.k.sh);
            drop(g);
            release(2);
        }
    }
}

impl K {
    fn io<T>(&self, f: impl FnOnce(&mut Io<'_, Dir, Regs0>) -> T) -> T {
        let mut u = LoomUnit { k: self, g: None };
        let mut io = Io {
            dir: &self.dir,
            sh: &self.sh,
            unit: &mut u,
        };
        f(&mut io)
    }
}

/// A unit with one domain for `DID`, attached, and the pages a map of two pages writes.
fn machine() -> (Arc<K>, DomainId) {
    let mem = Mem::default();
    let frames = Frames(std::sync::atomic::AtomicU64::new(0x8_0000));
    let mut f = &frames;
    let dir = f.alloc().unwrap();
    let cq = f.alloc().unwrap();
    let q = f.alloc_root().unwrap();
    let ddt = Ddt::new(&mem, dir, Levels::One, Format::Extended).unwrap();
    let cmdq = CmdQueue::new(cq, ENTRIES).unwrap();
    let quarantine = Iopt::new(&mem, q, PtMode::Sv39x4).unwrap();
    let unit = IoUnit::new(ddt, cmdq, &quarantine, 0x5eed, SLOTS).unwrap();
    let k = Arc::new(K {
        unit: Mutex::new((unit, Regs0)),
        dir: Dir((0..SLOTS)
            .map(|_| DomainCell::new(Lock(Mutex::new(DomSlot::empty()))))
            .collect()),
        sh: IoShared::new(ENTRIES, SLOTS),
        mem,
        frames,
    });
    let d = k.io(|io| {
        let mut f = &k.frames;
        io.create(&k.mem, &mut f, DID, JobId::ROOT).unwrap().0
    });
    (k, d)
}

fn fault() -> FaultRecord {
    let mut r = FaultRecord::decode([0; 4]);
    r.device_id = DID;
    r.iotval = 0x1_0000_0000_0000;
    r.cause = 21;
    r.ttype = TransactionType::UntranslatedWrite;
    r
}

/// How a map ended.
#[derive(Debug, PartialEq, Eq)]
enum Map {
    Done,
    BadState,
    Dropped,
    Other(String),
}

fn map(k: &K, d: DomainId, pages: u64) -> Map {
    let rec = Record::new(
        kcore::aspace::VmoRef { id: 1, uid: 1 },
        0,
        pages,
        Access::ReadWrite,
    )
    .unwrap();
    let pfns: Vec<u64> = (0..pages).map(|i| 0x9_0000 + i).collect();
    let mut cur = match k.io(|io| io.map_begin(d, rec)) {
        Ok(c) => c,
        Err(MapFailed::Refused(IoError::BadState, _)) => return Map::BadState,
        Err(e) => return Map::Other(format!("{e:?}")),
    };
    // (loom switches at a yield: the destruction may come between the map's holds)
    thread::yield_now();
    loop {
        let chunk = match cur.next_frames() {
            Some((first, n)) => &pfns[first as usize..(first + n) as usize],
            None => &[][..],
        };
        let mut f = &k.frames;
        match k.io(|io| io.map_step(&k.mem, &mut f, cur, chunk)) {
            MapStep::More(c) => {
                cur = c;
                thread::yield_now();
            }
            MapStep::Done(_) => return Map::Done,
            MapStep::Failed(MapFailed::RolledBack {
                error: IoError::BadState,
                ..
            }) => return Map::BadState,
            MapStep::Failed(MapFailed::Dropped { .. }) => return Map::Dropped,
            MapStep::Failed(e) => return Map::Other(format!("{e:?}")),
        }
    }
}

/// A map of two pages: its begin and one step.
#[test]
fn a_map_a_destroy_and_a_fault_on_one_domain() {
    run(2);
}

/// A map of `RANGE_STEP + 1` pages: two steps, so a destruction between them makes the map roll back the leaves it wrote (or, completed, drop them).
#[test]
fn a_map_in_steps_a_destroy_and_a_fault_on_one_domain() {
    run(RANGE_STEP + 1);
}

fn run(pages: u64) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(2);
    b.check(move || {
        let (k, d) = machine();
        let mapper = {
            let k = k.clone();
            thread::spawn(move || map(&k, d, pages))
        };
        let faulter = {
            let k = k.clone();
            thread::spawn(move || {
                // (the kernel's handler: the record and its domain under `IOMMU`, then the ring under the domain's own lock)
                let (dom, _) = {
                    let mut u = LoomUnit { k: &k, g: None };
                    let x = u.get().0.fault_lookup(&fault(), 0, 1000);
                    u.let_go();
                    x
                };
                thread::yield_now();
                dom.and_then(|d| k.io(|io| io.fault_store(d, fault())))
            })
        };
        // the destroyer: step 1, then (the fence seen done with no lock: the model's IOMMU consumed everything) the completion
        let x = k.io(|io| io.destroy(&k.mem, d, false));
        let x = x.expect("the domain was attached");
        let audit = k
            .io(|io| io.fault_audit(d))
            .expect("the domain is still in its slot");
        assert_eq!(
            audit,
            (0, false),
            "no record stored after the destruction began"
        );
        thread::yield_now();
        let pushed = k.sh.pushed();
        let seen =
            k.sh.fence_look(x.ticket(), || (pushed % u64::from(ENTRIES)) as u32, || 0);
        let det = if seen == Fence::Done {
            k.io(|io| io.destroy_complete(&x))
        } else {
            Ok(None)
        };
        let m = mapper.join().unwrap();
        let stored = faulter.join().unwrap();
        assert!(
            matches!(m, Map::Done | Map::BadState | Map::Dropped),
            "a map that met a destruction: {m:?}"
        );
        // whatever the order, no record is in a detaching domain's ring (the domain out of its slot, or still in it)
        let n = match &det {
            Ok(Some(det)) => det.fault_audit(),
            _ => k.io(|io| io.fault_audit(d)).map_or(0, |(n, _)| n),
        };
        assert_eq!(n, 0, "a record landed in a detaching domain's ring");
        if stored.is_some() {
            assert!(!matches!(m, Map::Other(_)));
        }
        drop(det);
    });
}
