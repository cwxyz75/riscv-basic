//! T305 B (KERNEL-V1-SPEC 4.3, OD213 (7)) and T311 (OD231): one lock per VMO family, and the ledger's gate and `FRAME` after it, under
//! shuttle. Each family's store is behind a lock of its own; the ledger (behind its gate, LGS3: `JOBS` before it; shared by the sections, shut by
//! the audit) and the frame operations (`FRAME`) are two more, taken after it, as the kernel's `vmofam::Session` takes them: a section is one
//! family; it enters the gate only at its first charge or credit (held to the
//! section's end), and `FRAME` only for a frame operation (a frame leaving the leaf for its first holder or its last holder giving it back),
//! which publishes what it moved as the family's frames before it lets `FRAME` go; the section's end publishes the family's charge (inside the gate,
//! if it took it) and, only if they moved otherwise, its frames and the frames in transit (with `FRAME`). The frame records and the leaf
//! (`PALLOC`) and the physical memory are shared by every section, as the kernel's are. Four model threads (harts) race:
//!
//! - family A: write faults on a source and its snapshot child (each mapped in its own space), with the copy log synced under A (COW1);
//! - family B: `vmo_create_child` of a VMO, then a decommit of the parent's pages under it, the child still reading the snapshot;
//! - `pager_supply`'s two phases (`kcore::vmofam::supply`): pages of a source in family D move to a pager's VMO in family C, a batch at a time,
//!   out of D, into C, back to D, the frames in transit between the sections;
//! - a read fault on the pager's VMO (the supply's target) through its mapping: absent (the pager is owed it) or the supplied contents;
//! - family E: a small DMA VMO released (its frames back at once), then one larger than a range step, which goes back in batches
//!   (`drain_dying`), each batch a section of its own; their frames are counted as the family's DMA pages, not its frames, until they go back
//!   (J6 L1);
//!
//! and a sixth is the frame ledger's audit (J6), which shuts the gate and takes `FRAME` and no family's lock, as the kernel's does: the frames the leaf
//! has handed out are exactly the families' published frames and DMA pages, the frames in transit, the page tables and the zero frame (summed
//! saturating, as the kernel's `vmofam::sum`), and the ledger's charge for pages is exactly the families' published charges and DMA pages
//! (L2), whatever the sections are doing. It audits over and over until the other threads are done.
//!
//! After every step an oracle takes every lock (the system never does) and checks the families' own totals the same way, that each family's
//! published totals are its totals (no section is open), and that every translation of family A shows what its writer wrote (COW1). At the
//! end everything is released and no frame or charge is left.
//!
//! The mutants, which the audit must catch: a frame operation that publishes after it lets `FRAME` go
//! (`a_frame_published_after_frame_is_let_go_is_caught`), and a section's end that stores its family's frames and the frames in transit without
//! `FRAME` (`a_section_end_that_publishes_without_frame_is_caught`). Each mutant holds its window (the frames moved but not yet published, or
//! published but the frames in transit not yet counted) open until two more audits have finished (`Sys::await_audit`), holding neither the gate
//! nor `FRAME` while it waits, so the audit looks into the window on every schedule, not only on the schedules that happen to run it there:
//! the controls are deterministic (T311's first form yielded once in the window; one mutant escaped 300 random schedules about one run in
//! fifteen). That rests on this workload: every schedule has a window no other can offset (family A's gate-free allocations, all +1 and
//! from one thread; the supply's two section ends, one at a time); a second thread with gate-free frees could cancel a window. The audit reads under its locks and compares after letting them go, so a caught mutant poisons no lock and the panic reported is
//! the audit's.
//!
//! Run by `make os-test` with `RUSTFLAGS="--cfg shuttle"`; without the cfg this file is empty.
#![cfg(shuttle)]

mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, FaultError, VmoRef, VmoTotals, Vmos};
use kcore::buddy::AuditError;
use kcore::frame::{FrameDb, FrameSource, Pfn, Record};
use kcore::job::{JobId, Jobs, JobsAt, Limits, Resource};
use kcore::pagetable::{PageTable, Perms, PhysMem};
use kcore::palloc::Palloc;
use kcore::vmofam::{MemAccess, Sec};
use kcore::Mm;
use shuttle::sync::atomic::AtomicBool;
use shuttle::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard};
use shuttle::thread;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const PAGE: u64 = 4096;
const PAGES: u64 = 4;
/// Where each space maps its member: space 0 A's source, space 1 A's child, space 2 the pager's VMO.
const BASE: [u64; 3] = [
    0xffff_ffd0_0000_0000,
    0xffff_ffd0_0100_0000,
    0xffff_ffd0_0200_0000,
];
const FAMS: usize = 5;
const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const D: usize = 3;
const E: usize = 4;
/// E's DMA VMO: more pages than a range step, so its release goes back in batches.
const DMA_PAGES: u64 = kcore::aspace::RANGE_STEP as u64 + 2;
/// The mutants (`Sys::mutant`).
const SOUND: u8 = 0;
const PUBLISH_AFTER_FRAME: u8 = 1;
const END_WITHOUT_FRAME: u8 = 2;
/// The frames: one range.
const RANGE: (Pfn, usize) = (0x100, 400);
/// No family's section open (the kernel's `PerHart::mem_open` of 0).
const NONE: usize = usize::MAX;

