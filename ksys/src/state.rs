//! The state of user mode (TS3): the kernel objects, the processes, the threads' starts, the wait tables, and the kernel's own handles. The
//! syscall functions that act on it take `&mut UserState` and what the machine provides, so they run on the host.

use crate::part::{PartDir, UThread, UserPart};
use crate::proc::SpawnStack;
use alloc::string::String;
use alloc::vec::Vec;
use kcore::handle::HandleTable;
use kcore::ipc::Kobjs;
#[allow(unused_imports)]
use kcore::job::JobsAt;
use kcore::sched::Tid;

/// What a new user thread needs to start (looked up by the thread itself: a thread's start argument is one word).
pub struct ThreadStart {
    pub pid: u64,
    pub entry: u64,
    pub sp: u64,
    pub arg: u64,
    pub obj: Option<kcore::object::ObjId>,
    /// `thread_spawn` extras: the `tp` register, the stack the kernel provisioned, round robin, and whether `a1` is the tid.
    pub tp: u64,
    pub stack: Option<SpawnStack>,
    pub rr: bool,
    pub spawned: bool,
    /// Made with `spawn::SUSPENDED` (EX1): the spawner builds its first register image and it runs only after `thread_resume`.
    pub suspended: bool,
    /// The value of register `a2` at the thread's first instruction: the base of the system library (AB7) for the first thread of a process, else 0.
    pub a2: u64,
}

/// What a thread asleep on a walk's fence keeps (T335 C, OD284), moved out of the thread's record by TTB3 (OMM2 deletes it with the fence): `ksys::fence` links
/// sleepers through **other threads'** entries, which under the thread locks would need two at once, so the links stay here, under `OBJ0`, in
/// `UserState::fence_links`, an entry made by `register_thread` (inside its `OBJ0` section, so a join allocates nothing) and removed when the thread ends.
#[derive(Default, Clone, Copy)]
pub struct FenceLink {
    /// The VMO whose walk (over its mappings) the thread is asleep on, held off by its fence: set while the thread is on that walk's list of sleepers
    /// (`prev`/`next`, intrusive: nothing is allocated) or woken and not yet left, lending its effective priority to the walker (`crate::fence`).
    pub fence: Option<u64>,
    /// The walk's end has taken the thread off the list and woken it; it leaves its wait (`fence_leave`) as it runs again.
    pub woken: bool,
    /// The thread's neighbours on its walk's list of sleepers.
    pub prev: Option<Tid>,
    pub next: Option<Tid>,
    /// The thread lent when it joined (the graph did not refuse). Asleep, its only edge in the donation graph is that lend, to the walker it joined
    /// under, so its leave takes back its edge, whichever walk's end woke it.
    pub lent: bool,
}

/// The fence links of the user threads, by thread.
pub type FenceLinks = kcore::fmap::FMap<Tid, FenceLink>;

