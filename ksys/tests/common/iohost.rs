//! The device-domain host (IOMMU6): the ksys world with the simulated IOMMU of `iommucore::sim` brought up as the kernel does, the
//! store, and an `IoEnv` over them. Shared by `iodomain_calls.rs` and the allocation-failure sweep.
use super::*;
use abi::Handle;
use iommucore::cmdq::CmdQueue;
use iommucore::ddt::{Ddt, Format, Levels};
use iommucore::faultq::FaultQueue;
use iommucore::iopt::{Iopt, PtMode};
use iommucore::regs::{self, Ddtp};
use iommucore::sim::{Sim, SimConfig};
use iommucore::{PhysMem64, Regs};
use kcore::frame::FrameDb;
use kcore::iodomain::{Fence, HostDir, Io, IoDomains, IoShared, IoUnit, Ticket, UnitAt};
use kcore::iovec::{Harts, Vectors};
use kcore::ipc::Quota;
use kcore::job::IoResource;
use kcore::msiid::{MsiIds, Place, Route, Slot};
use ksys::iodomain::{self as kio, FramesAt, IoEnv, IoObj, IrqCtx};
use std::collections::BTreeSet;
use std::sync::Mutex;

/// Physical memory as the IOMMU sees it (its directory, queues and tables; on the host apart from `FakeMem`, which holds the VMOs' data).
#[derive(Default)]
pub struct IoMem {
    frames: Mutex<HashMap<u64, Box<[u64; 512]>>>,
}