/// The physical memory every section reaches (a frame's words under a lock of its own, as the hardware makes each access whole).
#[derive(Clone, Copy)]
struct SharedMem(&'static std::sync::Mutex<FakeMem>);

impl PhysMem for SharedMem {
    fn read_u64(&self, pa: u64) -> u64 {
        self.0.lock().unwrap().read_u64(pa)
    }
    fn write_u64(&mut self, pa: u64, value: u64) {
        self.0.lock().unwrap().write_u64(pa, value)
    }
}

/// The ledger behind its gate (LGS3, the kernel's `kmem::ledger_gate`; `JOBS` before it): the ledger, and the charges the families published
/// inside the gate. The gate is a reader-writer lock here: a section enters it shared (any number at once, each charging the ledger's atomics and
/// publishing its own family's charge), and the audit shuts it (exclusive), as the kernel's `audit_gate` waits for every hart to be out.
struct Ledger {
    jobs: Jobs,
    charged: [AtomicU64; FAMS],
}

/// `FRAME`: the frames in transit between two families (the families' published frames are atomics written with it held, `Sys::published`).
struct Frame {
    transit: i64,
}

/// `FRAME` as a lock whose guard a frame source may keep between its operation's two halves (a source is `Send`; a `MutexGuard` is not): a
/// flag spun on (the scheduler runs another thread at every turn), over the state it guards.
struct FrameLock {
    busy: AtomicBool,
    state: std::sync::Mutex<Frame>,
}

impl FrameLock {
    fn lock(&'static self) -> FrameGuard {
        while self
            .busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            thread::yield_now();
        }
        FrameGuard(self)
    }
}

struct FrameGuard(&'static FrameLock);

impl FrameGuard {
    /// The guarded state (its own lock is never contended: the flag is held).
    fn state(&self) -> std::sync::MutexGuard<'_, Frame> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for FrameGuard {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

/// The machine under the locks: the leaf (`PALLOC`), the physical memory and the frame records, which every section's view of the frame
/// database reaches.
struct Machine {
    leaf: std::sync::Mutex<Palloc>,
    mem: SharedMem,
    records: &'static [Record],
}

struct Sys {
    m: &'static Machine,
    spaces: Vec<Mutex<AddressSpace>>,
    fams: Vec<Mutex<Vmos>>,
    jobs: RwLock<Ledger>,
    /// The ledger's job heads, outside its lock (as the kernel's `kmem::job_heads`).
    heads: std::sync::Arc<kcore::jobhead::JobHeads>,
    /// The machine's state, outside the ledger's lock (as the kernel's `kmem::machine`).
    machine: std::sync::Arc<kcore::machine::Machine>,
    /// The ledger's handle outside its gate, for the loads that need none (`JobsAt::processes`, as the kernel's `kmem::ledger`).
    counts: Jobs,
    frame: FrameLock,
    /// Each family's frames as its frame operations and its sections' ends published them, with `FRAME` held.
    published: [AtomicU64; FAMS],
    /// Each family's DMA pages as its sections' ends published them, with `FRAME` held.
    published_dma: [AtomicU64; FAMS],
    roots: [Pfn; 3],
    /// What each page of A's two members must read (the source, the child), written under the spaces' locks.
    expect: Mutex<[[u8; PAGES as usize]; 2]>,
    /// The mutant (`SOUND`: none).
    mutant: u8,
    /// The audits the auditing thread has finished.
    audits: AtomicU64,
    /// Every working thread is done: the auditing thread stops.
    done: AtomicBool,
}

/// A section's way to the leaf (the kernel's `kmem::SectionLeaf`): each frame operation takes `FRAME` unless the section holds it, and
/// publishes what it moved as the open family's before it lets it go.
struct OpLeaf {
    sys: &'static Sys,
    /// The open family (`NONE`: none), and whether the section holds `FRAME` for its whole run: shared with the section.
    open: std::sync::Arc<AtomicUsize>,
    held: Option<FrameGuard>,
}

impl FrameSource for OpLeaf {
    fn alloc(&mut self, order: usize) -> Option<Pfn> {
        FrameSource::alloc(&mut *self.sys.m.leaf.lock().unwrap(), order)
    }
    fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
        FrameSource::alloc_contiguous(&mut *self.sys.m.leaf.lock().unwrap(), n)
    }
    fn free(&mut self, pfn: Pfn, order: usize) {
        FrameSource::free(&mut *self.sys.m.leaf.lock().unwrap(), pfn, order)
    }
    fn total(&self) -> usize {
        FrameSource::total(&*self.sys.m.leaf.lock().unwrap())
    }
    fn free_count(&self) -> usize {
        FrameSource::free_count(&*self.sys.m.leaf.lock().unwrap())
    }
    fn has_order(&self, order: usize) -> bool {
        FrameSource::has_order(&*self.sys.m.leaf.lock().unwrap(), order)
    }
    fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), AuditError> {
        FrameSource::audit(&*self.sys.m.leaf.lock().unwrap(), held)
    }
    fn op_begin(&mut self) -> bool {
        if self.open.load(Ordering::Relaxed) & EAGER != 0 || self.held.is_some() {
            return false; // (the section holds FRAME already, or this is inside a hold)
        }
        self.held = Some(self.sys.frame.lock());
        true
    }
    fn op_end(&mut self, took: bool, delta: i64) {
        if !took {
            return;
        }
        if self.sys.mutant == PUBLISH_AFTER_FRAME {
            self.held = None;
            if delta != 0 && self.open.load(Ordering::Relaxed) & GATE == 0 {
                self.sys.await_audit(); // (the window, held open until the audit has looked into it)
            }
        }
        let fam = self.open.load(Ordering::Relaxed) & !MARKS;
        if delta != 0 {
            assert_ne!(fam, NONE & !MARKS, "a frame operation with no family open");
            let p = &self.sys.published[fam];
            if delta > 0 {
                p.fetch_add(delta as u64, Ordering::Relaxed);
            } else {
                p.fetch_sub(delta.unsigned_abs(), Ordering::Relaxed);
            }
        }
        self.held = None;
    }
}