/// Everything the syscall layer keeps about user mode: the kernel objects, the processes and threads, the wait tables, and the kernel's own handles.
pub struct UserState {
    // ======== domain SLOTS ========
    // The slot allocator and koids: what hands out numbers and cells. Its future lock: per-hart caches refilled in batches, and an atomic for what is global
    // (OSP5, OD316); until then the one `OBJ`. Accessors: `take_call_id`, `take_token`, `asid_allocator`, `as_cells`.
    /// Vacant address-space cells, made at boot (KT9, T177: an `Arc` cannot be made fallibly, so `process_create` arms one of these and teardown gives it
    /// back). Its capacity never changes after `fill_as_pool`.
    pub as_pool: kcore::chunkvec::ChunkVec<alloc::sync::Arc<klock::aslock::AsCell>>,
    /// The address-space identifier allocator (L18): every process holds a tag from it.
    pub asids: kcore::asid::Asids,
    /// The next call number.
    pub next_call: u64,
    pub next_token: usize,
    /// The next pager id.
    pub next_pager: u64,
    /// The next exception serial.
    pub next_exc: u64,
    /// The generation new handle tables start their slots at (0; `ff=handlegen:` in test builds).
    pub first_handle_gen: u64,
    // ======== domain HT ========
    // The handle tables: one per process (in `procs`, behind `Process::handles`) and the kernel's own. Their future lock: `HT`, one per table, after `OBJ`
    // is replaced by per-object locks and before `AS` (OD276, SCHED-SMP-SPEC amendment (b)). Accessors: `kernel_handles`, `handles_of`.
    /// Handles the kernel itself holds (the creator's ends of bootstrap channels).
    pub ktable: HandleTable,
    /// Where a running sweep's walk of the processes' handle tables stands (T206, T335 F): the processes with an id at or above this are yet to be shaded, in id
    /// order, the kernel's own table last. A cursor by process id (ids are never reused) instead of a list of them, so it costs nothing in memory, whatever
    /// the number of processes; a process made meanwhile is shaded too (its handles are shaded as made anyway), one that has gone is skipped.
    pub root_scan_next: u64,
    /// The slot of the table (of the process the cursor is at, or the kernel's own) a root scan has reached (T206).
    pub root_cursor: usize,
    /// SW1 (OSP4 part 3): the grace period the running pass's start began (`klock::kdomain::grace_begin`), until it has ended; the roots are read only
    /// after it.
    pub sweep_grace: Option<Option<u64>>,
    // ======== domain OBJ ========
    // The objects: the registry with its observers, timers and ports (`objs`), and everything that hangs off an object by id (the pagers' waits, swap areas,
    // the walks' fences, the creating calls' room waits). Their future locks: `OBJ` per object (two in ascending `ObjId`, `ObjPair`), `PORTQ` per port for its
    // ready list, `TIMERQ` for the timers; what has no owner stays under the residual lock of the epic that removes it (OSP2 to OSP6). OSP5 item 4 gave three
    // their owners: a pager's request-channel end is in its object (`ipc::PagerObj`), a job's exception channel in its job's record (`kcore::job::Jobs`), and
    // the owner of each interrupt source is a word read with no lock (`irq_owners`). Accessors: `objects`, `objects_mut`, `timers`, `timers_mut`.
    pub objs: Kobjs,
    /// The system-wide ceilings (PL8): processes and user threads are checked against them, the object and IPC ones live in the registry.
    pub backstops: kcore::limits::Backstops,
    /// Pagers (each with its object, which keeps its request channel's kernel end: `ipc::PagerObj`) and the threads waiting for their pages (MM9).
    pub pagers: kcore::pager::Pagers,
    /// The swap areas and the I/O in flight on them (T324): an area is a pager that was registered with `swap_attach`.
    pub swap: kcore::swap::Swap,
    /// The creating calls that are short of room (KSC6): what each has waited through (`Registry::room_step`), by thread, kept across the attempts of one call and
    /// gone when it is answered, succeeds or the thread ends (`unregister_thread`). Filled only by a refusal (an allocation that fails answers the call at once).
    pub room_waits: kcore::fmap::FMap<Tid, kcore::object::RoomWait>,
    /// The VMOs a walk over their mappings fences (T335 C, OD284), by id: the walker and its sleepers (`crate::fence`). Room is made before the call
    /// that puts the fence up (NO_MEMORY, nothing changed), the record made in the section that puts it up, and taken away once the walk's sleepers are
    /// woken.
    pub walkers: crate::fence::Walkers,
    /// The interrupt object that owns each source, by source number (S6a-2): sized once at boot to the controller's source count (`with_irq_slots`;
    /// empty without a controller) and never grown, so no syscall allocates here. A word per source read by the external-interrupt path with no lock
    /// (OSP5 item 4, `kcore::irqown`); the kernel keeps a share for that path.
    pub irq_owners: alloc::sync::Arc<kcore::irqown::IrqOwners>,
    /// The kernel's one retained copy of the device tree (T342, OD305): the VMO store id of a read-only VMO made once at boot (the firmware's seeds zeroed, its
    /// pages charged to the root job, the kernel's own reference held for good), and the tree's length in bytes. `resource_dtb` makes an object over this
    /// VMO with a reference of its own and copies nothing. `None`: the machine gave the kernel no tree, or there was no memory for the copy at boot.
    pub dtb_vmo: Option<(u64, u64)>,
    /// The root job's one object (JBO1, OD336 (1)): made once at boot (`crate::roots::make_root_job`), its creating reference the kernel's for good, and
    /// given to each program it starts as a new handle (`crate::roots::give_root_job`). A root of every whole-graph sweep. `None` until made (and in the
    /// host worlds that make none).
    pub root_job: Option<kcore::object::ObjId>,
    /// The job heads (JBO1, `kcore::jobhead`): a share of the ledger's (`Jobs::heads_shared`), which the kernel sets at boot and a host world that pairs a
    /// ledger with this state sets from it; a fresh, empty table otherwise. Read by the whole-graph sweep for its roots: a job object held only by its
    /// structure reference (`JobHeads::held_objects`) is reachable.
    pub job_heads: alloc::sync::Arc<kcore::jobhead::JobHeads>,
    /// The slices of owed references the collector's units and creating calls' rounds paid (not the loops of `handle_close`, exits and teardowns, which pay their
    /// own): with the registry's `slices_paid`, what tells a test whose slice was whose (`debug_stat` 333, 334).
    pub off_path_slices: u64,
    // ======== domain PROCS ========
    // The process table and the per-thread records: processes (their handle tables, address-space cells, jobs), the user threads' records, thread starts and
    // teardown queues. Their future lock: the process table's own (`PROCS`, planned order row 3) with `HT` below it for a process's table; thread records
    // move to the thread tables of TTB. Accessors: `process_table`, `process_table_mut`, `process`, `process_mut`, `thread`, `thread_mut`.
    pub procs: crate::ProcTable,
    /// The CPU clocks of the processes (OF2): one record per live process, charged by the scheduler's accounting of its threads. The kernel replaces it with the
    /// scheduler's own table at boot; the host tests' is a table of their own that nothing charges.
    pub clocks: alloc::sync::Arc<kcore::cpuclock::ClockTable>,
    /// Where the user threads' records are (TTB3): each thread's user part lives in its own record in the kernel's thread table, found through this
    /// directory (the kernel installs its own at boot; the host tests' is a map of their own). Everything a thread's later life writes is a field of its
    /// part, so nothing after the spawn can fail for want of memory (KT9, T177).
    pub parts: &'static dyn PartDir,
    /// The fence links of the user threads (T335 C): one entry per registered thread, under `OBJ0` until OMM2 deletes the fences.
    pub fence_links: FenceLinks,
    /// Thread starts waiting for their thread to run, by token.
    pub starts: kcore::fmap::FMap<usize, ThreadStart>,
    /// The kernel threads (no record in `threads`) that are inside `cleanup_dead`.
    pub kernel_cleaning: kcore::fmap::FSet<Tid>,
    /// Processes that a kill made from inside `cleanup_dead` is to tear down (T308): the cleaner does it when its own loop is over, so the
    /// teardown's own cleanup is not skipped as a recursion and the process's objects are released before its job is credited and it is
    /// TERMINATED.
    pub deferred_teardowns: Vec<u64>,
    /// The threads running `deferred_teardowns` (T308): a teardown's own cleanup on such a thread leaves what it adds to that thread's loop, so
    /// teardowns run from the list never nest more than one deep. The list is one for all threads: a cleanup loop takes the big lock for each
    /// step and adds a pid and finishes without letting it go in between, and a teardown is taken once (`teardown_take`), so whichever runner
    /// takes a pid, it is torn down once; until then the process is `Created` with its code set and no handle names it.
    pub deferred_runners: kcore::fmap::FSet<Tid>,
    // ======== domain OUTPUT ========
    // The boot self-test's output and tally (no lock of its own: boot and tests).
    /// Output of user programs, assembled into lines.
    pub line: String,
    pub pass: u32,
    pub fail: u32,
}

