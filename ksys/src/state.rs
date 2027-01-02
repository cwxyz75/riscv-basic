//! The state of user mode (TS3): the kernel objects, the processes, the threads' starts, the wait tables, and the kernel's own handles. The
//! syscall functions that act on it take `&mut UserState` and what the machine provides, so they run on the host.

use crate::part::{PartDir, UThread, UserPart};
use alloc::vec::Vec;
use core::sync::atomic::AtomicU64;
use kcore::ipc::Kobjs;
#[allow(unused_imports)]
use kcore::job::JobsAt;
use kcore::sched::Tid;

/// What a new user thread needs to start: written by its spawner into the thread's own record before the record is published (OLF1), and taken by the
/// thread itself at its first run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ThreadStart {
    pub pid: u64,
    /// The registers the thread starts with, for one that has no register image of its own.
    pub entry: u64,
    pub sp: u64,
    pub arg: u64,
    /// `thread_spawn`'s thread pointer, and whether `a1` is the tid.
    pub tp: u64,
    pub spawned: bool,
    /// The value of register `a2` at the thread's first instruction: the base of the system library (AB7).
    pub a2: u64,
}

// (by hand, not derived: the derived `fmt` of this many fields is over KT13's 1 KiB frame in an unoptimised build)
impl core::fmt::Debug for ThreadStart {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ThreadStart of {} at {:#x}", self.pid, self.entry)
    }
}

/// The part of the user state every hart reaches with no global lock (OLF1): the tables with locks of their own and the words and counters that are
/// atomics. The kernel keeps a share of it for good; a call with no `OBJ0` runs over it and a section of its own ([`ProcCx`]).
pub struct Shared {
    /// Vacant address-space cells, made at boot (KT9, T177: an `Arc` cannot be made fallibly, so `process_create` arms one of these and teardown gives it
    /// back).
    pub as_pool: klock::aspool::AsPool,
    /// The address-space identifier allocator (L18): every process holds a tag from it.
    pub asids: kcore::asid::Asids,
    /// The next exception serial.
    pub next_exc: AtomicU64,
    /// The generation new handle tables start their slots at (0; `ff=handlegen:` in test builds).
    pub first_handle_gen: u64,
    /// Handles the kernel itself holds (the creator's ends of bootstrap channels): an `HtCell` of the last instance of `HT`.
    pub ktable: alloc::sync::Arc<klock::htcell::HtCell>,
    /// The objects: the registry with its observers, timers and ports.
    pub reg: alloc::sync::Arc<kcore::object::Registry<kcore::ipc::KObj>>,
    /// The system-wide ceilings (PL8): processes and user threads are checked against them, the object ones live in the registry.
    pub backstops: kcore::limits::Backstops,
    /// The processes that are out under `backstops.processes`: exact, with a stock per hart.
    pub process_count: kcore::backstop::Backstop,
    /// The user threads that are out under `backstops.user_threads`.
    pub thread_count: kcore::backstop::Backstop,
    /// The interrupt object that owns each source, by source number (S6a-2): sized once at boot to the controller's source count (`with_irq_slots`;
    /// empty without a controller) and never grown, so no syscall allocates here. A word per source read by the external-interrupt path with no lock
    /// (OSP5 item 4, `kcore::irqown`); the kernel keeps a share for that path.
    pub irq_owners: alloc::sync::Arc<kcore::irqown::IrqOwners>,
    /// The job heads (JBO1, `kcore::jobhead`): a share of the ledger's (`Jobs::heads_shared`), which the kernel sets at boot and a host world that pairs a
    /// ledger with this state sets from it; a fresh, empty table otherwise. Read by the whole-graph sweep for its roots: a job object held only by its
    /// structure reference (`JobHeads::held_objects_whole_table`) is reachable.
    pub job_heads: alloc::sync::Arc<kcore::jobhead::JobHeads>,
    /// The process table (`klock::ptab`: a lock per shard for an insert and a remove, none to read).
    pub procs: crate::ProcTable,
    /// The CPU clocks of the processes (OF2): one record per live process, charged by the scheduler's accounting of its threads. The kernel replaces it with the
    /// scheduler's own table at boot; the host tests' is a table of their own that nothing charges.
    pub clocks: alloc::sync::Arc<kcore::cpuclock::ClockTable>,
    /// Where the user threads' records are (TTB3): each thread's user part lives in its own record in the kernel's thread table, found through this
    /// directory (the kernel installs its own at boot; the host tests' is a map of their own). Everything a thread's later life writes is a field of its
    /// part, so nothing after the spawn can fail for want of memory (KT9, T177).
    pub parts: &'static dyn PartDir,
}