/// The open-family cell's mark of a section that holds `FRAME` for its whole run.
const EAGER: usize = 1 << 62;
/// The open-family cell's mark of a section inside the ledger's gate.
const GATE: usize = 1 << 61;
/// The open-family cell's marks.
const MARKS: usize = EAGER | GATE;

/// One family at a time; the ledger's gate at the first charge or credit, `FRAME` per frame operation: the kernel's `Session`, over the model's locks.
struct Acc {
    nodes: kcore::hold::UnlinkedNodes,
    sys: &'static Sys,
    mm: Mm<SharedMem>,
    open: std::sync::Arc<AtomicUsize>,
    ledger: Lazy,
    /// `FRAME` held to the section's end (`mm`, `jobs_mm`).
    frame: Option<FrameGuard>,
    fam: Option<(usize, MutexGuard<'static, Vmos>)>,
    /// The empty store a section on a VMO that is gone (its place holds another now, or none) is opened over: `Vmos::default()`, as the kernel's void.
    void: Vmos,
    transit: i64,
}

/// The section's ledger: the gate entered (shared) at the first reach, held to the section's end.
struct Lazy {
    sys: &'static Sys,
    open: std::sync::Arc<AtomicUsize>,
    held: Option<RwLockReadGuard<'static, Ledger>>,
}

impl JobsAt for Lazy {
    fn ledger(&mut self) -> &Jobs {
        if self.held.is_none() {
            self.held = Some(self.sys.jobs.read().unwrap());
            self.open.fetch_or(GATE, Ordering::Relaxed);
        }
        &self.held.as_ref().unwrap().jobs
    }
    fn heads(&self) -> &kcore::jobhead::JobHeads {
        &self.sys.heads
    }
    fn machine(&self) -> &kcore::machine::Machine {
        &self.sys.machine
    }
    fn processes(&self, id: JobId) -> u64 {
        self.sys.counts.processes(id)
    }
}

impl Acc {
    fn new(sys: &'static Sys) -> Acc {
        let open = std::sync::Arc::new(AtomicUsize::new(NONE & !MARKS));
        let mm = sys.m.view(OpLeaf {
            sys,
            open: open.clone(),
            held: None,
        });
        Acc {
            nodes: kcore::hold::UnlinkedNodes::default(),
            sys,
            mm,
            ledger: Lazy {
                sys,
                open: open.clone(),
                held: None,
            },
            open,
            frame: None,
            fam: None,
            void: Vmos::default(),
            transit: 0,
        }
    }