impl UserState {
    /// Make `n` vacant address-space cells for `process_create` (boot, and the host tests' worlds: an allocation failure there is a failure to start).
    #[allow(clippy::expect_used)] // INVARIANT: boot and test setup only: allocation failure there is a failure to start
    pub fn fill_as_pool(&mut self, n: usize) {
        // (in blocks of the stated order: one run for every process the backstop allows would pass it, T335 F)
        self.as_pool
            .try_reserve(n.saturating_sub(self.as_pool.len()))
            .expect("memory for the address-space cells");
        while self.as_pool.len() < n {
            self.as_pool
                .push(alloc::sync::Arc::new(klock::aslock::AsCell::vacant()));
        }
    }

    /// Give a cell back to the pool (its space was taken out: `AsCell::vacate`). The pool's capacity was made by `fill_as_pool`, so this allocates nothing.
    pub fn return_as_cell(&mut self, cell: alloc::sync::Arc<klock::aslock::AsCell>) {
        if self.as_pool.len() < self.as_pool.capacity() {
            self.as_pool.push(cell);
        }
    }

    /// Start a sweep with its roots to be shaded a process table per slice (T206; `sweep_slice` does it): false if one runs.
    pub fn sweep_start(&mut self) -> bool {
        // (T335 F: no list of roots is made: the walk is a cursor by process id, so a sweep allocates nothing and the kill of a process cannot be refused for it)
        if self.objs.sweep_active() {
            return false;
        }
        if !self.objs.sweep_begin_pending() {
            return false;
        }
        self.root_scan_next = 0;
        self.root_cursor = 0;
        // (SW1 with no `OBJ0`: a hot read moves a handle from a message to its table inside one epoch read section; a section that began before the
        // phase was published may have taken a handle out unshaded, so the roots are read only once every such section has ended: the grace period)
        self.sweep_grace = Some(klock::kdomain::grace_begin());
        true
    }