impl PhysMem64 for IoMem {
    fn read(&self, pa: u64) -> u64 {
        self.frames
            .lock()
            .unwrap()
            .get(&(pa >> 12))
            .map_or(0, |f| f[((pa & 0xfff) / 8) as usize])
    }
    fn write(&self, pa: u64, value: u64) {
        // (the fake machine's own allocation, not the code under test: the allocation-failure sweep must not fail it)
        EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.frames
            .lock()
            .unwrap()
            .entry(pa >> 12)
            .or_insert_with(|| Box::new([0; 512]))[((pa & 0xfff) / 8) as usize] = value;
        EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
    fn fetch_or(&self, pa: u64, bits: u64) -> u64 {
        let old = self.read(pa);
        self.write(pa, old | bits);
        old
    }
    fn fetch_and(&self, pa: u64, bits: u64) -> u64 {
        let old = self.read(pa);
        self.write(pa, old & bits);
        old
    }
}

pub const FENCE_BOUND: u64 = 1000;
/// The interrupt files of the host's harts (one page each), and how many identities each has (QEMU's `riscv,num-ids`).
pub const IMSIC_BASE: u64 = 0x2800_0000;
pub const HARTS: u16 = 4;
pub const NUM_IDS: u32 = 255;

/// The harts as the vector layer sees them (IOMMU7): which one is calling, which are online, and which were asked to do their work in
/// their files (done at the next `relax` or call tail, as an inter-hart interrupt would be taken).
pub struct HostHarts {
    pub here: u16,
    pub offline: [bool; HARTS as usize],
    pub asked: BTreeSet<u16>,
    /// A hart that does not answer: its work is never done (the bounded waits give up).
    pub deaf: Option<u16>,
}

impl Harts for HostHarts {
    fn here(&self) -> Option<u16> {
        Some(self.here)
    }
    fn usable(&self, f: u16) -> bool {
        f < HARTS && !self.offline[usize::from(f)]
    }
    fn leaving(&self, f: u16) -> bool {
        !self.usable(f)
    }
    fn open_here(&mut self, _id: u16) {}
    fn ask(&mut self, f: u16) {
        // (an inter-hart interrupt in the kernel: the host's set is the fake machine's, exempt from the allocation-failure sweep)
        EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.asked.insert(f);
        EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
    fn file_page(&self, f: u16) -> u64 {
        IMSIC_BASE + u64::from(f) * 4096
    }
}
/// The device windows of the host machine (`vmo_create_physical`'s: page-aligned byte ranges).
pub const PHYS_WINDOWS: [(u64, u64); 1] = [(0x1000_0000, 0x1010_0000)];

/// The frames the bring-up takes: the directory, the command and fault queues, and the quarantine root.
pub const BOOT_FRAMES: usize = 7;

/// The machine: the ksys world, the simulated IOMMU brought up as the kernel does (2.4 steps 3 to 5), the store, a clock that runs
/// only while a call waits, and the fence timeouts it reported.
/// A step of another thread, run once at a chosen point of a call.
pub type Hook<'m> = Box<dyn FnOnce(&mut Host<'m>) + 'm>;

pub struct Host<'m> {
    pub w: World,
    pub io: &'m IoMem,
    pub sim: Sim<'m, IoMem>,
    pub store: IoDomains,
    pub fq: FaultQueue,
    pub clock: u64,
    /// The device stalls: the commands are not processed while a call waits.
    pub stall: bool,
    pub timeouts: Vec<Option<u32>>,
    /// A device access that faults, made at the next `relax` once the commands have run, with the fault interrupt taken there (a
    /// fault while a call waits: between a create's attach and its object, say).
    pub fault_in_relax: Option<(u32, u64)>,
    /// The interrupt identities of every hart's file, the vectors' routes and the harts (IOMMU7).
    pub ids: MsiIds,
    pub vecs: Vectors,
    pub harts: HostHarts,
    /// How many of the simulated IOMMU's deliveries the harts have taken.
    pub seen: usize,
    /// Messages taken on a vector's identity, those that signalled its object, and those on an identity with no route (8.1).
    pub notices: u64,
    pub fired: u64,
    pub no_route: u64,
    /// The device worker's unit is running (a queue made inside it runs it again after), the completions it counted, and TERMINATED raised.
    /// The device worker is held off: a queue only notes it, and the first wait for a completion is what runs it (a worker that has not got its hart yet).
    pub worker_held: bool,
    pub pending_unit: bool,
    /// The route a preempted mover holds busy: it runs only when the caller sleeps (a spin at its priority never lets it).
    pub preempted_mover: Option<ipc::VectorRef>,
    /// The moves that have ended (`IoEnv::move_ends`).
    pub move_ends: u64,
    /// Waits made for a completion.
    pub completion_waits: u64,
    pub in_unit: bool,
    pub unit_again: bool,
    pub completions: u64,
    pub terminated_raised: u64,
    /// A second thread's interleaving: before the `n`th (1-based) look at the store from now, the device worker's unit runs in full (the destructions it
    /// finds are ended on the store's side), with its completions noted late: they are counted at the creator's next wait, or by `release_notes`.
    pub run_worker_before_iommu: Option<u32>,
    /// An `interrupt_deliver_here` on this vector cancels its taken placement at the (n+1)th `irq` section that finds it taken (the worker's pre-check is the first: the cancel lands between it and the move).
    pub cancel_taken: Option<(kcore::ipc::VectorRef, u32)>,
    pub late_notes: u64,
    pub hold_notes: bool,
    /// Another thread's step, run before every look at the store (not while it runs itself), and the looks made outside it.
    pub look_hook: Option<fn(&mut Host<'m>)>,
    /// Another thread's step, run once at the first `irq_iommu` section after the next `obj` or `create` section (ODV3: between a grant's object and its attach).
    pub after_obj_hook: Option<Hook<'m>>,
    /// Another thread's step, run once at the start of the next `create` section (ODV3 follow-up review, finding 1: a close of the payer's job handle between the call's
    /// resolve of it and the creation that charges it).
    pub before_create_hook: Option<Hook<'m>>,
    /// Every creation's hot way answers `Full` (the room path is taken).
    pub force_full: bool,
    /// The caller's process is told to end (`IoEnv::caller_killed`); `kill_at_relax` sets it at the next `relax` (a build between two of its steps).
    pub caller_killed: bool,
    pub kill_at_relax: bool,
    /// IOL5: a domain whose last handle is being closed: every `relax` in the middle of its destruction's holds probes it (a second destroyer is refused, the device worker is
    /// offered nothing), and counts itself in `probes`.
    pub probe: Option<kcore::iodomain::DomainId>,
    pub probes: u64,
    pub obj_ran: bool,
    pub in_look_hook: bool,
    pub looks: u64,
    pub hook_runs: u64,
    /// ODV3's lock counts (the model of the kernel's census for these calls): the creations made through `IoEnv::create`, those that went to the room path
    /// (the full creation over the registry: no `OBJ0` in the kernel either), and the closes of a new handle. `OBJ`, `HT` and `AIA` are counted by `kcore::order`.
    pub creates: u64,
    pub full_paths: u64,
    pub closes_new: u64,
    /// ODV4's lock counts: the takes of the unit's lock (`IOMMU`: a store step's first reach of the unit) and the fences looked at with no lock
    /// (`IoEnv::fence_seen`).
    pub unit_takes: u64,
    pub fence_looks: u64,
    /// The model IOMMU of `iodomain_calls`'s lock counts: when set, the commands are processed only at every this many looks at a fence (`relax` leaves them).
    pub fence_every: Option<u64>,
}

thread_local! {
    /// Whether this thread is inside a memory or frame section of the host (a lock held in the kernel): a test's allocator may look at it.
    pub static IN_SECTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn section<T>(f: impl FnOnce() -> T) -> T {
    IN_SECTION.with(|c| c.set(true));
    let r = f();
    IN_SECTION.with(|c| c.set(false));
    r
}

impl<'m> IoEnv for Host<'m> {
    type M = FakeMem;
    type P = IoMem;
    type R = Sim<'m, IoMem>;
    type D = HostDir;
    fn obj<T>(&mut self, f: impl FnOnce(IoObj<'_, FakeMem>) -> T) -> Option<T> {
        self.obj_ran = self.after_obj_hook.is_some();
        let w = &mut self.w;
        // (ODV3: a view of the registry with the section's answer, and the caller's table for lookups only)
        let mut cx = w.objs.cx();
        Some(f(IoObj {
            v: cx.view(),
            ht: ksys::Handles::exclusive(&mut w.handles),
            job: w.job,
            mem: &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        }))
    }
    fn create<R>(
        &mut self,
        payer: kcore::job::Payer,
        hot: impl FnOnce(
            &mut kcore::observe::View<'_, KObj>,
            &mut kcore::handle::HandleTable,
            &mut kcore::ipc::hot::CreateRoom<'_>,
            &mut dyn kcore::job::JobsAt,
        ) -> Result<R, kcore::ipc::HotError>,
        full: impl FnOnce(
            &mut kcore::ipc::Kobjs,
            &mut kcore::handle::HandleTable,
            &mut Quota,
        ) -> Result<R, Status>,
    ) -> Option<Result<R, Status>> {
        if let Some(hook) = self.before_create_hook.take() {
            hook(self);
        }
        self.obj_ran = self.after_obj_hook.is_some();
        let w = &mut self.w;
        // (`force_full`: the hot way answers `Full`, so the room path's creation runs: the review's test gap 7a)
        let force = self.force_full;
        let (r, fell) = kio::make_object(
            &mut w.objs.cx(),
            &mut ksys::Handles::exclusive(&mut w.handles),
            &mut w.jobs,
            |v, t, room, jobs| {
                if force {
                    Err(kcore::ipc::HotError::Full(kcore::ipc::Full::Refused))
                } else {
                    hot(v, t, room, jobs)
                }
            },
            full,
            payer,
        );
        self.creates += 1;
        self.full_paths += u64::from(fell);
        Some(r)
    }
    fn close_new(&mut self, h: Handle, obj: ObjId) {
        self.closes_new += 1;
        let w = &mut self.w;
        kio::close_new(
            &mut w.objs.cx(),
            &mut ksys::Handles::exclusive(&mut w.handles),
            h,
            obj,
        );
    }
    fn obj_iommu<T>(
        &mut self,
        f: impl FnOnce(
            &mut kcore::observe::View<'_, KObj>,
            &dyn kcore::hview::Lookup,
            &IoMem,
            &mut Io<'_, HostDir, Self::R>,
        ) -> T,
    ) -> Option<T> {
        let (unit, sh, dir) = self.store.parts();
        let mut u = HostUnit {
            unit,
            sim: &mut self.sim,
            sh,
            takes: &mut self.unit_takes,
            mark: None,
        };
        let mut io = Io {
            dir,
            sh,
            unit: &mut u,
        };
        Some(f(
            &mut self.w.objs.cx().view(),
            &self.w.handles,
            self.io,
            &mut io,
        ))
    }
    fn mem<T>(
        &mut self,
        f: impl FnOnce(&mut dyn kcore::vmofam::MemAccess<FakeMem>, &IoMem) -> T,
    ) -> T {
        section(|| {
            f(
                &mut kcore::vmofam::Single::new(&mut self.w.mm, &mut self.w.vmos, &mut self.w.jobs),
                self.io,
            )
        })
    }
    fn frame<T>(&mut self, f: impl FnOnce(&mut FrameDb, &mut FakeMem, &IoMem) -> T) -> T {
        section(|| f(&mut self.w.mm.db, &mut self.w.mm.mem, self.io))
    }
    fn iommu<T>(
        &mut self,
        f: impl FnOnce(&mut Io<'_, HostDir, Self::R>, &IoMem, &mut FrameDb) -> T,
    ) -> T {
        self.looks += u64::from(!self.in_look_hook);
        if let (Some(hook), false) = (self.look_hook, self.in_look_hook) {
            self.in_look_hook = true;
            hook(self);
            self.in_look_hook = false;
        }
        if let Some(n) = self.run_worker_before_iommu {
            if n <= 1 {
                self.run_worker_before_iommu = None;
                self.hold_notes = true;
                let held = std::mem::replace(&mut self.worker_held, false);
                self.queue_device_work();
                self.worker_held = held;
                self.hold_notes = false;
            } else {
                self.run_worker_before_iommu = Some(n - 1);
            }
        }
        self.store_io(f)
    }
    fn fence_seen(&mut self, t: Ticket) -> Fence {
        self.fence_looks += 1;
        if let Some(n) = self.fence_every {
            // (the model IOMMU: it runs the queue only once in `n` looks)
            if self.fence_looks.is_multiple_of(n) {
                self.sim.process_commands();
            }
        }
        let (_, sh, _) = self.store.parts();
        let sim = std::cell::RefCell::new(&mut self.sim);
        sh.fence_look(
            t,
            || sim.borrow_mut().read32(regs::CQH),
            || sim.borrow_mut().read32(regs::CQCSR),
        )
    }
    fn cq_stamp(&mut self) -> (u64, u32) {
        let p = self.store.parts().1.pushed();
        (p, self.sim.read32(regs::CQH))
    }
    fn aim_ready(&self, v: kcore::ipc::VectorRef, idle: bool) -> bool {
        self.vecs.words().aim_ready(&self.ids.words(), v, idle)
    }
    fn aim_busy(&self, v: kcore::ipc::VectorRef) -> bool {
        self.vecs.words().moving(v)
    }
    fn device_ok(&self, device_id: u64) -> bool {
        device_id < 64
    }
    fn now(&self) -> u64 {
        self.clock
    }
    fn fence_bound(&self) -> u64 {
        FENCE_BOUND
    }
    fn caller_killed(&self) -> bool {
        self.caller_killed
    }
    fn relax(&mut self) {
        self.clock += 1;
        self.caller_killed |= self.kill_at_relax;
        if let Some(d) = self.probe {
            self.probes += 1;
            assert!(
                !self.store.destroy_begin(&mut self.sim, d, false),
                "a second destroyer began between the holds"
            );
            assert!(
                self.store.next_detaching().is_none(),
                "the device worker was offered a destruction that is not quarantined"
            );
        }
        if !self.stall {
            // (the device's work, not the kernel's: exempt from the allocation-failure sweep)
            EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.sim.process_commands();
            EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some((did, iova)) = self.fault_in_relax.take() {
            let _ = self.sim.write(did, iova, 1);
            self.fault_interrupt();
        }
        // (the harts take their messages and do the work they were asked to: an interrupt window)
        self.relax_harts();
    }
    fn fence_timeout(&mut self, device: Option<u32>) {
        self.timeouts.push(device);
    }
    fn irq<T>(&mut self, f: impl FnOnce(IrqCtx<'_>, &IoMem) -> T) -> Option<T> {
        if let Some((v, n)) = self.cancel_taken {
            if self.vecs.words().still_taken(v) {
                if n == 0 {
                    self.vecs.words().mark_placed(v);
                    self.cancel_taken = None;
                } else {
                    self.cancel_taken = Some((v, n - 1));
                }
            }
        }
        let w = &mut self.w;
        // (the interrupt table's hold, for the lock oracle: no `HT` may be taken inside it, ODV3)
        let _aia = kcore::order::aia_hold();
        let mut cx = w.objs.cx();
        Some(f(
            IrqCtx {
                v: Some(cx.view()),
                caller: Some((ksys::Handles::exclusive(&mut w.handles), w.job)),
                jobs: &mut w.jobs,
                ids: &mut self.ids,
                vecs: &mut self.vecs,
                harts: &mut self.harts,
            },
            self.io,
        ))
    }
    fn irq_iommu<T>(
        &mut self,
        f: impl FnOnce(IrqCtx<'_>, &IoMem, &mut Io<'_, HostDir, Self::R>, &mut dyn FramesAt) -> T,
    ) -> Option<T> {
        if std::mem::take(&mut self.obj_ran) {
            if let Some(hook) = self.after_obj_hook.take() {
                hook(self);
            }
        }
        let w = &mut self.w;
        let _aia = kcore::order::aia_hold();
        let mut cx = w.objs.cx();
        let (unit, sh, dir) = self.store.parts();
        let mut u = HostUnit {
            unit,
            sim: &mut self.sim,
            sh,
            takes: &mut self.unit_takes,
            mark: None,
        };
        let mut io = Io {
            dir,
            sh,
            unit: &mut u,
        };
        let mut fr = HostFrames { db: &mut w.mm.db };
        Some(f(
            IrqCtx {
                v: Some(cx.view()),
                caller: Some((ksys::Handles::exclusive(&mut w.handles), w.job)),
                jobs: &mut w.jobs,
                ids: &mut self.ids,
                vecs: &mut self.vecs,
                harts: &mut self.harts,
            },
            self.io,
            &mut io,
            &mut fr,
        ))
    }
    // (the device worker's side, run in place: the unit has no thread here. A queue made inside the unit is run again after it)
    fn queue_device_work(&mut self) {
        if self.worker_held {
            self.pending_unit = true;
            return;
        }
        if self.in_unit {
            self.unit_again = true;
            return;
        }
        self.in_unit = true;
        loop {
            self.unit_again = false;
            let _ = kio::device_unit(self);
            if !self.unit_again {
                break;
            }
        }
        self.in_unit = false;
    }
    fn vec_owed(&self) -> u64 {
        self.vecs
            .owed_gauge()
            .load(std::sync::atomic::Ordering::SeqCst)
    }
    fn device_completions(&self) -> u64 {
        self.completions
    }
    fn wait_device_completion(&mut self, seen: u64, _within_ns: u64) {
        self.completion_waits += 1;
        self.release_notes();
        // (a mover preempted in the middle of a route's move gets the hart: it ends its move and says so, as `retarget` does)
        if self.worker_held {
            // (the worker gets its hart now: it runs what was queued)
            self.worker_held = false;
            self.pending_unit = false;
            self.queue_device_work();
        }
        let mut spins = 0;
        while self.completions == seen && spins < 4 * FENCE_BOUND {
            self.relax();
            self.queue_device_work();
            spins += 1;
        }
    }
    fn move_ends(&self) -> u64 {
        self.move_ends
    }
    fn wait_move_end(&mut self, _seen: u64, _within_ns: u64) {
        // (a mover preempted in the middle of a route's move gets the hart: it ends its move and says so, as `retarget` does)
        if let Some(v) = self.preempted_mover.take() {
            self.vecs.unbusy(v);
            kio::settle_moves(self);
        }
        self.relax();
    }
    fn note_move_end(&mut self) {
        self.move_ends += 1;
    }
    fn destruction_ended(&mut self) {
        if self.hold_notes {
            self.late_notes += 1;
        } else {
            self.completions += 1;
        }
    }
    fn terminated(&mut self, tag: [u64; 2]) {
        if let Some(obj) = ObjId::from_words(tag) {
            self.terminated_raised +=
                u64::from(ipc::iodomain_terminated(&mut self.w.objs.cx(), obj));
        }
    }
}

/// The host's unit (ODV4, `kcore::iodomain::UnitAt`): no lock, but the order oracle's mark of `IOMMU` (and the check that nothing after it is held) from a step's
/// first reach to its let-go, as the kernel's lock would be, and each take counted (`Host::unit_takes`).
struct HostUnit<'a, 'm> {
    unit: &'a mut IoUnit,
    sim: &'a mut Sim<'m, IoMem>,
    sh: &'a IoShared,
    takes: &'a mut u64,
    mark: Option<kcore::order::Hold>,
}

impl<'m> UnitAt<Sim<'m, IoMem>> for HostUnit<'_, 'm> {
    fn get(&mut self) -> (&mut IoUnit, &mut Sim<'m, IoMem>) {
        if self.mark.is_none() {
            kcore::order::check_take(kcore::order::After::Iommu);
            self.mark = Some(kcore::order::hold(kcore::order::After::Iommu));
            *self.takes += 1;
        }
        (&mut *self.unit, &mut *self.sim)
    }
    fn let_go(&mut self) {
        if self.mark.take().is_some() {
            self.unit.publish(self.sh);
        }
    }
}

/// The host's frame guard: the frame database (no lock and no mark, as the kernel's guard is none).
struct HostFrames<'a> {
    db: &'a mut FrameDb,
}

impl FramesAt for HostFrames<'_> {
    fn db(&mut self) -> &mut FrameDb {
        &mut *self.db
    }
    fn let_go(&mut self) {}
}

impl<'m> Host<'m> {
    pub fn new(io: &'m IoMem) -> Host<'m> {
        Host::with_world(io, world_with_frames(64, 2048))
    }

    /// The IOMMU brought up over `w`, from its frames (`BOOT_FRAMES` of them, counted in `w.extra_frames`).
    pub fn with_world(io: &'m IoMem, mut w: World) -> Host<'m> {
        let mut sim = Sim::new(
            io,
            SimConfig {
                auto_process: false,
                ..SimConfig::qemu()
            },
        );
        let db = &mut w.mm.db;
        let dir = db.alloc().unwrap() << 12;
        let cq = db.alloc().unwrap() << 12;
        let fqp = db.alloc().unwrap() << 12;
        let q = db.alloc_contiguous(4).unwrap() << 12;
        let ddt = Ddt::new(io, dir, Levels::One, Format::Extended).unwrap();
        let cmdq = CmdQueue::new(cq, 256).unwrap();
        let fq = FaultQueue::new(fqp, 128).unwrap();
        let quarantine = Iopt::new(io, q, PtMode::Sv39x4).unwrap();
        sim.write64(regs::CQB, cmdq.cqb());
        sim.write32(regs::CQCSR, regs::QCSR_EN);
        sim.write64(regs::FQB, fq.fqb());
        sim.write32(regs::FQCSR, regs::QCSR_EN);
        sim.write64(regs::DDTP, Ddtp::directory(Levels::One, dir).bits());
        let store = IoDomains::new(ddt, cmdq, &quarantine, 0x5eed_6666).unwrap();
        w.extra_frames += BOOT_FRAMES;
        Host {
            w,
            io,
            sim,
            store,
            fq,
            clock: 0,
            stall: false,
            timeouts: vec![],
            fault_in_relax: None,
            ids: MsiIds::new(usize::from(HARTS), NUM_IDS).unwrap(),
            vecs: Vectors::new(usize::from(HARTS) * NUM_IDS as usize * 2).unwrap(),
            harts: HostHarts {
                here: 0,
                offline: [false; HARTS as usize],
                asked: BTreeSet::new(),
                deaf: None,
            },
            seen: 0,
            notices: 0,
            fired: 0,
            no_route: 0,
            worker_held: false,
            pending_unit: false,
            preempted_mover: None,
            move_ends: 0,
            completion_waits: 0,
            in_unit: false,
            unit_again: false,
            completions: 0,
            terminated_raised: 0,
            run_worker_before_iommu: None,
            cancel_taken: None,
            late_notes: 0,
            hold_notes: false,
            look_hook: None,
            after_obj_hook: None,
            caller_killed: false,
            kill_at_relax: false,
            probe: None,
            probes: 0,
            obj_ran: false,
            in_look_hook: false,
            looks: 0,
            hook_runs: 0,
            creates: 0,
            before_create_hook: None,
            force_full: false,
            full_paths: 0,
            closes_new: 0,
            unit_takes: 0,
            fence_looks: 0,
            fence_every: None,
        }
    }

    /// The store's steps over the host's unit, cells and frames (`IoEnv::iommu` without the hooks of another thread's interleaving).
    pub fn store_io<T>(
        &mut self,
        f: impl FnOnce(&mut Io<'_, HostDir, Sim<'m, IoMem>>, &IoMem, &mut FrameDb) -> T,
    ) -> T {
        let (unit, sh, dir) = self.store.parts();
        let mut u = HostUnit {
            unit,
            sim: &mut self.sim,
            sh,
            takes: &mut self.unit_takes,
            mark: None,
        };
        let mut io = Io {
            dir,
            sh,
            unit: &mut u,
        };
        f(&mut io, self.io, &mut self.w.mm.db)
    }

    /// The call alone, as the kernel's dispatch runs it (`None`: not a call the host layer handles).
    pub fn dispatch(&mut self, n: usize, a: [u64; 6]) -> Option<Reply> {
        Some(match n {
            nr::IODOMAIN_CREATE => kio::iodomain_create(self, a),
            nr::IODOMAIN_MAP => kio::iodomain_map(self, a),
            nr::IODOMAIN_UNMAP => kio::iodomain_unmap(self, a),
            nr::IODOMAIN_DESTROY => kio::iodomain_destroy(self, a),
            nr::IODOMAIN_FAULT_READ => kio::iodomain_fault_read(self, a),
            nr::VMO_CREATE_DMA_IN => kio::vmo_create_dma_in(self, a),
            nr::VMO_CREATE_PHYSICAL => kio::vmo_create_physical(self, &PHYS_WINDOWS, a),
            nr::IODOMAIN_GRANT_VECTOR => kio::iodomain_grant_vector(self, a),
            nr::INTERRUPT_ACK => match kio::interrupt_ack_vector(self, a) {
                Some(r) => r,
                None => return self.w.call(n, a),
            },
            // (the host has no wired sources: a handle that is no vector's is the wired path's, which the host does not run)
            nr::INTERRUPT_DELIVER_HERE => kio::interrupt_deliver_here_vector(self, a)
                .unwrap_or(Err((Status::NotSupported, None, None))),
            nr::OBJECT_WAIT => {
                kio::first_wait_vector(self, Handle(a[0]));
                return self.w.call(n, a);
            }
            _ => return self.w.call(n, a),
        })
    }

    pub fn call(&mut self, n: usize, a: [u64; 6]) -> Reply {
        let r = self.dispatch(n, a).expect("handled");
        // the tail of every call: what died is cleaned up and the destructions it began are completed
        self.settle();
        r
    }
    pub fn ok(&mut self, n: usize, a: [u64; 6]) -> (Option<u64>, Option<u64>) {
        self.call(n, a).expect("succeeds")
    }
    pub fn err(&mut self, n: usize, a: [u64; 6]) -> Status {
        self.call(n, a).expect_err("fails").0
    }
    pub fn narrow(&mut self, h: u64, rights: Rights) -> u64 {
        self.ok(nr::HANDLE_DUPLICATE, [h, u64::from(rights.0), 0, 0, 0, 0])
            .0
            .unwrap()
    }
    pub fn close(&mut self, h: u64) {
        self.ok(nr::HANDLE_CLOSE, [h, 0, 0, 0, 0, 0]);
    }

    /// The kernel's `cleanup_dead` and its tail: a dead domain object begins its destruction (6.3 step 1) and drops its use of its job.
    pub fn settle(&mut self) {
        loop {
            let mut any = false;
            while let Some(o) = self.w.objs.cx().take_cleanup() {
                any = true;
                match o {
                    KObj::Vmo(id, _) => {
                        let _ = self.w.vmos.release(&mut self.w.mm, &mut self.w.jobs, id.id);
                    }
                    KObj::Job(j) => {
                        assert!(
                    kcore::ipc::job_object_gone(&mut self.w.objs.cx(), &mut self.w.jobs, &j).is_none(),
                    "no exception channel in this world (JBO2: the end would be the destroyer's to close)"
                );
                    }
                    KObj::IoDomain(d) => {
                        self.probe = Some(kcore::iodomain::DomainId::from_raw(d.domain));
                        kio::iodomain_closed(self, d.domain);
                        self.probe = None;
                        self.w.jobs.release(d.job);
                    }
                    KObj::Interrupt(i) => {
                        if let Some(v) = i.vector {
                            let vecs = &mut self.vecs;
                            let (unit, sh, dir) = self.store.parts();
                            let mut u = HostUnit {
                                unit,
                                sim: &mut self.sim,
                                sh,
                                takes: &mut self.unit_takes,
                                mark: None,
                            };
                            kio::vector_closed(
                                vecs,
                                &mut Io {
                                    dir,
                                    sh,
                                    unit: &mut u,
                                },
                                self.io,
                                v,
                            );
                        }
                    }
                    _ => {}
                }
            }
            if !any {
                break;
            }
        }
        self.settle_domains();
    }

    /// The domains `cleanup_keep` found dead begin their destruction; then every destruction begun is completed and the VMOs
    /// whose last holder went are freed.
    pub fn settle_domains(&mut self) {
        for d in std::mem::take(&mut self.w.io_dead) {
            kio::iodomain_closed(self, d.domain);
            self.w.jobs.release(d.job);
        }
        for v in std::mem::take(&mut self.w.vec_dead) {
            let vecs = &mut self.vecs;
            let (unit, sh, dir) = self.store.parts();
            let mut u = HostUnit {
                unit,
                sim: &mut self.sim,
                sh,
                takes: &mut self.unit_takes,
                mark: None,
            };
            kio::vector_closed(
                vecs,
                &mut Io {
                    dir,
                    sh,
                    unit: &mut u,
                },
                self.io,
                v,
            );
        }
        // (ODV1, the device worker's unit: the destructions begun, the harts' work, the moves an evacuation began, the revokes a close began, the charges
        // given back; run until nothing is left, a few bounds of the clock at most)
        let t0 = self.clock;
        loop {
            self.relax_harts();
            self.queue_device_work();
            // (a hart's retire that ends a route queues the unit in the kernel: here the loop looks again while identities are still being retired)
            if (!self.store.unfinished() && self.vecs.counts().dead == 0)
                || self.clock.saturating_sub(t0) >= 4 * FENCE_BOUND
            {
                break;
            }
            self.relax();
        }
        self.w.vmos.drain_all(&mut self.w.mm, &mut self.w.jobs);
    }

    /// The completions the worker made late (`run_worker_before_iommu`) are noted now.
    pub fn release_notes(&mut self) {
        self.completions += std::mem::take(&mut self.late_notes);
    }

    /// The harts take their messages and do their work, with no clock tick.
    pub fn relax_harts(&mut self) {
        self.take_messages();
        self.hart_work();
    }

    /// Every message the simulated IOMMU delivered since the last look, taken by the hart whose file it names (an offline hart still
    /// takes its file's).
    pub fn take_messages(&mut self) {
        while let Some(d) = self.sim.deliveries().get(self.seen).copied() {
            self.seen += 1;
            let f = d.page.wrapping_sub(IMSIC_BASE) / 4096;
            let (Ok(hart), Ok(id)) = (u16::try_from(f), u16::try_from(d.identity)) else {
                self.no_route += 1;
                continue;
            };
            if hart >= HARTS || d.page & 0xfff != 0 {
                self.no_route += 1;
                continue;
            }
            self.deliver_one(Place { hart, id });
        }
    }

    /// One message on identity `p`, as the kernel's `deliver_one`.
    pub fn deliver_one(&mut self, p: Place) {
        match self.ids.slot(p) {
            Some(
                Slot::Live {
                    route: Route::Vector(_),
                    ..
                }
                | Slot::Moved {
                    route: Route::Vector(_),
                    ..
                }
                | Slot::Retiring {
                    route: Route::Vector(_),
                    moved: true,
                },
            ) => {
                self.notices += 1;
                if kcore::iovec::notice_in(
                    &self.vecs.words(),
                    &self.ids.words(),
                    &mut self.w.objs.cx().view(),
                    self.io,
                    p,
                ) == Some(true)
                {
                    self.fired += 1;
                }
            }
            Some(Slot::Retiring { moved: false, .. }) => {}
            _ => self.no_route += 1,
        }
    }

    /// The harts asked to work in their files open their Opening identities and retire their Retiring ones (the kernel's `deliver`).
    pub fn hart_work(&mut self) {
        let mut skipped = BTreeSet::new();
        while let Some(f) = self.harts.asked.pop_first() {
            if self.harts.deaf == Some(f) {
                skipped.insert(f);
                continue;
            }
            for id in 2..=self.ids.num_ids() {
                let p = Place { hart: f, id };
                match self.ids.slot(p) {
                    Some(Slot::Opening { .. }) => {
                        if let Some(o) = self.ids.opened(p) {
                            if let Some(r) = o.retiring {
                                self.harts.asked.insert(r.hart);
                            }
                        }
                    }
                    Some(Slot::Retiring { .. }) => {
                        if let Some((Route::Vector(n), _)) = self.ids.retired(p) {
                            self.vecs.retired(&self.ids, n);
                        }
                    }
                    _ => {}
                }
            }
        }
        // (a deaf hart keeps its request, as an unanswered inter-hart interrupt stays pending)
        self.harts.asked.extend(skipped);
    }

    /// Device `did` writes the MSI-X message of vector `k` (its address and the data word), then the harts take what it sent.
    pub fn signal(&mut self, did: u32, k: u64) -> Result<iommucore::sim::WriteOutcome, u16> {
        self.signal_raw(
            did,
            IoDomains::vector_address(k as u16),
            abi::iodomain::MSI_DATA as u32,
        )
    }
    /// Device `did` writes `data` at `addr` (a message, forged or not), then the fault interrupt and the harts take what it did.
    pub fn signal_raw(
        &mut self,
        did: u32,
        addr: u64,
        data: u32,
    ) -> Result<iommucore::sim::WriteOutcome, u16> {
        let r = self.sim.write(did, addr, data);
        self.fault_interrupt();
        self.relax_harts();
        r
    }

    /// `iodomain_grant_vector`: the interrupt handle and the MSI-X address.
    pub fn grant(&mut self, d: u64, k: u64) -> (u64, u64) {
        let (h, addr) = self.ok(nr::IODOMAIN_GRANT_VECTOR, [d, k, 0, 0, 0, 0]);
        (h.unwrap(), addr.unwrap())
    }
    /// Is interrupt object `h` signalled (INTERRUPT)?
    pub fn interrupt_pending(&self, h: u64) -> bool {
        self.w.objs.with_obj(
            self.obj_of(h),
            |o| matches!(o, KObj::Interrupt(i) if i.fired),
        ) == Some(true)
    }

    pub fn resource(&mut self) -> u64 {
        let w = &mut self.w;
        ipc::resource_object_create_in(
            &mut w.objs.cx(),
            &mut w.handles,
            &mut Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    }
    /// A handle to the root job's one object (JBO1: made the first time).
    pub fn root_job(&mut self, rights: Rights) -> u64 {
        let w = &mut self.w;
        super::job_handle_in(
            &mut w.objs.cx(),
            &mut w.handles,
            &mut w.jobs,
            JobId::ROOT,
            rights,
        )
    }
    /// A child of the root job with the six limits (`UNLIMITED` for none).
    pub fn child_job(&mut self, l: [u64; 6]) -> u64 {
        let root = self.root_job(Rights::JOB);
        let bytes: Vec<u8> = l.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.w.poke(BASE, &bytes);
        self.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0])
            .0
            .unwrap()
    }
    /// `job_set_limits` on `job` with the whole record (AC3: the call `job_set_io_limits` is gone): no limit on the six counted resources, the kernel-bytes
    /// limit derived, none on large pages, no region limit, and these limits on I/O-mapped pages and on interrupt vectors (`UNLIMITED` for none of its own).
    /// The status.
    pub fn set_io_limits(&mut self, job: u64, pages: u64, vectors: u64) -> Status {
        use abi::job_limits::{IO_PAGES, IO_VECTORS};
        let u = kcore::job::UNLIMITED;
        let set =
            (if pages == u { 0 } else { IO_PAGES }) | (if vectors == u { 0 } else { IO_VECTORS });
        let rec: Vec<u8> = [u, u, u, u, u, u, 0, u, set, 0, pages, vectors]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        self.w.poke(BASE, &rec);
        match self.call(nr::JOB_SET_LIMITS, [job, BASE, rec.len() as u64, 0, 0, 0]) {
            Ok(_) => Status::Ok,
            Err(e) => e.0,
        }
    }
    /// `job_set_limits` with only a limit on the job's pages (so, derived, on its kernel bytes: an eighth of them, in bytes). The status.
    pub fn set_page_limit(&mut self, job: u64, pages: u64) -> Status {
        let u = kcore::job::UNLIMITED;
        let rec: Vec<u8> = [u, u, pages, u, u, u, 0, u, 0, 0, u, u]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        self.w.poke(BASE, &rec);
        match self.call(nr::JOB_SET_LIMITS, [job, BASE, rec.len() as u64, 0, 0, 0]) {
            Ok(_) => Status::Ok,
            Err(e) => e.0,
        }
    }
    pub fn job_of(&self, h: u64) -> JobId {
        let e = self.w.handles.get(Handle(h)).unwrap();
        match self.w.objs.with_obj(e.obj, |o| match o {
            KObj::Job(j) => Some(j.id),
            _ => None,
        }) {
            Some(Some(id)) => id,
            _ => panic!("not a job"),
        }
    }
    pub fn obj_of(&self, h: u64) -> ObjId {
        self.w.handles.get(Handle(h)).unwrap().obj
    }
    pub fn vmo_id(&self, h: u64) -> u64 {
        match self.w.objs.with_obj(self.obj_of(h), |o| match o {
            KObj::Vmo(id, _) => Some(*id),
            _ => None,
        }) {
            Some(Some(id)) => id.id,
            _ => panic!("not a VMO"),
        }
    }
    /// The frames of `pages` pages of a DMA VMO from page `first`.
    pub fn frames(&self, vmo: u64, first: u64, pages: u64) -> Vec<Pfn> {
        let mut out = vec![0; pages as usize];
        assert!(self.w.vmos.io_frames(self.vmo_id(vmo), first, &mut out));
        out
    }

    pub fn domain(&mut self, res: u64, device: u64) -> u64 {
        self.ok(nr::IODOMAIN_CREATE, [res, device, 0, 0, 0, 0])
            .0
            .unwrap()
    }
    pub fn dma(&mut self, res: u64, pages: u64) -> u64 {
        self.ok(nr::VMO_CREATE_DMA_IN, [res, pages, 0, 0, 0, 0])
            .0
            .unwrap()
    }
    pub fn map(&mut self, d: u64, vmo: u64, first: u64, pages: u64, access: u64) -> u64 {
        self.ok(nr::IODOMAIN_MAP, [d, vmo, first * 4096, pages, access, 0])
            .0
            .unwrap()
    }

    /// Does device `did` reach exactly `frames` from `iova` on (reads), and fault just past them?
    pub fn reaches(&mut self, did: u32, iova: u64, frames: &[Pfn]) -> bool {
        frames
            .iter()
            .enumerate()
            .all(|(i, &f)| self.sim.read(did, iova + i as u64 * 4096) == Ok(f << 12))
    }
    pub fn blocked(&mut self, did: u32, iova: u64, pages: u64) -> bool {
        (0..pages).all(|i| self.sim.read(did, iova + i * 4096).is_err())
    }

    /// The fault interrupt: the queue drained into the store, and DEVICE_FAULT raised on the domains that took a record (7.4).
    pub fn fault_interrupt(&mut self) {
        loop {
            let tail = self.sim.read32(regs::FQT);
            let Some(rec) = self.fq.pop(self.io, tail) else {
                break;
            };
            // (as the kernel's handler: the record under `IOMMU`, then under its domain's `IODOM` (P19), the signal once they are let go)
            let clock = self.clock;
            let out = self.store_io(|s, _, _| s.fault(rec, clock, 1000));
            if let Some(obj) = out.tag.and_then(ObjId::from_words) {
                ipc::iodomain_fault_added(&mut self.w.objs.cx(), obj, out.seq);
            }
        }
        let head = self.fq.head();
        self.sim.write32(regs::FQH, head);
    }

    pub fn io_used(&self, job: JobId) -> u64 {
        self.w.jobs.io_usage(job, IoResource::MappedPages).unwrap()
    }
    /// The kernel bytes `job` holds once the credits of objects that died are applied (AC4: an object is charged to the job its call named, so a dead one's credit,
    /// which the ledger takes at the next charge or reading, is part of what the job holds until then).
    pub fn kernel_bytes(&mut self, job: JobId) -> u64 {
        self.w.jobs.usage(job).unwrap().get(Resource::KernelBytes)
    }
}