    /// End the section: the family's charge published inside the gate (if it entered it), its frames and the frames in transit with `FRAME` if they
    /// moved other than by its frame operations; then the locks let go, the family's last.
    fn close(&mut self) {
        if let Some((i, mut g)) = self.fam.take() {
            let t = g.totals();
            match self.ledger.held.as_ref() {
                Some(l) => l.charged[i].store(t.charged, Ordering::Relaxed),
                None => {}
            }
            let p = &self.sys.published[i];
            let pd = &self.sys.published_dma[i];
            let moved =
                p.load(Ordering::Relaxed) != t.frames || pd.load(Ordering::Relaxed) != t.dma;
            if moved || self.transit != 0 {
                if self.sys.mutant == END_WITHOUT_FRAME && self.frame.is_none() {
                    p.store(t.frames, Ordering::Relaxed);
                    pd.store(t.dma, Ordering::Relaxed);
                    if self.transit != 0 {
                        // (the window: the frames in transit are not yet counted; the gate is left, the charge being published, and the
                        // window held open until the audit has looked into it)
                        self.ledger.held = None;
                        self.open.fetch_and(!GATE, Ordering::Relaxed);
                        self.sys.await_audit();
                    }
                    self.sys
                        .frame
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .transit += self.transit;
                } else {
                    let mut own = None;
                    let f = match self.frame.as_mut() {
                        Some(f) => f,
                        None => own.insert(self.sys.frame.lock()),
                    };
                    p.store(t.frames, Ordering::Relaxed);
                    pd.store(t.dma, Ordering::Relaxed);
                    f.state().transit += self.transit;
                }
                self.transit = 0;
            }
            self.open.store(NONE & !MARKS, Ordering::Relaxed);
            self.frame = None;
            self.ledger.held = None;
            drop(g);
        } else {
            if self.transit != 0 {
                let mut own = None;
                let f = match self.frame.as_mut() {
                    Some(f) => f,
                    None => own.insert(self.sys.frame.lock()),
                };
                f.state().transit += self.transit;
                self.transit = 0;
            }
            self.open.store(NONE & !MARKS, Ordering::Relaxed);
            self.frame = None;
            self.ledger.held = None;
        }
    }

    /// Open family `i`'s section (the one open already stays).
    fn open_family(&mut self, i: usize) {
        if self.fam.as_ref().map(|f| f.0) != Some(i) {
            self.close();
            self.fam = Some((i, self.sys.fams[i].lock().unwrap()));
            self.open.store(i, Ordering::Relaxed);
        }
    }

    /// Hold the gate and `FRAME` to the section's end (what asks for the frame database or the ledger outright).
    fn tail(&mut self) {
        if self.frame.is_none() {
            let _ = self.ledger.ledger();
            self.frame = Some(self.sys.frame.lock());
            self.open.fetch_or(EAGER, Ordering::Relaxed);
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
    fn fam_keyed(&mut self, r: VmoRef, key: u64) -> Sec<'_, SharedMem> {
        // (a family's key is its tag here; a lookup by id reads the tag in its high half. The uid is compared, as the kernel's: a place that holds another
        // VMO now, or none, is the empty store's section; id 0 names no VMO, so a section opened for none is the family's)
        let i = if key != 0 {
            key
        } else {
            u64::from(Vmos::tag_of(r.id))
        } as usize
            - 1;
        self.open_family(i);
        let gone = r.id != 0 && self.fam.as_ref().map(|(_, g)| g.uid(r.id)) != Some(Some(r.uid));
        if gone {
            self.close();
            return Sec {
                mm: &mut self.mm,
                vmos: &mut self.void,
                jobs: &mut self.ledger,
            };
        }
        let (_, g) = self.fam.as_mut().unwrap();
        Sec {
            mm: &mut self.mm,
            vmos: &mut **g,
            jobs: &mut self.ledger,
        }
    }
    fn family_of(&mut self, r: VmoRef) -> Sec<'_, SharedMem> {
        // (by the tag in the id's high half, with no uid check)
        self.open_family(Vmos::tag_of(r.id) as usize - 1);
        let (_, g) = self.fam.as_mut().unwrap();
        Sec {
            mm: &mut self.mm,
            vmos: &mut **g,
            jobs: &mut self.ledger,
        }
    }
    fn uids(&mut self, n: u64) -> Result<u64, abi::status::Status> {
        Ok(self.void.host_uids(n))
    }
    fn fresh(&mut self) -> Result<Sec<'_, SharedMem>, abi::status::Status> {
        Err(abi::status::Status::NoMemory) // (the families are made before the threads start)
    }
    fn jobs(&mut self) -> &Jobs {
        self.ledger.ledger()
    }
    fn ledger(&mut self) -> &mut dyn JobsAt {
        &mut self.ledger
    }
    fn end(&mut self) {
        self.close();
    }
    fn mm(&mut self) -> &mut Mm<SharedMem> {
        self.tail();
        &mut self.mm
    }
    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<SharedMem>) {
        self.tail();
        (&mut self.ledger, &mut self.mm)
    }
    fn transit(&mut self, delta: i64) {
        self.transit += delta;
    }
    fn notices(&mut self) -> Option<Sec<'_, SharedMem>> {
        None // (no pager here)
    }
    fn reclaimable(&mut self) -> Option<Sec<'_, SharedMem>> {
        None // (no pager here)
    }
    fn swappable(&mut self) -> Option<Sec<'_, SharedMem>> {
        None // (no swap here)
    }
}