    /// One slice of the running sweep: while roots are pending, shade the handles of the next process (a process that has gone since has none), then the
    /// kernel's own; after that, `Registry::sweep_step`. A handle made or moved while this runs shades its object (`HandleTable::insert`,
    /// `remove_for_transfer`).
    pub fn sweep_slice(&mut self, budget: usize) -> kcore::object::SweepStep {
        // (T206: references an earlier slice left owed are paid first, a bounded number per slice)
        if !self.objs.release_step(kcore::object::RELEASE_UNITS) {
            return kcore::object::SweepStep::More;
        }
        if self.objs.sweep_active() && self.objs.roots_are_pending() {
            if let Some(tag) = self.sweep_grace {
                if !klock::kdomain::grace_over(tag) {
                    return kcore::object::SweepStep::More;
                }
                self.sweep_grace = None;
            }
            // (T206: at most `budget` slots of one table per slice, the cursor kept between slices; a table with thousands of slots is not one section)
            match self
                .procs
                .range(self.root_scan_next..)
                .next()
                .map(|(&p, _)| p)
            {
                Some(pid) => {
                    // (the slot offset belongs to the process it was made for: `root_scan_next` names that process while its table is part-way; if it went between
                    // slices, the next process starts at its first slot)
                    let from = if pid == self.root_scan_next {
                        self.root_cursor
                    } else {
                        0
                    };
                    let len = self
                        .procs
                        .get(&pid)
                        .map_or(0, |q| q.handles.with_table(|t| t.slot_count()));
                    let to = len.min(from.saturating_add(budget));
                    if let Some(q) = self.procs.get(&pid) {
                        // (under the table's lock: a handle inserted meanwhile shades its object itself, SW1)
                        q.handles.with_table(|t| {
                            for o in t.objects_in(from, to) {
                                self.objs.shade(o);
                            }
                        });
                    }
                    if to >= len {
                        self.root_scan_next = pid.saturating_add(1);
                        self.root_cursor = 0;
                    } else {
                        self.root_scan_next = pid;
                        self.root_cursor = to;
                    }
                }
                None => {
                    // (the kernel's own table: `u64::MAX`, which no process id is, owns the offset)
                    let from = if self.root_scan_next == u64::MAX {
                        self.root_cursor
                    } else {
                        0
                    };
                    self.root_scan_next = u64::MAX;
                    let len = self.ktable.slot_count();
                    let to = len.min(from.saturating_add(budget));
                    for o in self.ktable.objects_in(from, to) {
                        self.objs.shade(o);
                    }
                    if to >= len {
                        self.root_cursor = 0;
                        // (JBO1: the kernel's own references, the last roots: the root job's object, and each job object its structure reference holds,
                        // a job with a process or a live child job object; a bounded walk of the heads, `MAX_JOBS`, after every table)
                        self.shade_kernel_held();
                        self.objs.sweep_roots_done();
                    } else {
                        self.root_cursor = to;
                    }
                }
            }
            return kcore::object::SweepStep::More;
        }
        self.objs.sweep_step(budget)
    }

    /// One bounded unit of the collector's work (KSC6, OD297 layer 4; OSP6: the in-flight collector's pass, `kcore::collect::Pass`, whose state is the
    /// caller's, under the kernel's `Collector` lock): begin a pass if none runs and one is asked for, or else one slice of the running pass.
    /// A unit is one critical section: the caller passes a preemption point (KW1) before the next.
    pub fn collect_unit(&mut self, pass: &mut kcore::collect::Pass, budget: usize) -> Unit {
        let before = self.objs.slices_paid();
        let unit = self.collect_unit_inner(pass, budget);
        self.off_path_slices = self
            .off_path_slices
            .wrapping_add(self.objs.slices_paid().wrapping_sub(before));
        unit
    }

    fn collect_unit_inner(&mut self, pass: &mut kcore::collect::Pass, budget: usize) -> Unit {
        if pass.active() {
            return Unit::Slice(pass.step(&mut self.objs, budget));
        }
        // (OSP6: a whole-graph sweep (MM10) that runs: one begun for leaked references)
        if self.objs.sweep_active() {
            return Unit::Slice(self.sweep_slice(budget));
        }
        // (a reference leaked for want of room on the release list (KT9) keeps its object's count above its in-flight count for ever: no in-flight
        // pass takes it, and only a sweep from the roots reclaims it. Rare: the list's room is reserved for every live object)
        if self.objs.leaks_unswept() && self.sweep_start() {
            self.objs.note_leaks_swept();
            return Unit::Began;
        }
        if self.objs.pass_wanted() && pass.begin(&mut self.objs) {
            return Unit::Began;
        }
        // (what a pass's freeing left owed and its slices did not pay: a bounded part, so that no handle_close or exit has to pay for a pass)
        if self.objs.owed() > 0 {
            self.objs.release_step(kcore::object::RELEASE_UNITS);
            return Unit::Release;
        }
        Unit::Idle
    }