/// Everything the syscall layer keeps about user mode: what every hart reaches ([`Shared`]), and what is its one holder's.
pub struct UserState {
    pub shared: alloc::sync::Arc<Shared>,
    /// The answer the full path's sections collect in (ORG1, LA3 K22): one for the state's one holder, never the registry's. Reached with the registry as
    /// `objs()`, an `ObjsCx` whose methods keep the registry's names; a converted call (ORG4) brings its own answer.
    pub sec: kcore::observe::Section,
    /// The root job's one object (JBO1, OD336 (1)): made once at boot (`crate::roots::make_root_job`), its creating reference the kernel's for good, and
    /// given to each program it starts as a new handle (`crate::roots::give_root_job`). A root of every whole-graph sweep. `None` until made (and in the
    /// host worlds that make none).
    pub root_job: Option<kcore::object::ObjId>,
}

impl core::ops::Deref for UserState {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.shared
    }
}

/// The host tests set up their worlds by field. The kernel's writes go through [`UserState::boot_mut`].
#[cfg(feature = "host")]
impl core::ops::DerefMut for UserState {
    fn deref_mut(&mut self) -> &mut Shared {
        self.boot_mut()
    }
}

/// What a process or thread call runs over (OLF1): the shared state and the call's own section.
pub struct ProcCx<'a> {
    pub shared: &'a Shared,
    pub sec: &'a mut kcore::observe::Section,
}

impl core::ops::Deref for ProcCx<'_> {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        self.shared
    }
}

impl ProcCx<'_> {
    /// [`UserState::sweep_whole`] over a section of the caller's own, the root job's object named by the caller.
    pub fn sweep_whole(
        &mut self,
        root_job: Option<kcore::object::ObjId>,
        col: &mut kcore::collect::Collector,
        budget: usize,
    ) {
        let Shared {
            reg,
            procs,
            ktable,
            job_heads,
            ..
        } = self.shared;
        let k = crate::collect::KernelRoots {
            ktable,
            root_job,
            job_heads,
        };
        let shared = procs.shared().clone();
        kcore::ipc::Kobjs::new(reg, self.sec)
            .collecting(|cx| crate::collect::sweep_whole(col, cx, &shared, &k, budget));
    }

    /// The registry with the call's section.
    pub fn objs(&mut self) -> Kobjs<'_> {
        Kobjs::new(&self.shared.reg, self.sec)
    }
}

/// What the process and thread calls' entry points take: a [`ProcCx`] (the kernel's, with no `OBJ0`) or a whole [`UserState`] (the host tests').
pub trait AsProcCx {
    fn proc_cx(&mut self) -> ProcCx<'_>;
}

impl AsProcCx for UserState {
    fn proc_cx(&mut self) -> ProcCx<'_> {
        ProcCx {
            shared: &self.shared,
            sec: &mut self.sec,
        }
    }
}

impl AsProcCx for ProcCx<'_> {
    fn proc_cx(&mut self) -> ProcCx<'_> {
        ProcCx {
            shared: self.shared,
            sec: &mut *self.sec,
        }
    }
}

/// The hart this runs on (the host tests' is 0).
pub fn hart() -> usize {
    <klock::aslock::HookMachine as klock::Machine>::hart()
}

impl Shared {
    /// One more process under its backstop: false at it.
    #[must_use]
    pub fn reserve_process(&self) -> bool {
        self.process_count
            .reserve(hart(), self.backstops.processes as u64)
    }

    pub fn release_process(&self) {
        self.process_count
            .release(hart(), self.backstops.processes as u64);
    }