/// The leaf with no frame operation: the setup's and the teardown's, which run alone.
struct Plain(&'static Machine);

impl FrameSource for Plain {
    fn alloc(&mut self, order: usize) -> Option<Pfn> {
        FrameSource::alloc(&mut *self.0.leaf.lock().unwrap(), order)
    }
    fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
        FrameSource::alloc_contiguous(&mut *self.0.leaf.lock().unwrap(), n)
    }
    fn free(&mut self, pfn: Pfn, order: usize) {
        FrameSource::free(&mut *self.0.leaf.lock().unwrap(), pfn, order)
    }
    fn total(&self) -> usize {
        FrameSource::total(&*self.0.leaf.lock().unwrap())
    }
    fn free_count(&self) -> usize {
        FrameSource::free_count(&*self.0.leaf.lock().unwrap())
    }
    fn has_order(&self, order: usize) -> bool {
        FrameSource::has_order(&*self.0.leaf.lock().unwrap(), order)
    }
    fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), AuditError> {
        FrameSource::audit(&*self.0.leaf.lock().unwrap(), held)
    }
}

impl Machine {
    /// A view of the frame database through `source`.
    fn view(&'static self, source: impl FrameSource + 'static) -> Mm<SharedMem> {
        Mm {
            db: FrameDb::over(&[RANGE], self.records, Box::new(source)).unwrap(),
            mem: self.mem,
        }
    }

    /// The frames the leaf has handed out.
    fn used(&self) -> u64 {
        let l = self.leaf.lock().unwrap();
        (FrameSource::total(&*l) - FrameSource::free_count(&*l)) as u64
    }
}

impl Sys {
    /// A mutant's window held open until two more audits have finished: the second began after the window opened and looked into it (the
    /// auditing thread runs until every working thread is done, and a section in a window holds neither the gate nor `FRAME`, which is all
    /// the audit takes, so it does finish).
    fn await_audit(&self) {
        let n = self.audits.load(Ordering::Relaxed);
        while self.audits.load(Ordering::Relaxed) < n + 2 {
            assert!(
                !self.done.load(Ordering::Relaxed),
                "a mutant's window opened after the auditing thread stopped: the control no longer reaches its window while it runs"
            );
            thread::yield_now();
        }
    }

    /// The page tables of the three spaces (walked with no space's lock, as the kernel's audit walks them: a table is built and linked in one
    /// frame operation).
    fn tables(&self) -> u64 {
        self.roots
            .iter()
            .map(|&r| PageTable::from_root(r).table_frames(&self.m.mem, false))
            .sum()
    }

    /// The frame ledger's audit (J6), as the kernel's: the gate shut, then `FRAME`, no family's lock. The frames in use are the families' published
    /// frames, the frames in transit, the tables and the zero frame; the ledger's pages are the families' published charges.
    fn audit(&'static self, job: JobId) {
        // (what the audit reads, read with the gate shut and `FRAME` held, and compared after they are let go: a failed audit poisons no lock, so
        // the threads it stops unwind cleanly and the failure reported is the audit's)
        let (frames, pages) = {
            let l = self.jobs.write().unwrap();
            let f = self.frame.lock();
            let transit = f.state().transit;
            let published: u64 = self
                .published
                .iter()
                .chain(self.published_dma.iter())
                .fold(0u64, |a, p| a.saturating_add(p.load(Ordering::Relaxed)));
            let dma = self
                .published_dma
                .iter()
                .fold(0u64, |a, p| a.saturating_add(p.load(Ordering::Relaxed)));
            (
                (
                    self.m.used() as i64,
                    published as i64 + transit + self.tables() as i64 + 1,
                ),
                (
                    l.jobs.usage(job).unwrap().get(Resource::Pages),
                    l.charged
                        .iter()
                        .map(|c| c.load(Ordering::Relaxed))
                        .sum::<u64>()
                        + dma,
                ),
            )
        };
        assert_eq!(
            frames.0, frames.1,
            "J6: frames in use = the families' published frames and DMA pages + in transit + tables + the zero frame"
        );
        assert_eq!(
            pages.0, pages.1,
            "J6: the ledger's pages = the families' published charges and DMA pages (L2)"
        );
    }