    /// One round of a creating call that is short of room (KSC6): the collector's unit with a pass begun if none runs (the call has asked for one, and the
    /// collector, which has the priority it has, may not have begun it): **at most one slice** of a running pass, never the rest of it (the call is made
    /// again after a preemption point, and the pass is the collector's: it asks nothing of this call but that bounded help).
    pub fn help_unit(&mut self, pass: &mut kcore::collect::Pass, budget: usize) -> Unit {
        let before = self.objs.slices_paid();
        let unit = self.help_unit_inner(pass, budget);
        self.off_path_slices = self
            .off_path_slices
            .wrapping_add(self.objs.slices_paid().wrapping_sub(before));
        unit
    }

    fn help_unit_inner(&mut self, pass: &mut kcore::collect::Pass, budget: usize) -> Unit {
        if pass.active() {
            #[cfg(feature = "fault-collect-help-whole")]
            {
                // (the negative control: the call finishes the pass itself, so its work between two preemption points is a pass)
                loop {
                    if let kcore::object::SweepStep::Done(n) = pass.step(&mut self.objs, budget) {
                        return Unit::Slice(kcore::object::SweepStep::Done(n));
                    }
                }
            }
            #[cfg(not(feature = "fault-collect-help-whole"))]
            return Unit::Slice(pass.step(&mut self.objs, budget));
        }
        if self.objs.sweep_active() {
            return Unit::Slice(self.sweep_slice(budget));
        }
        if pass.begin(&mut self.objs) {
            return Unit::Began;
        }
        Unit::Idle
    }

    /// Finish a running in-flight pass (`pass`), then run a whole-graph sweep (MM10, the reference model OSP6 keeps) from every root, to its end: the
    /// test kernels' audit (`debug_stat` 205: a destruction that found no memory leaks its references, which only a sweep from the roots reclaims).
    pub fn sweep_whole(&mut self, pass: &mut kcore::collect::Pass, budget: usize) {
        while pass.active()
            && !matches!(
                pass.step(&mut self.objs, budget),
                kcore::object::SweepStep::Done(_)
            )
        {}
        while self.objs.sweep_active()
            && !matches!(self.sweep_slice(budget), kcore::object::SweepStep::Done(_))
        {}
        self.sweep_start();
        while self.objs.sweep_active()
            && !matches!(self.sweep_slice(budget), kcore::object::SweepStep::Done(_))
        {}
    }

    /// Every object something outside the registry can still reach: all processes' handles
    /// **and the kernel's own** (the creator ends of bootstrap channels). Any sweep must use
    /// all of these (a root left out is destroyed, whatever still points at it).
    pub fn roots(&self) -> Vec<kcore::object::ObjId> {
        let mut all: Vec<kcore::object::ObjId> = Vec::new();
        for q in self.procs.values() {
            q.handles.with_table(|t| all.extend(t.objects()));
        }
        all.extend(self.ktable.objects());
        all.extend(self.root_job);
        all.extend(self.job_heads.held_objects());
        all
    }

    /// The objects the kernel holds with no handle, shaded as roots of a sweep (JBO1): the root job's object (its permanent reference) and every job
    /// object held by its structure reference. A job whose count rises after its look here was made live by a creation through a handle, which the
    /// table walk before this, or that handle's insert barrier, shaded.
    fn shade_kernel_held(&mut self) {
        if let Some(r) = self.root_job {
            self.objs.shade(r);
        }
        for o in self.job_heads.held_objects() {
            self.objs.shade(o);
        }
    }
}