    /// One more user thread under its backstop: false at it.
    #[must_use]
    pub fn reserve_thread_slot(&self) -> bool {
        self.thread_count
            .reserve(hart(), self.backstops.user_threads as u64)
    }

    pub fn release_thread_slot(&self) {
        self.thread_count
            .release(hart(), self.backstops.user_threads as u64);
    }

    /// The next exception serial.
    pub fn next_exc_serial(&self) -> u64 {
        self.next_exc
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
    }
}

impl UserState {
    /// The shared state, to set up: boot and the host tests only, while nothing else holds a share of it.
    #[allow(clippy::expect_used)] // INVARIANT: boot, before the kernel keeps its share
    pub fn boot_mut(&mut self) -> &mut Shared {
        alloc::sync::Arc::get_mut(&mut self.shared)
            .expect("the shared state is set up while something holds a share of it")
    }

    /// Make the pool of `n` vacant address-space cells for `process_create` (boot, and the host tests' worlds: an allocation failure there is a failure
    /// to start). Before any cell is taken.
    #[allow(clippy::expect_used)] // INVARIANT: boot and test setup only: allocation failure there is a failure to start
    pub fn fill_as_pool(&mut self, n: usize) {
        self.boot_mut().as_pool =
            klock::aspool::AsPool::try_new(n).expect("memory for the address-space cells");
    }

    /// The kernel's own roots (its handle table, the root job, the structure-held jobs), for the root walk of a sweep.
    pub fn kernel_roots(&self) -> crate::collect::KernelRoots<'_> {
        crate::collect::KernelRoots {
            ktable: &self.ktable,
            root_job: self.root_job,
            job_heads: &self.job_heads,
        }
    }

    /// Start a sweep with its roots to be shaded a process table per slice (T206): false if one runs.
    pub fn sweep_start(&mut self, col: &mut kcore::collect::Collector) -> bool {
        crate::collect::sweep_start(&mut col.sweep, self.reg.shared())
    }

    /// One slice of the running sweep (`collect::sweep_slice`, with the kernel's roots from this state).
    pub fn sweep_slice(
        &mut self,
        col: &mut kcore::collect::Collector,
        budget: usize,
    ) -> kcore::object::SweepStep {
        let UserState {
            shared,
            sec,
            root_job,
            ..
        } = self;
        let Shared {
            reg,
            procs,
            ktable,
            job_heads,
            ..
        } = &**shared;
        let k = crate::collect::KernelRoots {
            ktable,
            root_job: *root_job,
            job_heads,
        };
        let shared = procs.shared().clone();
        kcore::ipc::Kobjs::new(reg, sec)
            .collecting(|cx| crate::collect::sweep_slice(col, cx, &shared, Some(&k), budget))
            .unwrap_or(kcore::object::SweepStep::More)
    }

    /// One bounded unit of the collector's work (`collect::unit`), over this state: the host worlds' collector and a creating call's round
    /// (`kcore::collect::Role`).
    pub fn unit(
        &mut self,
        col: &mut kcore::collect::Collector,
        role: kcore::collect::Role,
        budget: usize,
    ) -> Unit {
        let UserState {
            shared,
            sec,
            root_job,
            ..
        } = self;
        let Shared {
            reg,
            procs,
            ktable,
            job_heads,
            ..
        } = &**shared;
        let k = crate::collect::KernelRoots {
            ktable,
            root_job: *root_job,
            job_heads,
        };
        let shared = procs.shared().clone();
        kcore::ipc::Kobjs::new(reg, sec)
            .collecting(|cx| crate::collect::unit(col, cx, &shared, Some(&k), role, budget))
    }

    /// The collector's unit (KSC6, OD297 layer 4).
    pub fn collect_unit(&mut self, col: &mut kcore::collect::Collector, budget: usize) -> Unit {
        self.unit(col, kcore::collect::Role::Collector, budget)
    }

    /// One round of a creating call that is short of room (KSC6): see `collect::unit`.
    pub fn help_unit(&mut self, col: &mut kcore::collect::Collector, budget: usize) -> Unit {
        self.unit(col, kcore::collect::Role::Helper, budget)
    }

    /// Finish a running pass, then run a whole-graph sweep from every root, to its end (`collect::sweep_whole`).
    pub fn sweep_whole(&mut self, col: &mut kcore::collect::Collector, budget: usize) {
        let UserState {
            shared,
            sec,
            root_job,
            ..
        } = self;
        ProcCx { shared, sec }.sweep_whole(*root_job, col, budget);
    }

    /// Every object something outside the registry can still reach: all processes' handles
    /// **and the kernel's own** (the creator ends of bootstrap channels). Any sweep must use
    /// all of these (a root left out is destroyed, whatever still points at it).
    pub fn roots_whole_table(&self) -> Vec<kcore::object::ObjId> {
        let mut all: Vec<kcore::object::ObjId> = Vec::new();
        for q in self.procs.values() {
            q.handles.with_table(|t| all.extend(t.objects()));
        }
        self.ktable.with_table(|t| all.extend(t.objects()));
        all.extend(self.root_job);
        all.extend(self.job_heads.held_objects_whole_table());
        all
    }
}