    /// Every lock, in the order (spaces, families, the gate shut, `FRAME`): the frames in use are the families' totals, the frames in transit, the
    /// tables and the zero frame (J6), every family's published totals are its totals, and every translation of A shows what its writer wrote
    /// (COW1).
    fn check(&'static self) {
        let spaces: Vec<_> = self.spaces.iter().map(|s| s.lock().unwrap()).collect();
        let mut fams: Vec<_> = self.fams.iter().map(|f| f.lock().unwrap()).collect();
        let l = self.jobs.write().unwrap();
        let f = self.frame.lock();
        let expect = self.expect.lock().unwrap();
        let mut t = VmoTotals::default();
        for (i, fam) in fams.iter_mut().enumerate() {
            let ft = fam.totals();
            assert_eq!(
                self.published[i].load(Ordering::Relaxed),
                ft.frames,
                "family {i}'s published frames"
            );
            assert_eq!(
                self.published_dma[i].load(Ordering::Relaxed),
                ft.dma,
                "family {i}'s published DMA pages"
            );
            assert_eq!(
                l.charged[i].load(Ordering::Relaxed),
                ft.charged,
                "family {i}'s published charge"
            );
            t += ft;
        }
        assert_eq!(
            self.m.used() as i64,
            (t.frames + t.dma) as i64 + f.state().transit + self.tables() as i64 + 1,
            "frames in use = the families' totals + in transit + tables + the zero frame"
        );
        for m in 0..2 {
            for p in 0..PAGES {
                if let Some(tr) = spaces[m]
                    .table()
                    .translate_unlocked(&self.m.mem, BASE[m] + p * PAGE)
                {
                    let mut b = [0u8; 1];
                    self.m.mem.read_bytes(tr.pfn << 12, &mut b);
                    assert_eq!(b[0], expect[m][p as usize], "A member {m} page {p} (COW1)");
                }
            }
        }
    }
}

/// A write of `v` to page `page` of A's member `m` (space `m`), the way hardware does it: a write fault until the translation allows it, the
/// copy log synced under A after each fault.
fn store(sys: &'static Sys, a_src: VmoRef, m: usize, page: u64, v: u8) {
    let mut s0 = sys.spaces[0].lock().unwrap();
    let mut s1 = sys.spaces[1].lock().unwrap();
    let mut acc = Acc::new(sys);
    let va = BASE[m] + page * PAGE;
    for _ in 0..4 {
        let space = if m == 0 { &mut *s0 } else { &mut *s1 };
        if let Some(t) = space.table().translate_unlocked(&sys.m.mem, va) {
            if t.perms.write {
                let mut mem = sys.m.mem;
                mem.write_bytes(t.pfn << 12, &[v]);
                sys.expect.lock().unwrap()[m][page as usize] = v;
                return;
            }
        }
        space
            .handle_fault_mapped_in(&mut acc, va, Access::Write)
            .unwrap();
        let f = acc.fam(a_src);
        common::sync_every_copy([&mut *s0, &mut *s1].into_iter(), f.mm, f.vmos);
    }
    panic!("the store never resolved");
}

/// The first of `n` uids never given before, for the VMOs the setup makes (the host counter every store shares).
fn uids(n: u64) -> u64 {
    Vmos::default().host_uids(n)
}