impl UserState {
    /// A state with room for `slots` interrupt sources (the controller's source count plus one; 0 without a controller). The host's world (`host` feature).
    #[cfg(feature = "host")]
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the user state, built once at boot by `kernel::user::fresh_state`, and by the host tests)
    pub fn with_irq_slots(slots: usize) -> UserState {
        let mut s = UserState::new();
        s.irq_owners = alloc::sync::Arc::new(kcore::irqown::IrqOwners::new(slots));
        s
    }

    /// `with_irq_slots` over the object slots `cells` (OSP4: the kernel's store, built on its own lock machine; an empty store).
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the user state, built once at boot by `kernel::user::fresh_state`)
    pub fn with_cells(
        cells: alloc::sync::Arc<dyn kcore::object::SlotCells<kcore::ipc::KObj>>,
        slots: usize,
        parts: &'static dyn crate::part::PartDir,
    ) -> UserState {
        let mut s = UserState::over(cells, parts);
        s.irq_owners = alloc::sync::Arc::new(kcore::irqown::IrqOwners::new(slots));
        s
    }

    /// A state whose registry's slots are the host's store ([`host_cells`]: the host tests' worlds; the `host` feature).
    #[cfg(feature = "host")]
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the user state, built once at boot by `kernel::user::fresh_state`, and by the host tests)
    pub fn new() -> UserState {
        UserState::over(
            host_cells(),
            alloc::boxed::Box::leak(alloc::boxed::Box::new(crate::part::HostParts::new())),
        )
    }

    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the user state, built once at boot by `kernel::user::fresh_state`, and by the host tests)
    fn over(
        cells: alloc::sync::Arc<dyn kcore::object::SlotCells<kcore::ipc::KObj>>,
        parts: &'static dyn crate::part::PartDir,
    ) -> UserState {
        let mut s = UserState {
            objs: Kobjs::with_cells(cells),
            procs: crate::ProcTable::new(),
            as_pool: kcore::chunkvec::ChunkVec::new(),
            clocks: alloc::sync::Arc::new(kcore::cpuclock::ClockTable::default()),
            next_call: 1,
            asids: kcore::asid::Asids::new(16),
            first_handle_gen: 0,
            root_scan_next: 0,
            root_cursor: 0,
            sweep_grace: None,
            off_path_slices: 0,
            room_waits: kcore::fmap::FMap::new(),
            pagers: kcore::pager::Pagers::new(),
            next_pager: 1,
            swap: kcore::swap::Swap::new(),
            next_exc: 1,
            starts: kcore::fmap::FMap::new(),
            parts,
            fence_links: kcore::fmap::FMap::new(),
            walkers: kcore::fmap::FMap::new(),
            kernel_cleaning: kcore::fmap::FSet::new(),
            deferred_teardowns: Vec::new(),
            deferred_runners: kcore::fmap::FSet::new(),
            next_token: 1,
            // (one end of each process's and job's exception channel lives here, and the creators' ends of bootstrap channels: bounded by the
            // object cap, whose charges the objects themselves carry)
            ktable: HandleTable::new(abi::limits::MAX_OBJECTS),
            backstops: kcore::limits::Backstops::DEFAULT,
            irq_owners: alloc::sync::Arc::new(kcore::irqown::IrqOwners::new(0)),
            dtb_vmo: None,
            root_job: None,
            job_heads: alloc::sync::Arc::new(kcore::jobhead::JobHeads::new()),
            line: String::new(),
            pass: 0,
            fail: 0,
        };
        // (the host tests' worlds and the kernel until it knows its RAM: a few vacant cells; the kernel refills to its process backstop)
        s.fill_as_pool(16);
        s
    }
}

/// The domains of the state (OSP1, T70 section 3, SCHED-SMP-SPEC amendment (b)): each accessor below names the lock its domain has once `OBJ` is split, so the
/// day a lock is added the sites that will take it are the sites that call its accessors. The fields stay `pub` (the host tests build and read worlds by field,
/// and a borrow of two domains at once, `&mut objs` with `&procs`, is how most of the syscall layer works); **new code asks for a domain by its accessor**.
impl UserState {
    // ---- the slot allocator and koids (future: per-hart caches, refilled a batch at a time, and an atomic for the global counter: OSP5, OD316) ----

    /// The next call number of a `channel_call` (a counter; future lock: an atomic, with per-hart blocks).
    pub fn take_call_id(&mut self) -> u64 {
        let id = self.next_call;
        self.next_call = id.wrapping_add(1);
        id
    }

    /// The next thread-start token (future lock: an atomic).
    pub fn take_token(&mut self) -> usize {
        let t = self.next_token;
        self.next_token = t.saturating_add(1);
        t
    }

    /// The address-space identifier allocator (future lock: its own leaf lock, with a per-hart cache of identifiers: OSP5).
    pub fn asid_allocator(&mut self) -> &mut kcore::asid::Asids {
        &mut self.asids
    }

    /// The pool of vacant address-space cells (future lock: the same leaf lock as the identifiers, or a per-hart stock).
    pub fn as_cells(
        &mut self,
    ) -> &mut kcore::chunkvec::ChunkVec<alloc::sync::Arc<klock::aslock::AsCell>> {
        &mut self.as_pool
    }

    // ---- the handle tables (future lock: `HT`, one per table; after the object locks are per object, before `AS`) ----

    /// The kernel's own handle table (future lock: its own `HT` instance, the lowest, as the kernel's table is the last the sweep's cursor reaches).
    pub fn kernel_handles(&self) -> &HandleTable {
        &self.ktable
    }

    /// The kernel's own handle table, to change (future lock: `HT` held for the change).
    pub fn kernel_handles_mut(&mut self) -> &mut HandleTable {
        &mut self.ktable
    }