impl UserState {
    /// A state with room for `slots` interrupt sources (the controller's source count plus one; 0 without a controller). The host's world (`host` feature).
    #[cfg(feature = "host")]
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the user state, built once at boot by `kernel::user::fresh_state`, and by the host tests)
    pub fn with_irq_slots(slots: usize) -> UserState {
        let mut s = UserState::new();
        s.boot_mut().irq_owners = alloc::sync::Arc::new(kcore::irqown::IrqOwners::new(slots));
        s
    }

    /// `with_irq_slots` over the object slots `cells` (OSP4: the kernel's store, built on its own lock machine; an empty store).
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the user state, built once at boot by `kernel::user::fresh_state`)
    pub fn with_cells(
        cells: alloc::sync::Arc<dyn kcore::object::SlotCells<kcore::ipc::KObj>>,
        slots: usize,
        parts: &'static dyn crate::part::PartDir,
        job_heads: alloc::sync::Arc<kcore::jobhead::JobHeads>,
    ) -> UserState {
        let mut s = UserState::over(cells, parts, job_heads);
        s.boot_mut().irq_owners = alloc::sync::Arc::new(kcore::irqown::IrqOwners::new(slots));
        s
    }

    /// A state whose registry's slots are the host's store ([`host_cells`]: the host tests' worlds; the `host` feature).
    #[cfg(feature = "host")]
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the user state, built once at boot by `kernel::user::fresh_state`, and by the host tests)
    pub fn new() -> UserState {
        UserState::over(
            host_cells(),
            alloc::boxed::Box::leak(alloc::boxed::Box::new(crate::part::HostParts::new())),
            alloc::sync::Arc::new(kcore::jobhead::JobHeads::new()),
        )
    }

    #[allow(clippy::large_stack_frames)]
    // KT13: boot or test only, on a stack nothing else is under (the user state, built once at boot by `kernel::user::fresh_state`, and by the host tests)
    #[allow(clippy::panic, clippy::expect_used)] // INVARIANT: a failure to get the first room is a failure to start (boot, the tests)
    fn over(
        cells: alloc::sync::Arc<dyn kcore::object::SlotCells<kcore::ipc::KObj>>,
        parts: &'static dyn crate::part::PartDir,
        job_heads: alloc::sync::Arc<kcore::jobhead::JobHeads>,
    ) -> UserState {
        let backstops = kcore::limits::Backstops::DEFAULT;
        let shared = Shared {
            reg: alloc::sync::Arc::new(kcore::object::Registry::with_cells(cells)),
            procs: crate::ProcTable::new(),
            as_pool: klock::aspool::AsPool::try_new(16)
                .expect("memory for the address-space cells"),
            clocks: alloc::sync::Arc::new(kcore::cpuclock::ClockTable::default()),
            asids: kcore::asid::Asids::new(16),
            first_handle_gen: 0,
            next_exc: AtomicU64::new(1),
            parts,
            // (one end of each process's and job's exception channel lives here, and the creators' ends of bootstrap channels: bounded by the
            // object cap, whose charges the objects themselves carry)
            ktable: alloc::sync::Arc::new(klock::htcell::HtCell::new(
                u64::from(u32::MAX),
                abi::limits::MAX_OBJECTS,
                alloc::sync::Arc::new(kcore::handle::Growth::new()),
                alloc::sync::Arc::new(klock::htdir::Dir::new()),
            )),
            backstops,
            process_count: kcore::backstop::Backstop::new(PROCESS_BATCH, 1),
            thread_count: kcore::backstop::Backstop::new(THREAD_BATCH, 1),
            irq_owners: alloc::sync::Arc::new(kcore::irqown::IrqOwners::new(0)),
            job_heads,
        };
        let mut s = UserState {
            shared: alloc::sync::Arc::new(shared),
            sec: kcore::observe::Section::new(),
            root_job: None,
        };
        // (WOB2: every registry observes: the section's answer has its room first)
        if s.objs().obs_enable().is_err() {
            panic!("the object registry's first room");
        }
        s
    }
}