fn run(mutant: u8) {
    // (the machine and the system live for the test's run: every section's view and lock guard borrows them)
    let machine: &'static Machine = Box::leak(Box::new(Machine {
        leaf: std::sync::Mutex::new(Palloc::new(RANGE.0, RANGE.1)),
        mem: SharedMem(Box::leak(Box::new(std::sync::Mutex::new(
            FakeMem::default(),
        )))),
        records: Box::leak((0..RANGE.1).map(|_| Record::new()).collect()),
    }));
    let mut mm = machine.view(Plain(machine));
    let total = mm.db.free_count();
    let zero: Pfn = mm.db.alloc().unwrap();
    mm.mem.zero_frame(zero);
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let budget = std::sync::Arc::new(kcore::aspace::DmaBudget::default());
    let mut fams: Vec<Vmos> = (1..=FAMS as u32)
        .map(|tag| {
            let mut v = Vmos::new_family(tag, u64::from(tag), Some(zero));
            v.share_dma_budget(std::sync::Arc::clone(&budget));
            v
        })
        .collect();
    let mut spaces: Vec<AddressSpace> = (0..3)
        .map(|_| AddressSpace::new(PageTable::new(&mut mm).unwrap()))
        .collect();
    // A: a source written, a snapshot child of it; each mapped in its own space
    let a_src = fams[A].create_in(&mut jobs, PAGES, job, uids(1)).unwrap();
    for p in 0..PAGES {
        fams[A]
            .write(&mut mm, &mut jobs, a_src.id, p * PAGE, &[10 + p as u8])
            .unwrap();
    }
    fams[A].reserve_n(2).unwrap();
    let a_child = fams[A]
        .child_prepare(
            &mut jobs,
            a_src.id,
            0,
            PAGES,
            job,
            ChildMode::Snapshot,
            uids(2),
        )
        .unwrap();
    fams[A].child_attach(
        &mut jobs,
        a_child.id,
        a_src.id,
        0,
        PAGES,
        ChildMode::Snapshot,
    );
    spaces[0]
        .map_region(&mut fams[A], BASE[0], PAGES, a_src, 0, Perms::RW)
        .unwrap();
    spaces[1]
        .map_region(&mut fams[A], BASE[1], PAGES, a_child, 0, Perms::RW)
        .unwrap();
    // B: a VMO written (its child is made by a thread)
    let b_vmo = fams[B].create_in(&mut jobs, PAGES, job, uids(1)).unwrap();
    for p in 0..PAGES {
        fams[B]
            .write(&mut mm, &mut jobs, b_vmo.id, p * PAGE, &[50 + p as u8])
            .unwrap();
    }
    // C: a pager's VMO, mapped in space 2; D: the supply's source, written
    let pager = 7;
    fams[C].reserve_one().unwrap();
    // (STR22: a pager's VMO is a file: PAGES pages of content)
    let c_vmo = fams[C]
        .create_pager_file_in(
            &mut jobs,
            job,
            (pager, None),
            0,
            (PAGES * PAGE, 1),
            uids(1),
            0,
        )
        .unwrap();
    spaces[2]
        .map_region(&mut fams[C], BASE[2], PAGES, c_vmo, 0, Perms::R)
        .unwrap();
    let d_vmo = fams[D].create_in(&mut jobs, PAGES, job, uids(1)).unwrap();
    for p in 0..PAGES {
        fams[D]
            .write(&mut mm, &mut jobs, d_vmo.id, p * PAGE, &[90 + p as u8])
            .unwrap();
    }
    // E: a small DMA VMO, and one of more pages than a range step
    fams[E].set_dma_total_cap(DMA_PAGES + 2);
    let e_small = fams[E]
        .create_dma_in(&mut mm, &mut jobs, 2, job, uids(1))
        .unwrap();
    let e_vmo = fams[E]
        .create_dma_in(&mut mm, &mut jobs, DMA_PAGES, job, uids(1))
        .unwrap();
    drop(mm);
    // (what the setup made is published, as the sections' ends would have published it)
    let charged = [const { AtomicU64::new(0) }; FAMS];
    let published = [const { AtomicU64::new(0) }; FAMS];
    let published_dma = [const { AtomicU64::new(0) }; FAMS];
    for (i, f) in fams.iter_mut().enumerate() {
        let t = f.totals();
        published[i].store(t.frames, Ordering::Relaxed);
        published_dma[i].store(t.dma, Ordering::Relaxed);
        charged[i].store(t.charged, Ordering::Relaxed);
    }
    let sys: &'static Sys = Box::leak(Box::new(Sys {
        m: machine,
        roots: [0, 1, 2].map(|i| spaces[i].table().root()),
        spaces: spaces.into_iter().map(Mutex::new).collect(),
        fams: fams.into_iter().map(Mutex::new).collect(),
        heads: jobs.heads_shared().clone(),
        machine: jobs.machine_shared().clone(),
        counts: jobs.clone(),
        jobs: RwLock::new(Ledger { jobs, charged }),
        frame: FrameLock {
            busy: AtomicBool::new(false),
            state: std::sync::Mutex::new(Frame { transit: 0 }),
        },
        published,
        published_dma,
        expect: Mutex::new([[10, 11, 12, 13], [10, 11, 12, 13]]),
        mutant,
        audits: AtomicU64::new(0),
        done: AtomicBool::new(false),
    }));
    sys.check();
    sys.audit(job);
    let mut hs = vec![];
    // family A: writes through both members
    hs.push(thread::spawn(move || {
        for (step, (m, page)) in [(1usize, 0u64), (0, 0), (1, 2), (0, 3)]
            .into_iter()
            .enumerate()
        {
            store(sys, a_src, m, page, 100 + step as u8);
            sys.check();
        }
    }));
    // family B: a snapshot child, then the parent's first two pages decommitted; the child still reads the snapshot
    let b_child = thread::spawn(move || {
        let child = {
            let mut acc = Acc::new(sys);
            let f = acc.fam(b_vmo);
            f.vmos.reserve_n(2).unwrap();
            let c = f
                .vmos
                .child_prepare(
                    f.jobs,
                    b_vmo.id,
                    0,
                    PAGES,
                    job,
                    ChildMode::Snapshot,
                    f.vmos.host_uids(2),
                )
                .unwrap();
            f.vmos
                .child_attach(f.jobs, c.id, b_vmo.id, 0, PAGES, ChildMode::Snapshot);
            c
        };
        sys.check();
        {
            let mut acc = Acc::new(sys);
            let f = acc.fam(b_vmo);
            f.vmos.decommit(f.mm, f.jobs, b_vmo.id, 0, 2).unwrap();
        }
        sys.check();
        let mut acc = Acc::new(sys);
        let f = acc.fam(child);
        for p in 0..PAGES {
            let mut b = [0u8; 1];
            f.vmos.read(f.mm, child.id, p * PAGE, &mut b).unwrap();
            assert_eq!(b[0], 50 + p as u8, "B's child page {p} keeps the snapshot");
        }
        child
    });
    // the supply, two-phase: D's pages to C's
    let supplied = thread::spawn(move || {
        let mut acc = Acc::new(sys);
        let r = kcore::vmofam::supply(&mut acc, (c_vmo, 0), PAGES, (d_vmo, 0));
        drop(acc);
        sys.check();
        r
    });
    // a read fault on the supply's target: owed by the pager, or the supplied page
    hs.push(thread::spawn(move || {
        for p in [1u64, 3] {
            let mut s2 = sys.spaces[2].lock().unwrap();
            let mut acc = Acc::new(sys);
            match s2.handle_fault_mapped_in(&mut acc, BASE[2] + p * PAGE, Access::Read) {
                Ok(_) => {
                    let t = s2
                        .table()
                        .translate_unlocked(&sys.m.mem, BASE[2] + p * PAGE)
                        .unwrap();
                    let mut b = [0u8; 1];
                    sys.m.mem.read_bytes(t.pfn << 12, &mut b);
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
    // family E: the small DMA VMO released (its last holder gone), then the large one, whose pages go back in batches, a section each
    hs.push(thread::spawn(move || {
        for id in [e_small, e_vmo] {
            let mut acc = Acc::new(sys);
            let f = acc.fam(id);
            f.vmos.release(f.mm, f.jobs, id.id).unwrap();
            drop(acc);
            sys.check();
        }
        loop {
            let more = {
                let mut acc = Acc::new(sys);
                let f = acc.fam_keyed(VmoRef::NONE, E as u64 + 1);
                f.vmos.drain_dying(f.mm, f.jobs, 16)
            };
            if !more {
                break;
            }
        }
        sys.check();
    }));
    // the frame ledger's audit, while the others work
    let auditor = thread::spawn(move || {
        while !sys.done.load(Ordering::Relaxed) {
            sys.audit(job);
            sys.audits.fetch_add(1, Ordering::Relaxed);
            thread::yield_now();
        }
    });
    for h in hs {
        h.join().unwrap();
    }
    let b_child = b_child.join().unwrap();
    assert_eq!(supplied.join().unwrap(), Ok(PAGES), "every page supplied");
    sys.done.store(true, Ordering::Relaxed);
    auditor.join().unwrap();
    sys.check();
    sys.audit(job);
    // the target reads the source's pages now, through its mapping
    {
        let mut s2 = sys.spaces[2].lock().unwrap();
        let mut acc = Acc::new(sys);
        for p in 0..PAGES {
            s2.handle_fault_mapped_in(&mut acc, BASE[2] + p * PAGE, Access::Read)
                .unwrap();
            let t = s2
                .table()
                .translate_unlocked(&sys.m.mem, BASE[2] + p * PAGE)
                .unwrap();
            let mut b = [0u8; 1];
            sys.m.mem.read_bytes(t.pfn << 12, &mut b);
            assert_eq!(b[0], 90 + p as u8);
        }
    }
    sys.check();
    sys.audit(job);
    // everything goes: no frame and no charge is left
    let mut mm = machine.view(Plain(machine));
    let mut fams: Vec<MutexGuard<'_, Vmos>> = sys.fams.iter().map(|f| f.lock().unwrap()).collect();
    let mut l = sys.jobs.write().unwrap();
    assert_eq!(
        sys.frame.lock().state().transit,
        0,
        "nothing is left in transit"
    );
    let jobs = &mut l.jobs;
    let mut spaces: Vec<_> = sys.spaces.iter().map(|s| s.lock().unwrap()).collect();
    spaces[0]
        .unmap_region(&mut mm, &mut fams[A], jobs, BASE[0])
        .unwrap();
    spaces[1]
        .unmap_region(&mut mm, &mut fams[A], jobs, BASE[1])
        .unwrap();
    spaces[2]
        .unmap_region(&mut mm, &mut fams[C], jobs, BASE[2])
        .unwrap();
    for (f, id) in [
        (A, a_src),
        (A, a_child),
        (B, b_vmo),
        (B, b_child),
        (C, c_vmo),
        (D, d_vmo),
    ] {
        fams[f].release(&mut mm, jobs, id.id).unwrap();
    }
    for f in fams.iter_mut() {
        f.drain_all(&mut mm, jobs);
        assert!(f.is_empty(), "every family is empty");
    }
    for s in spaces.iter_mut() {
        let t = core::mem::replace(&mut **s, AddressSpace::new(PageTable::from_root(0)));
        t.destroy(&mut mm, &mut Vmos::new(), jobs);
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
fn families_with_their_own_locks_and_short_ledger_and_frame_locks_lose_no_frame_and_keep_cow1() {
    shuttle::check_random(|| run(SOUND), 300);
}

/// The mutation check: a frame operation that publishes its family's frames after it lets `FRAME` go is caught by the audit (J6).
#[test]
#[should_panic(expected = "J6")]
fn a_frame_published_after_frame_is_let_go_is_caught() {
    shuttle::check_random(|| run(PUBLISH_AFTER_FRAME), 300);
}

/// The mutation check: a section's end that stores its family's frames and the frames in transit without `FRAME` is caught by the audit (J6).
#[test]
#[should_panic(expected = "J6")]
fn a_section_end_that_publishes_without_frame_is_caught() {
    shuttle::check_random(|| run(END_WITHOUT_FRAME), 300);
}