    /// The handle table of process `pid`, behind its `HT` lock: a lookup through it takes none, a change takes it (`HtCell`).
    pub fn handles_of(&self, pid: u64) -> Option<&klock::htcell::HtCell> {
        self.procs.get(&pid).map(|p| &*p.handles)
    }

    /// The handle table of process `pid`, to own: no lock (the host tests' worlds, before anything runs).
    pub fn handles_of_mut(&mut self, pid: u64) -> Option<&mut klock::htcell::HtCell> {
        self.procs.get_mut(&pid).map(|p| &mut *p.handles)
    }

    // ---- the objects (future: `OBJ` per object, two in ascending `ObjId` (`ObjPair`); `PORTQ` per port for its ready list; `TIMERQ` for the timers) ----

    /// The object registry, to read (future lock: the object's own `OBJ`, taken through `kcore::ipc::resolve`; the registry's slot map under the lock of the
    /// epic that gives it one).
    pub fn objects(&self) -> &Kobjs {
        &self.objs
    }

    /// The object registry, to change (future lock: the `OBJ` of each object touched, two in `ObjId` order).
    pub fn objects_mut(&mut self) -> &mut Kobjs {
        &mut self.objs
    }

    /// The registry's timers, to read (future lock: `TIMERQ`, one per hart's queue).
    pub fn timers(&self) -> &kcore::timer::TimerSet {
        &self.objs.timers
    }

    /// The registry's timers, to change (future lock: `TIMERQ` of the queue changed).
    pub fn timers_mut(&mut self) -> &mut kcore::timer::TimerSet {
        &mut self.objs.timers
    }

    // ---- the process table (future lock: `PROCS`, with `HT` below it for a process's handle table) ----

    /// The process table, to read (future lock: `PROCS`, shared).
    pub fn process_table(&self) -> &crate::ProcTable {
        &self.procs
    }

    /// The process table, to change (future lock: `PROCS`, exclusive).
    pub fn process_table_mut(&mut self) -> &mut crate::ProcTable {
        &mut self.procs
    }

    /// The process `pid` (future lock: `PROCS` shared, or the process's own record lock once the table is split).
    pub fn process(&self, pid: u64) -> Option<&crate::Process> {
        self.procs.get(&pid).map(|p| &**p)
    }

    /// The process `pid`, to change (future lock: `PROCS`, or the process's own record lock).
    pub fn process_mut(&mut self, pid: u64) -> Option<&mut crate::Process> {
        self.procs.get_mut(&pid).map(|p| &mut **p)
    }
}

impl UserState {
    /// The process a user thread belongs to (none: not a registered user thread). No lock: the pid is immutable from the record's insert.
    pub fn pid_of(&self, tid: Tid) -> Option<u64> {
        crate::part::with_part(self.parts, tid, |p| p.pid())
    }

    /// Run `f` on the user part of the live user thread `tid`, with no lock (`None`: a kernel thread, an unknown id or an ended thread).
    pub fn with_part<R>(&self, tid: Tid, f: impl FnOnce(&UserPart) -> R) -> Option<R> {
        crate::part::with_part(self.parts, tid, f)
    }

    /// Run `f` on the live user thread `tid` with its `THREAD` lock held. Nothing before `THREAD` in the order may be taken inside `f` (`HT`, the collector,
    /// another thread's lock); the caller may hold `OBJ0`.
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

    /// The thread begins `cleanup_dead`: false if it is already inside one (the guard against recursing into itself, T63). A kernel thread has no
    /// record, so its flag is a set entry; if that cannot be made the cleanup runs unguarded (it only guards a recursion).
    pub fn begin_cleaning(&mut self, tid: Tid) -> bool {
        if let Some(r) = self.with_thread(tid, |t| !core::mem::replace(&mut t.cleaning, true)) {
            return r;
        }
        self.kernel_cleaning.try_insert(tid).unwrap_or(true)
    }

    /// Is the thread inside `cleanup_dead` (between `begin_cleaning` and `end_cleaning`)?
    pub fn is_cleaning(&self, tid: Tid) -> bool {
        match self.with_thread(tid, |t| t.cleaning) {
            Some(c) => c,
            None => self.kernel_cleaning.contains(&tid),
        }
    }