/// The domains of the state (OSP1, T70 section 3, SCHED-SMP-SPEC amendment (b)): each accessor below names the lock its domain has once `OBJ` is split, so the
/// day a lock is added the sites that will take it are the sites that call its accessors. The fields stay `pub` (the host tests build and read worlds by field,
/// and a borrow of two domains at once, `&mut objs` with `&procs`, is how most of the syscall layer works); **new code asks for a domain by its accessor**.
impl UserState {
    /// The kernel's own handle table (the lowest instance the sweep's cursor reaches last).
    pub fn kernel_handles(&self) -> &klock::htcell::HtCell {
        &self.shared.ktable
    }

    /// The handle table of process `pid`, behind its `HT` lock: a lookup through it takes none, a change takes it (`HtCell`).
    pub fn handles_of(&self, pid: u64) -> Option<&klock::htcell::HtCell> {
        self.shared.procs.get(&pid).map(|p| &*p.handles)
    }

    // ---- the objects (future: `OBJ` per object, two in ascending `ObjId` (`ObjPair`); `PORTQ` per port for its ready list; `TIMERQ` for the timers) ----

    /// The object registry, to read (future lock: the object's own `OBJ`, taken through `kcore::ipc::resolve`; the registry's slot map under the lock of the
    /// epic that gives it one).
    pub fn objects(&self) -> &kcore::object::Registry<kcore::ipc::KObj> {
        &self.shared.reg
    }

    /// The registry with the section's answer (ORG1, K22): what the calls take (`&mut s.objs()`). Its methods keep the registry's names.
    pub fn objs(&mut self) -> Kobjs<'_> {
        Kobjs::new(&self.shared.reg, &mut self.sec)
    }

    /// The object registry, to change (future lock: the `OBJ` of each object touched, two in `ObjId` order).
    pub fn objects_mut(&mut self) -> Kobjs<'_> {
        self.objs()
    }

    /// The registry, to change: boot and the host tests only, while no call holds a share of it (ORG4: the kernel keeps one for good once it is made, so every
    /// call over it holds `&Registry`). A share held elsewhere is a kernel bug.
    #[allow(clippy::expect_used)] // INVARIANT: boot, before the kernel keeps its share
    pub fn reg_boot(&mut self) -> &mut kcore::object::Registry<kcore::ipc::KObj> {
        let shared = alloc::sync::Arc::get_mut(&mut self.shared)
            .expect("the shared state is set up while something holds a share of it");
        alloc::sync::Arc::get_mut(&mut shared.reg)
            .expect("the registry is changed while a call holds it")
    }

    /// The registry's timers, to read (future lock: `TIMERQ`, one per hart's queue).
    pub fn timers(&self) -> &kcore::timer::TimerSet {
        &self.reg.timers
    }

    // ---- the process table ----

    /// The process table (its own locks).
    pub fn process_table(&self) -> &crate::ProcTable {
        &self.shared.procs
    }

    /// The process `pid` (the rule of `ProcTable::get`).
    pub fn process(&self, pid: u64) -> Option<&crate::Process> {
        self.shared.procs.get(&pid)
    }
}

impl Shared {
    /// The process a user thread belongs to (none: not a registered user thread). No lock: the pid is immutable from the record's insert.
    pub fn pid_of(&self, tid: Tid) -> Option<u64> {
        crate::part::with_part(self.parts, tid, |p| p.pid())
    }

    /// Run `f` on the user part of the live user thread `tid`, with no lock (`None`: a kernel thread, an unknown id or an ended thread).
    pub fn with_part<R>(&self, tid: Tid, f: impl FnOnce(&UserPart) -> R) -> Option<R> {
        crate::part::with_part(self.parts, tid, f)
    }

    /// Run `f` on the live user thread `tid` with its `THREAD` lock held. Nothing before `THREAD` in the order may be taken inside `f` (`HT`, the collector,
    /// another thread's lock); whatever else the caller holds.
    pub fn with_thread<R>(
        &self,
        tid: Tid,
        f: impl FnOnce(&mut crate::part::Locked<'_>) -> R,
    ) -> Option<R> {
        crate::part::with_thread(self.parts, tid, f)
    }

    /// The thread's suspend state, if it has one, as `f` sees it.
    pub fn with_suspend<R>(
        &self,
        tid: Tid,
        f: impl FnOnce(&mut kcore::suspend::Suspend) -> R,
    ) -> Option<R> {
        self.with_thread(tid, |t| t.suspend_mut().map(f)).flatten()
    }

    /// Set or clear the thread's pending-interrupt flag (its own atomic: no lock); true if it was set. The interrupter wakes the thread by id **after**
    /// storing (PK1: the sleeper prepared its park before it looked at the flag).
    pub fn set_interrupt(&self, tid: Tid, on: bool) -> bool {
        self.with_part(tid, |p| {
            p.interrupt.swap(on, core::sync::atomic::Ordering::SeqCst)
        })
        .unwrap_or(false)
    }

    pub fn interrupt_pending(&self, tid: Tid) -> bool {
        self.with_part(tid, |p| p.interrupt_pending())
            .unwrap_or(false)
    }
}

impl UserState {
    /// Register a bare thread record (the tests' stand-in for a spawner: no image, no stack). Makes its own room.
    pub fn add_thread(
        &mut self,
        tid: Tid,
        pid: u64,
        obj: Option<kcore::object::ObjId>,
    ) -> Result<(), abi::status::Status> {
        let room = self.shared.reserve_part()?;
        if let Some(p) = self.shared.procs.get(&pid) {
            p.lock().reserve_thread()?;
        }
        let _ = self.shared.reserve_thread_slot();
        let part = room.fill_with(|| UserPart::new(pid, 0, false, UThread::new(obj, None)));
        self.shared.adopt_thread(tid, Some(part));
        if let Some(p) = self.shared.procs.get(&pid) {
            p.thread_joins(&mut p.lock(), tid, None);
        }
        if let Some(o) = obj {
            kcore::ipc::thread_set_tid(&mut self.objs(), o, tid);
        }
        Ok(())
    }

    /// A thread ends (its `leave`): its part is marked `ended` under its lock (so nothing finds it after), its register images and its room come out
    /// (a thread never ends asleep on a walk's fence: its wait always leaves the family's list first, OMM2). The thread leaves its process's set (`live_tids`) in the same step, so the
    /// set and the records cannot disagree (T191); a process already out of the table (a teardown walks its own set) has no set to keep. The record
    /// itself is freed by the reap (TTB1). The room is released **after** the thread's lock is let go (`room_release` takes `HT` and `OBJ`, which are
    /// before `THREAD`). Returns what the thread had (for the kernel's own accounts), or `None` if it was no user thread or had ended already.
    #[inline(never)]
    pub fn unregister_thread(
        &mut self,
        tid: Tid,
        jobs: &mut dyn kcore::job::JobsAt,
    ) -> Option<Left> {
        self.leave_thread(tid, jobs, None)
    }