    pub fn end_cleaning(&mut self, tid: Tid) {
        if self.with_thread(tid, |t| t.cleaning = false).is_none() {
            self.kernel_cleaning.remove(&tid);
        }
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

    /// Register a thread: its part is in the directory (the kernel handed it to the record at the spawn; the host's takes it here), its fence link goes
    /// in with the room `reserve_thread` made, and it joins its process's set.
    #[inline(never)]
    pub fn register_thread(
        &mut self,
        tid: Tid,
        pid: u64,
        part: Option<kcore::fbox::FBox<UserPart>>,
        stack: Option<SpawnStack>,
    ) {
        if let Some(mut part) = part {
            part.published(tid); // (the kernel's spawner did this in the insert, before the thread could run)
            self.parts.adopt(tid, part);
        }
        self.fence_links.insert_reserved(tid, FenceLink::default());
        if let Some(p) = self.procs.get_mut(&pid) {
            p.live_tids.insert_reserved(tid);
            if let Some(st) = stack {
                p.stacks.insert_reserved(tid, st);
            }
        }
    }

    /// Register a bare thread record (the tests' stand-in for a spawner: no image, no stack). Makes its own room.
    pub fn add_thread(
        &mut self,
        tid: Tid,
        pid: u64,
        obj: Option<kcore::object::ObjId>,
    ) -> Result<(), abi::status::Status> {
        let room = self.reserve_thread(pid)?;
        let part = room.fill_with(|| UserPart::new(pid, 0, false, UThread::new(obj, None)));
        self.register_thread(tid, pid, Some(part), None);
        if let Some(o) = obj {
            kcore::ipc::thread_set_tid(&mut self.objs, o, tid);
        }
        Ok(())
    }

    /// A thread ends (its `leave`): its part is marked `ended` under its lock (so nothing finds it after), its register images and its room come out,
    /// and its fence link goes, so a sleeper on a walk leaves the list whole. The thread leaves its process's set (`live_tids`) in the same step, so the
    /// set and the records cannot disagree (T191); a process already out of the table (a teardown walks its own set) has no set to keep. The record
    /// itself is freed by the reap (TTB1). The room is released **after** the thread's lock is let go (`room_release` takes `HT` and `OBJ`, which are
    /// before `THREAD`). Returns what the thread had (for the kernel's own accounts), or `None` if it was no user thread or had ended already.
    #[inline(never)]
    pub fn unregister_thread(
        &mut self,
        tid: Tid,
        jobs: &mut dyn kcore::job::JobsAt,
    ) -> Option<Left> {
        self.drop_room_wait(tid);
        let left = self.mark_ended(tid)?;
        self.unregister_rest(tid, left.pid, jobs);
        let mut left = left;
        // (the room for its exceptions goes with the thread, J2: once)
        if let Some(room) = left.exc_room.take() {
            crate::exception::room_release(&mut self.objs, &mut self.ktable, jobs, room);
        }
        self.parts.forget(tid);
        Some(left)
    }

    /// `unregister_thread`'s step under the thread's lock: `ended` set, the images taken out.
    #[inline(never)]
    fn mark_ended(&mut self, tid: Tid) -> Option<Left> {
        let dir = self.parts;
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
                obj: g.obj,
            });
        });
        out
    }

    /// A thread's wait for room goes with it (a frame of its own: KT13).
    #[inline(never)]
    fn drop_room_wait(&mut self, tid: Tid) {
        self.room_waits.remove(&tid);
    }

    /// `unregister_thread`'s accounts of the thread that ended (a frame of its own: KT13).
    #[inline(never)]
    fn unregister_rest(&mut self, tid: Tid, pid: u64, _jobs: &mut dyn kcore::job::JobsAt) {
        // (a thread that ends asleep on a walk leaves its list of sleepers whole, OD284)
        crate::fence::forget((&mut self.fence_links, &mut self.walkers), tid);
        if let Some(p) = self.procs.get_mut(&pid) {
            p.live_tids.remove(&tid);
        }
    }

    /// Room, before a call changes anything, for one more thread: its part (the room is returned: the spawner fills it, allocating nothing), one more
    /// fence link, one more `live_tids` entry of `pid`, one more start, and the directory's own room (the host's).
    pub fn reserve_thread(
        &mut self,
        pid: u64,
    ) -> Result<kcore::fbox::Room<UserPart>, abi::status::Status> {
        use abi::status::Status::NoMemory;
        let room = kcore::fbox::FBox::<UserPart>::room().ok_or(NoMemory)?;
        if !self.parts.reserve() {
            return Err(NoMemory);
        }
        self.fence_links.reserve(1).map_err(|_| NoMemory)?;
        self.starts.reserve(1).map_err(|_| NoMemory)?;
        // (room for the new thread to wait for a page: T248)
        self.pagers
            .reserve_room(self.parts.count().saturating_add(1))
            .map_err(|_| NoMemory)?;
        if let Some(p) = self.procs.get_mut(&pid) {
            p.live_tids.reserve(1).map_err(|_| NoMemory)?;
            p.stacks.reserve(1).map_err(|_| NoMemory)?;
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
}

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
pub fn host_kobjs() -> Kobjs {
    Kobjs::with_cells(host_cells())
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
    /// A slice of the running pass was run.
    Slice(kcore::object::SweepStep),
}