    /// [`ProcCx::leave_thread`] over this state (the host tests).
    pub fn leave_thread(
        &mut self,
        tid: Tid,
        jobs: &mut dyn kcore::job::JobsAt,
        code: Option<i32>,
    ) -> Option<Left> {
        self.proc_cx().leave_thread(tid, jobs, code)
    }
}

impl ProcCx<'_> {
    /// A thread is gone, with no exit code of its own (a process's teardown, a rollback).
    pub fn unregister_thread(
        &mut self,
        tid: Tid,
        jobs: &mut dyn kcore::job::JobsAt,
    ) -> Option<Left> {
        self.leave_thread(tid, jobs, None)
    }

    /// A thread that leaves with exit code `code`: [`ProcCx::mark_ended`], then [`ProcCx::finish_leave`].
    pub fn leave_thread(
        &mut self,
        tid: Tid,
        jobs: &mut dyn kcore::job::JobsAt,
        code: Option<i32>,
    ) -> Option<Left> {
        let mut left = self.mark_ended(tid)?;
        self.finish_leave(tid, &mut left, jobs, code, None);
        Some(left)
    }

    /// The second half of [`ProcCx::leave_thread`], after [`ProcCx::mark_ended`]: the thread leaves its process's set (from here its process may be torn
    /// down by another of its threads, so what a leaving thread does to the process comes **before** this: OLF3), its room for exceptions goes back and
    /// its record forgets it. If it was the last one and `code` is given, the process's exit code is set (a kill's code wins) and its state goes
    /// `Running -> Ending` in the same hold of `PROC` as the removal (OLF1), so a spawn either joins before (and the process is not ending) or is
    /// refused. `left.alive` is how many threads that hold left. `final_ns` is the thread's final CPU figure (HR2): asked, and stored in its object and
    /// added to its process's, in that same hold, so a reader of the figure (which holds `PROC` while it reads a live thread's) never sees a lower one later.
    pub fn finish_leave(
        &mut self,
        tid: Tid,
        left: &mut Left,
        jobs: &mut dyn kcore::job::JobsAt,
        code: Option<i32>,
        final_ns: Option<&dyn Fn() -> u64>,
    ) {
        left.alive = self.unregister_rest(tid, left.pid, code, final_ns.map(|f| (left.obj, f)));
        // (the room for its exceptions goes with the thread, J2: once)
        if let Some(room) = left.exc_room.take() {
            crate::exception::room_release(
                &mut kcore::ipc::Kobjs::new(&self.shared.reg, &mut *self.sec),
                &self.shared.ktable,
                jobs,
                room,
            );
        }
        self.shared.parts.forget(tid);
    }

    /// The first step of a thread's end, under the thread's lock: `ended` set (from here nothing finds the thread), the images taken out.
    #[inline(never)]
    pub fn mark_ended(&mut self, tid: Tid) -> Option<Left> {
        let dir = self.shared.parts;
        let mut out = None;
        dir.with(tid, &mut |p| {
            let mut g = p.lock();
            if p.ended.swap(true, core::sync::atomic::Ordering::AcqRel) {
                return;
            }
            let had_suspend = g.suspend().is_some();
            let exc_room = g.exc_room.take();
            let initial_regs = g.initial_regs.take();
            let pending = g.take_pending_regs();
            g.suspend_remove();
            out = Some(Left {
                pid: p.pid(),
                exc_room,
                had_initial_regs: initial_regs.is_some(),
                had_pending_regs: pending.is_some(),
                had_suspend,
                parked: g.calls.take(),
                obj: g.obj,
                alive: 0,
            });
        });
        out
    }

    /// The thread leaves its process's set under `PROC` (the threads left in it are returned), and its unit of the thread backstop goes back (a
    /// frame of its own: KT13).
    #[inline(never)]
    fn unregister_rest(
        &mut self,
        tid: Tid,
        pid: u64,
        code: Option<i32>,
        figure: Option<(Option<kcore::object::ObjId>, &dyn Fn() -> u64)>,
    ) -> usize {
        let mut alive = 0;
        if let Some(p) = self.shared.procs.get(&pid) {
            let mut g = p.lock();
            if let Some((obj, ns)) = figure {
                let mut objs = kcore::ipc::Kobjs::new(&self.shared.reg, &mut *self.sec);
                kcore::ipc::thread_cpu_final(&mut objs, obj, p.obj(), ns());
            }
            alive = p.thread_leaves(&mut g, tid);
            if alive == 0 {
                if let Some(code) = code {
                    // (the negative control `fault-spawn-unlocked` is in the spawn's look, not here)
                    let code = p.killed().unwrap_or(code);
                    // (a teardown takes this `PROC` before it reads the code: `finish`, which waits for the count with no lock, included)
                    p.aspace.set_exit_code(code);
                    p.aspace.life().last_thread_ended(code);
                }
            }
        }
        self.shared.release_thread_slot();
        alive
    }
}

impl Shared {
    /// The part of a new thread, if the spawner did not hand it to the record at the spawn (the host's directory takes it here).
    pub fn adopt_thread(&self, tid: Tid, part: Option<kcore::fbox::FBox<UserPart>>) {
        if let Some(mut part) = part {
            part.published(tid); // (the kernel's spawner did this in the insert, before the thread could run)
            self.parts.adopt(tid, part);
        }
    }

    /// Room, before a call changes anything, for one more thread's part (the spawner fills it, allocating nothing) and the directory's own room (the
    /// host's). Its place in its process's set is [`crate::ProcInner::reserve_thread`], under the guard the caller holds.
    pub fn reserve_part(&self) -> Result<kcore::fbox::Room<UserPart>, abi::status::Status> {
        use abi::status::Status::NoMemory;
        let room = kcore::fbox::FBox::<UserPart>::room().ok_or(NoMemory)?;
        if !self.parts.reserve() {
            return Err(NoMemory);
        }
        Ok(room)
    }
}

/// What a thread that ended took with it (`UserState::unregister_thread`).
pub struct Left {
    pub pid: u64,
    pub obj: Option<kcore::object::ObjId>,
    pub exc_room: Option<kcore::fbox::FBox<crate::exception::ExcRoom>>,
    pub had_initial_regs: bool,
    pub had_pending_regs: bool,
    pub had_suspend: bool,
    /// The calls the thread kept parked: ended by its exit (CALL3).
    pub parked: Option<kcore::fbox::FBox<kcore::parkedset::ParkedSet>>,
    /// The threads of the process left after this one (set by [`ProcCx::finish_leave`]).
    pub alive: usize,
}

/// How many processes a hart's stock of the backstop takes at a time, and how many threads.
pub const PROCESS_BATCH: u32 = 4;
pub const THREAD_BATCH: u32 = 16;

/// The host's store of object slots (OSP4): `klock::objcells::SpinCells` over the hook machine, the store the kernel's is built like (a take
/// allocates nothing, so the allocation-failure tests see the kernel's paths). The host tests' worlds use it through [`host_kobjs`].
pub fn host_cells() -> alloc::sync::Arc<dyn kcore::object::SlotCells<kcore::ipc::KObj>> {
    alloc::sync::Arc::new(klock::objcells::SpinCells::<
        kcore::ipc::KObj,
        klock::aslock::HookMachine,
    >::new())
}

/// A registry over [`host_cells`] (the host tests' worlds that build their own).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (a test world's registry)
pub fn host_kobjs() -> kcore::ipc::KOwned {
    kcore::ipc::KOwned::with(kcore::object::Registry::with_cells(host_cells()))
}

#[cfg(feature = "host")]
impl Default for UserState {
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the user state, built once at boot by `kernel::user::fresh_state`, and by the host tests)
    fn default() -> Self {
        UserState::new()
    }
}

/// What one unit of the collector's work did (`UserState::collect_unit`, `help_unit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// The references a pass's freeing left owed, a bounded part paid.
    Release,
    /// Nothing to do: no pass runs and none is asked for (or one could not begin).
    Idle,
    /// A pass began.
    Began,
    /// The sweep's roots reached the kernel's own table, which the caller must bring on the full path (`collect::unit` with no kernel roots).
    NeedKernel,
    /// A slice of the running pass was run.
    Slice(kcore::object::SweepStep),
}
